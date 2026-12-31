//! Terminal presentation: the result block and its live, in-place updates.

use std::cell::Cell;
use std::io::Write;

use crate::api::{ClientInfo, Location};

const SPARK_LEVELS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
const SPARK_WIDTH: usize = 24;

const BOLD_CYAN: &str = "1;36";
const CYAN: &str = "36";
const BOLD_MAGENTA: &str = "1;35";
const MAGENTA: &str = "35";
const BOLD: &str = "1";
const DIM: &str = "2";

/// One direction's speed: the current estimate plus the rate over time.
#[derive(Debug, Clone, Default)]
pub struct Speed {
    pub bps: f64,
    /// Instantaneous bits per second, one entry per sampling interval.
    pub history: Vec<f64>,
}

/// Everything known about a test so far. Rendered repeatedly while the test
/// runs and once more, with `finished` set, for the final result.
#[derive(Debug, Clone, Default)]
pub struct View {
    pub download: Option<Speed>,
    pub upload: Option<Speed>,
    pub skip_upload: bool,
    pub unloaded_ms: Option<f64>,
    pub loaded_ms: Option<f64>,
    pub client: ClientInfo,
    pub servers: Vec<Location>,
    pub finished: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct Style {
    /// Colour and sparklines, for terminals; plain text otherwise.
    pub fancy: bool,
}

impl Style {
    /// Colour and graphs unless the user opted out via `NO_COLOR`.
    pub fn for_terminal() -> Self {
        Self {
            fancy: std::env::var_os("NO_COLOR").is_none(),
        }
    }

    pub fn dim(self, text: &str) -> String {
        self.paint(DIM, text)
    }

    fn paint(self, code: &str, text: &str) -> String {
        if self.fancy && !text.is_empty() {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }
}

/// Format a bit rate the way fast.com does: `940 Mbps`, `38.2 Mbps`, `1.25 Gbps`.
pub fn format_speed(bps: f64) -> String {
    let (value, unit) = match bps {
        b if b >= 1e9 => (b / 1e9, "Gbps"),
        b if b >= 1e6 => (b / 1e6, "Mbps"),
        b => (b / 1e3, "Kbps"),
    };
    let decimals = match value {
        v if v >= 100.0 => 0,
        v if v >= 10.0 => 1,
        _ => 2,
    };
    format!("{value:.decimals$} {unit}")
}

/// Draw `history` as a row of block characters at most `width` wide, scaled
/// so that `ceiling` (and anything above it) is a full block.
pub fn sparkline(history: &[f64], ceiling: f64, width: usize) -> String {
    if history.is_empty() || width == 0 || ceiling <= 0.0 {
        return String::new();
    }
    let columns = history.len().min(width);
    (0..columns)
        .map(|i| {
            let bucket = &history[i * history.len() / columns..(i + 1) * history.len() / columns];
            let mean = bucket.iter().sum::<f64>() / bucket.len() as f64;
            let level = (mean / ceiling).clamp(0.0, 1.0) * (SPARK_LEVELS.len() - 1) as f64;
            SPARK_LEVELS[level.round() as usize]
        })
        .collect()
}

fn speed_row(
    style: Style,
    arrow: &str,
    label: &str,
    colors: (&str, &str),
    speed: Option<&Speed>,
    finished: bool,
) -> String {
    let head = format!("  {} {label:<9}", style.paint(colors.0, arrow));
    let Some(speed) = speed else {
        let placeholder = if finished { "n/a" } else { "…" };
        return format!("{head} {}", style.paint(DIM, &format!("{placeholder:>9}")));
    };
    let value = style.paint(colors.0, &format!("{:>9}", format_speed(speed.bps)));
    if !style.fancy {
        return format!("{head} {value}");
    }
    // Bursts well above the settled rate (buffers filling at the start of an
    // upload, say) would otherwise flatten the rest of the graph.
    let peak = speed.history.iter().copied().fold(0.0, f64::max);
    let graph = sparkline(&speed.history, peak.min(speed.bps * 1.25), SPARK_WIDTH);
    format!("{head} {value}   {}", style.paint(colors.1, &graph))
}

fn info_row(style: Style, label: &str, parts: &[String]) -> String {
    let separator = style.paint(DIM, " · ");
    format!(
        "    {} {}",
        style.paint(DIM, &format!("{label:<9}")),
        parts.join(&separator)
    )
}

/// The lines of the result block.
pub fn render(view: &View, style: Style) -> Vec<String> {
    let mut lines = vec![speed_row(
        style,
        "↓",
        "Download",
        (BOLD_CYAN, CYAN),
        view.download.as_ref(),
        view.finished,
    )];
    if !view.skip_upload {
        lines.push(speed_row(
            style,
            "↑",
            "Upload",
            (BOLD_MAGENTA, MAGENTA),
            view.upload.as_ref(),
            view.finished,
        ));
    }
    lines.push(String::new());

    let ms = |value: Option<f64>, kind: &str| match value {
        Some(ms) => format!("{} {kind}", style.paint(BOLD, &format!("{ms:.0} ms"))),
        None if view.finished => format!("n/a {kind}"),
        None => style.paint(DIM, &format!("… {kind}")),
    };
    lines.push(info_row(
        style,
        "Latency",
        &[
            ms(view.unloaded_ms, "unloaded"),
            ms(view.loaded_ms, "loaded"),
        ],
    ));

    let client = &view.client;
    let mut who = vec![client.location.to_string()];
    if !client.asn.is_empty() {
        who.push(format!("AS{}", client.asn));
    }
    if !client.ip.is_empty() {
        who.push(client.ip.clone());
    }
    lines.push(info_row(style, "Client", &who));

    let mut places: Vec<String> = view.servers.iter().map(ToString::to_string).collect();
    places.sort();
    places.dedup();
    lines.push(info_row(style, "Servers", &places));
    lines
}

/// Redraws a block of lines in place on stderr. Does nothing when disabled.
pub struct Live {
    enabled: bool,
    drawn: Cell<usize>,
}

impl Live {
    pub fn new(enabled: bool) -> Self {
        if enabled {
            // Hide the cursor, and stop long lines wrapping: a wrapped line
            // would throw off the count of rows to move back up over.
            eprint!("\x1b[?25l\x1b[?7l");
        }
        Self {
            enabled,
            drawn: Cell::new(0),
        }
    }

    fn rewind(&self) {
        if self.drawn.get() > 0 {
            eprint!("\x1b[{}A", self.drawn.get());
        }
        eprint!("\r\x1b[J");
        self.drawn.set(0);
    }

    pub fn draw(&self, lines: &[String]) {
        if !self.enabled {
            return;
        }
        self.rewind();
        eprintln!("\n{}", lines.join("\n"));
        self.drawn.set(lines.len() + 1);
        let _ = std::io::stderr().flush();
    }

    /// Erase whatever is on screen and restore the terminal.
    pub fn finish(&self) {
        if self.enabled {
            self.rewind();
            eprint!("\x1b[?7h\x1b[?25h");
            let _ = std::io::stderr().flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAIN: Style = Style { fancy: false };
    const FANCY: Style = Style { fancy: true };

    fn sample() -> View {
        View {
            download: Some(Speed {
                bps: 390e6,
                history: vec![100e6, 300e6, 400e6, 390e6],
            }),
            upload: Some(Speed {
                bps: 38.24e6,
                history: vec![900e6, 38e6, 38e6],
            }),
            unloaded_ms: Some(9.3),
            loaded_ms: None,
            client: ClientInfo {
                ip: "192.0.2.1".into(),
                asn: "64500".into(),
                location: Location {
                    city: "A".into(),
                    country: "B".into(),
                },
            },
            servers: vec![
                Location {
                    city: "D".into(),
                    country: "E".into(),
                },
                Location {
                    city: "C".into(),
                    country: "E".into(),
                },
                Location {
                    city: "D".into(),
                    country: "E".into(),
                },
            ],
            finished: true,
            ..View::default()
        }
    }

    #[test]
    fn formats_speeds() {
        assert_eq!(format_speed(512_000.0), "512 Kbps");
        assert_eq!(format_speed(5_250_000.0), "5.25 Mbps");
        assert_eq!(format_speed(38_240_000.0), "38.2 Mbps");
        assert_eq!(format_speed(940_400_000.0), "940 Mbps");
        assert_eq!(format_speed(1_250_000_000.0), "1.25 Gbps");
    }

    #[test]
    fn sparkline_scales_clamps_and_compresses() {
        assert_eq!(sparkline(&[], 1.0, 8), "");
        assert_eq!(sparkline(&[0.0, 0.5, 1.0, 5.0], 1.0, 8), "▁▅██");
        // Six samples in three columns: each column is the mean of a pair.
        assert_eq!(sparkline(&[0.0, 0.0, 1.0, 1.0, 0.0, 1.0], 1.0, 3), "▁█▅");
    }

    #[test]
    fn plain_rendering_has_no_escapes_or_graphs() {
        let lines = render(&sample(), PLAIN);
        assert_eq!(
            lines,
            [
                "  ↓ Download   390 Mbps",
                "  ↑ Upload    38.2 Mbps",
                "",
                "    Latency   9 ms unloaded · n/a loaded",
                "    Client    A, B · AS64500 · 192.0.2.1",
                "    Servers   C, E · D, E",
            ]
        );
    }

    #[test]
    fn fancy_rendering_adds_colour_and_graphs() {
        let lines = render(&sample(), FANCY);
        assert!(
            lines[0].contains("\x1b[1;36m 390 Mbps\x1b[0m"),
            "{:?}",
            lines[0]
        );
        assert!(lines[0].ends_with("\x1b[36m▃▆██\x1b[0m"), "{:?}", lines[0]);
        // The upload's opening burst is clamped rather than dwarfing the rest.
        assert!(lines[1].ends_with("\x1b[35m█▇▇\x1b[0m"), "{:?}", lines[1]);
    }

    #[test]
    fn unfinished_and_skipped_rows() {
        let view = View {
            skip_upload: true,
            ..View::default()
        };
        let lines = render(&view, PLAIN);
        assert_eq!(lines[0], "  ↓ Download          …");
        assert_eq!(lines.len(), 5, "no upload row");
        assert_eq!(lines[2], "    Latency   … unloaded · … loaded");
    }
}
