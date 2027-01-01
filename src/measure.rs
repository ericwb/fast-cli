//! Throughput and latency measurement against fast.com test servers.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use bytes::Bytes;
use futures_util::stream;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE};
use reqwest::{Body, Client, Url};
use tokio::task::JoinSet;

use crate::ui::Speed;

/// Size of each transfer; connections request a new one when it completes.
pub const PAYLOAD_BYTES: u64 = 25 * 1024 * 1024;
const UPLOAD_CHUNK: usize = 64 * 1024;
const SAMPLE_INTERVAL: Duration = Duration::from_millis(200);
/// The estimate must hold steady for this long before a test may end early.
const STABLE_WINDOW: f64 = 2.0;
/// Largest relative spread of the estimate within the window deemed "steady".
const STABLE_SPREAD: f64 = 0.03;
/// Give up when nothing at all has been transferred after this long.
const STALL_SECS: f64 = 10.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Download,
    Upload,
}

#[derive(Debug, Clone, Copy)]
pub struct LoadConfig {
    pub connections: usize,
    pub min_secs: f64,
    pub max_secs: f64,
}

/// Turns a series of cumulative byte counts into a speed estimate and decides
/// when that estimate has settled.
///
/// The first moments of a test are dominated by connection setup and TCP slow
/// start (and, for uploads, by socket buffers filling), so the estimate is the
/// average rate from the end of a warm-up period onwards.
#[derive(Debug)]
pub struct Meter {
    warmup: f64,
    min: f64,
    max: f64,
    base: Option<(f64, u64)>,
    last: (f64, u64),
    /// `(time, estimate)` pairs recorded after the warm-up.
    estimates: Vec<(f64, f64)>,
}

impl Meter {
    pub fn new(min_secs: f64, max_secs: f64) -> Self {
        let max = max_secs.max(min_secs);
        Self {
            warmup: (min_secs / 2.0).min(2.0),
            min: min_secs,
            max,
            base: None,
            last: (0.0, 0),
            estimates: Vec::new(),
        }
    }

    /// Record the total bytes transferred `secs` into the test.
    pub fn record(&mut self, secs: f64, bytes: u64) {
        self.last = (secs, bytes);
        match self.base {
            Some((t0, b0)) if secs > t0 => {
                let bps = (bytes - b0) as f64 * 8.0 / (secs - t0);
                self.estimates.push((secs, bps));
            }
            None if secs >= self.warmup => self.base = Some((secs, bytes)),
            _ => {}
        }
    }

    /// Current speed estimate in bits per second.
    pub fn bps(&self) -> f64 {
        match self.estimates.last() {
            // Right after the warm-up the window is too short to be meaningful.
            Some(&(t, bps)) if t - self.warmup >= 0.5 => bps,
            _ if self.last.0 > 0.0 => self.last.1 as f64 * 8.0 / self.last.0,
            _ => 0.0,
        }
    }

    /// Whether the test can stop: time is up, or the estimate has settled.
    pub fn done(&self) -> bool {
        let (now, bytes) = self.last;
        if now >= self.max || (bytes == 0 && now >= STALL_SECS) {
            return true;
        }
        if now < self.min {
            return false;
        }
        let window_start = now - STABLE_WINDOW;
        let covers_window = self
            .estimates
            .first()
            .is_some_and(|&(t, _)| t <= window_start);
        if !covers_window {
            return false;
        }
        let recent = self.estimates.iter().filter(|&&(t, _)| t >= window_start);
        let (lo, hi) = recent.fold((f64::MAX, 0.0_f64), |(lo, hi), &(_, v)| {
            (lo.min(v), hi.max(v))
        });
        hi > 0.0 && (hi - lo) / hi <= STABLE_SPREAD
    }
}

#[derive(Default)]
struct Shared {
    bytes: AtomicU64,
    succeeded: AtomicBool,
    last_error: Mutex<Option<String>>,
}

impl Shared {
    fn check_result(&self, direction: Direction) -> Result<()> {
        let error = self.last_error.lock().unwrap();
        if self.bytes.load(Ordering::Relaxed) == 0 {
            bail!("{}", error.as_deref().unwrap_or("no data transferred"));
        }
        // Upload bytes enter the counter before the server can reject the POST.
        // A slow link may still be sending its first payload at the deadline.
        if matches!(direction, Direction::Upload)
            && !self.succeeded.load(Ordering::Relaxed)
            && let Some(reason) = error.as_ref()
        {
            bail!("{reason}");
        }
        Ok(())
    }
}

async fn download_once(client: &Client, url: Url, shared: &Shared) -> reqwest::Result<()> {
    let mut response = client.get(url).send().await?.error_for_status()?;
    while let Some(chunk) = response.chunk().await? {
        shared
            .bytes
            .fetch_add(chunk.len() as u64, Ordering::Relaxed);
    }
    Ok(())
}

async fn upload_once(
    client: &Client,
    url: Url,
    chunk: Bytes,
    shared: Arc<Shared>,
) -> reqwest::Result<()> {
    // Bytes are counted as the HTTP stack takes them. That runs ahead of the
    // wire by whatever fits in the socket buffers, which fill during warm-up.
    let body = stream::unfold(PAYLOAD_BYTES, move |remaining| {
        let (chunk, shared) = (chunk.clone(), shared.clone());
        async move {
            if remaining == 0 {
                return None;
            }
            let part = chunk.slice(..chunk.len().min(remaining as usize));
            shared.bytes.fetch_add(part.len() as u64, Ordering::Relaxed);
            let left = remaining - part.len() as u64;
            Some((Ok::<_, std::io::Error>(part), left))
        }
    });
    client
        .post(url)
        .header(CONTENT_TYPE, "application/octet-stream")
        .header(CONTENT_LENGTH, PAYLOAD_BYTES)
        .body(Body::wrap_stream(body))
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

/// Incompressible filler for upload bodies.
fn noise(len: usize) -> Bytes {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend_from_slice(&state.to_le_bytes());
    }
    out.truncate(len);
    Bytes::from(out)
}

/// Saturate the link in one direction and return the measured speed.
///
/// `urls` are range URLs for [`PAYLOAD_BYTES`]; connections are spread across
/// them. `progress` receives the running result several times a second.
pub async fn run_load(
    client: &Client,
    direction: Direction,
    urls: &[Url],
    config: LoadConfig,
    mut progress: impl FnMut(&Speed),
) -> Result<Speed> {
    if urls.is_empty() {
        bail!("no test servers");
    }
    let shared = Arc::new(Shared::default());
    let chunk = noise(UPLOAD_CHUNK);

    // Dropping the set at the end of this function aborts every worker.
    let mut workers = JoinSet::new();
    for i in 0..config.connections.max(1) {
        let (client, shared, chunk) = (client.clone(), shared.clone(), chunk.clone());
        let url = urls[i % urls.len()].clone();
        workers.spawn(async move {
            loop {
                let result = match direction {
                    Direction::Download => download_once(&client, url.clone(), &shared).await,
                    Direction::Upload => {
                        upload_once(&client, url.clone(), chunk.clone(), shared.clone()).await
                    }
                };
                match result {
                    Ok(()) => shared.succeeded.store(true, Ordering::Relaxed),
                    Err(e) => {
                        *shared.last_error.lock().unwrap() = Some(e.without_url().to_string());
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                }
            }
        });
    }

    let mut meter = Meter::new(config.min_secs, config.max_secs);
    let start = Instant::now();
    let mut ticker = tokio::time::interval(SAMPLE_INTERVAL);
    ticker.tick().await; // the first tick fires immediately
    let mut speed = Speed::default();
    let mut previous = (0.0, 0);
    while !meter.done() {
        ticker.tick().await;
        let now = (
            start.elapsed().as_secs_f64(),
            shared.bytes.load(Ordering::Relaxed),
        );
        meter.record(now.0, now.1);
        speed.bps = meter.bps();
        if now.0 > previous.0 {
            speed
                .history
                .push((now.1 - previous.1) as f64 * 8.0 / (now.0 - previous.0));
        }
        previous = now;
        progress(&speed);
    }

    shared.check_result(direction)?;
    Ok(speed)
}

/// Time one minimal request/response round trip, in milliseconds.
pub async fn ping(client: &Client, url: &Url) -> Result<f64> {
    let start = Instant::now();
    client
        .get(url.clone())
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    Ok(start.elapsed().as_secs_f64() * 1000.0)
}

/// Median round-trip time of `count` pings on an established connection.
pub async fn latency(client: &Client, url: &Url, count: usize) -> Result<f64> {
    ping(client, url).await?; // pays for DNS, TCP and TLS setup
    let mut samples = Vec::with_capacity(count);
    for _ in 0..count {
        samples.push(ping(client, url).await?);
    }
    median(&mut samples).ok_or_else(|| anyhow!("no latency samples"))
}

/// Ping repeatedly until the returned handle is stopped; used to observe
/// latency while the link is busy.
pub fn ping_in_background(client: Client, url: Url) -> BackgroundPing {
    let samples = Arc::new(Mutex::new(Vec::new()));
    let sink = samples.clone();
    let task = tokio::spawn(async move {
        loop {
            if let Ok(ms) = ping(&client, &url).await {
                sink.lock().unwrap().push(ms);
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
    });
    BackgroundPing { task, samples }
}

pub struct BackgroundPing {
    task: tokio::task::JoinHandle<()>,
    samples: Arc<Mutex<Vec<f64>>>,
}

impl BackgroundPing {
    /// Stop pinging and return the median of what was observed.
    pub fn finish(self) -> Option<f64> {
        self.task.abort();
        median(&mut self.samples.lock().unwrap())
    }
}

pub fn median(samples: &mut [f64]) -> Option<f64> {
    if samples.is_empty() {
        return None;
    }
    samples.sort_by(f64::total_cmp);
    let mid = samples.len() / 2;
    Some(if samples.len().is_multiple_of(2) {
        (samples[mid - 1] + samples[mid]) / 2.0
    } else {
        samples[mid]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feed the meter a rate (bytes/second) as a function of time.
    fn drive(meter: &mut Meter, rate: impl Fn(f64) -> f64) -> f64 {
        let (mut t, mut bytes) = (0.0, 0.0);
        while !meter.done() {
            t += 0.2;
            bytes += rate(t) * 0.2;
            meter.record(t, bytes as u64);
        }
        t
    }

    #[test]
    fn steady_rate_stops_at_minimum_duration() {
        let mut meter = Meter::new(5.0, 30.0);
        let elapsed = drive(&mut meter, |_| 1_250_000.0);
        assert!((elapsed - 5.0).abs() < 0.3, "stopped at {elapsed}");
        assert!((meter.bps() - 10e6).abs() / 10e6 < 0.01, "{}", meter.bps());
    }

    #[test]
    fn warmup_is_excluded_from_the_estimate() {
        let mut meter = Meter::new(5.0, 30.0);
        drive(
            &mut meter,
            |t| if t < 1.5 { 100_000.0 } else { 1_250_000.0 },
        );
        assert!((meter.bps() - 10e6).abs() / 10e6 < 0.01, "{}", meter.bps());
    }

    #[test]
    fn unsettled_rate_runs_longer_but_not_past_maximum() {
        let mut meter = Meter::new(5.0, 12.0);
        let elapsed = drive(&mut meter, |t| 1_000_000.0 * t * t);
        assert!((elapsed - 12.0).abs() < 0.3, "stopped at {elapsed}");
    }

    #[test]
    fn stalled_transfer_gives_up_early() {
        let mut meter = Meter::new(5.0, 30.0);
        let elapsed = drive(&mut meter, |_| 0.0);
        assert!((elapsed - STALL_SECS).abs() < 0.3, "stopped at {elapsed}");
        assert_eq!(meter.bps(), 0.0);
    }

    #[test]
    fn median_of_samples() {
        assert_eq!(median(&mut []), None);
        assert_eq!(median(&mut [3.0, 1.0, 2.0]), Some(2.0));
        assert_eq!(median(&mut [4.0, 1.0, 2.0, 3.0]), Some(2.5));
    }

    #[test]
    fn upload_needs_a_success_only_if_a_request_failed() {
        let shared = Shared::default();
        assert!(shared.check_result(Direction::Upload).is_err());
        shared.bytes.store(UPLOAD_CHUNK as u64, Ordering::Relaxed);
        // A slow first request is still in flight.
        assert!(shared.check_result(Direction::Upload).is_ok());

        *shared.last_error.lock().unwrap() = Some("403 Forbidden".into());
        let error = shared.check_result(Direction::Upload).unwrap_err();
        assert_eq!(error.to_string(), "403 Forbidden");
        // Downloads only count bytes received after a successful status.
        assert!(shared.check_result(Direction::Download).is_ok());
        shared.succeeded.store(true, Ordering::Relaxed);
        assert!(shared.check_result(Direction::Upload).is_ok());
    }

    #[tokio::test]
    async fn rejected_post_cannot_produce_an_upload_speed() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream.read_exact(&mut vec![0; 256 * 1024]).unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                )
                .unwrap();
        });

        let client = Client::builder().no_proxy().build().unwrap();
        let config = LoadConfig {
            connections: 1,
            min_secs: 0.5,
            max_secs: 1.0,
        };
        let mut saw_bytes = false;
        let result = run_load(&client, Direction::Upload, &[url], config, |speed| {
            saw_bytes |= speed.bps > 0.0;
        })
        .await;
        assert!(saw_bytes);
        server.join().unwrap();
        assert!(result.is_err());
    }

    #[test]
    fn noise_has_requested_length() {
        assert_eq!(noise(1000).len(), 1000);
        assert_ne!(noise(64)[..32], noise(64)[32..]);
    }
}
