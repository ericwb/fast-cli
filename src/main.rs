mod api;
mod measure;

use std::io::{IsTerminal, Write};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use reqwest::{Client, Url};
use serde::Serialize;

use measure::{Direction, LoadConfig, PAYLOAD_BYTES};

/// Measure your internet speed using fast.com (Netflix) servers.
#[derive(Parser, Debug)]
#[command(name = "fast", version)]
struct Args {
    /// Skip the upload test
    #[arg(long)]
    no_upload: bool,

    /// Print the result as JSON
    #[arg(long)]
    json: bool,

    /// Number of parallel connections
    #[arg(short, long, default_value_t = 8, value_parser = clap::value_parser!(u16).range(1..=64))]
    connections: u16,

    /// Number of test servers to request from fast.com
    #[arg(short, long, default_value_t = 5, value_parser = clap::value_parser!(u16).range(1..=5))]
    servers: u16,

    /// Shortest time, in seconds, to run each of the download and upload tests
    #[arg(long, default_value_t = 5.0, value_name = "SECS")]
    min_duration: f64,

    /// Longest time, in seconds, to wait for each test to settle
    #[arg(long, default_value_t = 30.0, value_name = "SECS")]
    max_duration: f64,
}

#[derive(Serialize)]
struct Latency {
    unloaded_ms: Option<f64>,
    loaded_ms: Option<f64>,
}

#[derive(Serialize)]
struct Report {
    download_bps: f64,
    upload_bps: Option<f64>,
    latency: Latency,
    client: api::ClientInfo,
    servers: Vec<api::Location>,
}

/// Format a bit rate the way fast.com does: `940 Mbps`, `38.2 Mbps`, `1.25 Gbps`.
fn format_speed(bps: f64) -> String {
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

fn format_ms(ms: Option<f64>) -> String {
    ms.map_or_else(|| "n/a".to_string(), |ms| format!("{ms:.0} ms"))
}

/// Live single-line status on stderr; silent when stderr is not a terminal.
struct Status {
    enabled: bool,
}

impl Status {
    fn show(&self, text: &str) {
        if self.enabled {
            eprint!("\r\x1b[2K  {text}");
            let _ = std::io::stderr().flush();
        }
    }

    fn clear(&self) {
        if self.enabled {
            eprint!("\r\x1b[2K");
            let _ = std::io::stderr().flush();
        }
    }
}

fn http_client() -> Result<Client> {
    Client::builder()
        .user_agent(concat!("fast-cli/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        // One TCP connection per in-flight request, as in a browser test,
        // rather than multiplexing every stream over a single connection.
        .http1_only()
        .build()
        .context("could not initialise HTTP client")
}

async fn run(args: &Args, status: &Status) -> Result<Report> {
    let client = http_client()?;
    // Pings get their own connection pool so that they never queue behind,
    // or reuse a connection warmed by, the bulk transfers.
    let ping_client = http_client()?;

    status.show("Finding servers…");
    let discovery = api::discover(&client, args.servers as usize).await?;
    let urls = |last: u64| -> Result<Vec<Url>> {
        discovery.targets.iter().map(|t| api::range_url(&t.url, last)).collect()
    };
    let load_urls = urls(PAYLOAD_BYTES)?;
    let ping_url = urls(0)?.swap_remove(0);
    let config = LoadConfig {
        connections: args.connections as usize,
        min_secs: args.min_duration,
        max_secs: args.max_duration,
    };

    status.show("Measuring latency…");
    let unloaded_ms = measure::latency(&ping_client, &ping_url, 5).await.ok();

    let loaded = measure::ping_in_background(ping_client.clone(), ping_url.clone());
    let download = measure::run_load(&client, Direction::Download, &load_urls, config, |bps| {
        status.show(&format!("Download  {}", format_speed(bps)))
    })
    .await;
    let loaded_ms = loaded.finish();
    let download_bps = download.context("download test failed")?;

    let upload_bps = if args.no_upload {
        None
    } else {
        let bps = measure::run_load(&client, Direction::Upload, &load_urls, config, |bps| {
            status.show(&format!("Upload    {}", format_speed(bps)))
        })
        .await
        .context("upload test failed")?;
        Some(bps)
    };

    Ok(Report {
        download_bps,
        upload_bps,
        latency: Latency { unloaded_ms, loaded_ms },
        client: discovery.client,
        servers: discovery.targets.into_iter().map(|t| t.location).collect(),
    })
}

fn print_report(report: &Report) {
    println!("  Download  {}", format_speed(report.download_bps));
    if let Some(bps) = report.upload_bps {
        println!("  Upload    {}", format_speed(bps));
    }
    println!(
        "  Latency   {} unloaded, {} loaded",
        format_ms(report.latency.unloaded_ms),
        format_ms(report.latency.loaded_ms)
    );

    let client = &report.client;
    let mut who = vec![client.location.to_string()];
    if !client.ip.is_empty() {
        who.push(client.ip.clone());
    }
    if !client.asn.is_empty() {
        who.push(format!("AS{}", client.asn));
    }
    println!("  Client    {}", who.join(" · "));

    let mut places: Vec<String> = report.servers.iter().map(ToString::to_string).collect();
    places.sort();
    places.dedup();
    println!("  Servers   {}", places.join(" | "));
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    let status = Status {
        enabled: !args.json && std::io::stderr().is_terminal(),
    };

    let result = run(&args, &status).await;
    status.clear();
    match result {
        Ok(report) if args.json => {
            println!("{}", serde_json::to_string_pretty(&report).expect("report is serialisable"));
            ExitCode::SUCCESS
        }
        Ok(report) => {
            print_report(&report);
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("fast: {e:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_speeds() {
        assert_eq!(format_speed(512_000.0), "512 Kbps");
        assert_eq!(format_speed(5_250_000.0), "5.25 Mbps");
        assert_eq!(format_speed(38_240_000.0), "38.2 Mbps");
        assert_eq!(format_speed(940_400_000.0), "940 Mbps");
        assert_eq!(format_speed(1_250_000_000.0), "1.25 Gbps");
    }

    #[test]
    fn formats_latency() {
        assert_eq!(format_ms(Some(12.4)), "12 ms");
        assert_eq!(format_ms(None), "n/a");
    }
}
