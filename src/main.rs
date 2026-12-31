mod api;
mod measure;
mod ui;

use std::io::IsTerminal;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use reqwest::{Client, Url};
use serde::Serialize;

use measure::{Direction, LoadConfig, PAYLOAD_BYTES};
use ui::{Live, Style, View};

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
    download_bps: Option<f64>,
    upload_bps: Option<f64>,
    latency: Latency,
    client: api::ClientInfo,
    servers: Vec<api::Location>,
}

impl From<View> for Report {
    fn from(view: View) -> Self {
        Self {
            download_bps: view.download.map(|s| s.bps),
            upload_bps: view.upload.map(|s| s.bps),
            latency: Latency {
                unloaded_ms: view.unloaded_ms,
                loaded_ms: view.loaded_ms,
            },
            client: view.client,
            servers: view.servers,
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

async fn run(args: &Args, live: &Live) -> Result<View> {
    let style = Style::for_terminal();
    let client = http_client()?;
    // Pings get their own connection pool so that they never queue behind,
    // or reuse a connection warmed by, the bulk transfers.
    let ping_client = http_client()?;

    live.draw(&[format!("  {}", style.dim("Finding servers…"))]);
    let discovery = api::discover(&client, args.servers as usize).await?;
    let urls = |last: u64| -> Result<Vec<Url>> {
        discovery
            .targets
            .iter()
            .map(|t| api::range_url(&t.url, last))
            .collect()
    };
    let load_urls = urls(PAYLOAD_BYTES)?;
    let ping_url = urls(0)?.swap_remove(0);
    let config = LoadConfig {
        connections: args.connections as usize,
        min_secs: args.min_duration,
        max_secs: args.max_duration,
    };

    let mut view = View {
        skip_upload: args.no_upload,
        client: discovery.client,
        servers: discovery.targets.into_iter().map(|t| t.location).collect(),
        ..View::default()
    };
    live.draw(&ui::render(&view, style));
    view.unloaded_ms = measure::latency(&ping_client, &ping_url, 5).await.ok();

    let loaded = measure::ping_in_background(ping_client.clone(), ping_url.clone());
    let download = measure::run_load(&client, Direction::Download, &load_urls, config, |speed| {
        view.download = Some(speed.clone());
        live.draw(&ui::render(&view, style));
    })
    .await;
    view.loaded_ms = loaded.finish();
    view.download = Some(download.context("download test failed")?);

    if !args.no_upload {
        let upload = measure::run_load(&client, Direction::Upload, &load_urls, config, |speed| {
            view.upload = Some(speed.clone());
            live.draw(&ui::render(&view, style));
        })
        .await;
        view.upload = Some(upload.context("upload test failed")?);
    }

    view.finished = true;
    Ok(view)
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    let live = Live::new(!args.json && std::io::stderr().is_terminal());

    let result = tokio::select! {
        result = run(&args, &live) => result,
        _ = tokio::signal::ctrl_c() => {
            live.finish();
            return ExitCode::from(130);
        }
    };
    live.finish();

    match result {
        Ok(view) if args.json => {
            let report = Report::from(view);
            println!(
                "{}",
                serde_json::to_string_pretty(&report).expect("report is serialisable")
            );
            ExitCode::SUCCESS
        }
        Ok(view) => {
            let style = if std::io::stdout().is_terminal() {
                Style::for_terminal()
            } else {
                Style { fancy: false }
            };
            if std::io::stdout().is_terminal() {
                println!();
            }
            for line in ui::render(&view, style) {
                println!("{line}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("fast: {e:#}");
            ExitCode::FAILURE
        }
    }
}
