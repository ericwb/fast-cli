# fast-cli

A command-line internet speed test that measures the same thing
[fast.com](https://fast.com) does, against the same Netflix Open Connect
servers: download speed, upload speed, and latency (idle and under load).

```console
$ fast

  ↓ Download   364 Mbps   ▂▃▃▆▇█▆▇▄█▆▆▆▅▇▅▆▇█▇▆▆▆▆
  ↑ Upload     225 Mbps   ▄▄▄██▂▃▅▅█▇▆▇▇█████▇▇▄▇▆

    Latency   10 ms unloaded · 218 ms loaded
    Client    San Francisco, US · AS64500 · 203.0.113.7
    Servers   Los Angeles, US · San Jose, US
```

The block is drawn as soon as servers are found and fills in live; the graphs
show throughput over the course of each test.

## Install

Requires a [Rust toolchain](https://rustup.rs) (edition 2024, Rust 1.85+).

```sh
cargo install --path .     # installs the `fast` binary into ~/.cargo/bin
```

Or build without installing: `cargo build --release`, then run
`target/release/fast`.

## Usage

```
fast [OPTIONS]

    --no-upload            Skip the upload test
    --json                 Print the result as JSON
-c, --connections <N>      Number of parallel connections [default: 8]
-s, --servers <N>          Number of test servers to request from fast.com [default: 5]
    --min-duration <SECS>  Shortest time to run each of the download and upload tests [default: 5]
    --max-duration <SECS>  Longest time to wait for each test to settle [default: 30]
```

Live progress is drawn on stderr only when it is a terminal; the result goes
to stdout, so `fast --json | jq .download_bps` works as expected. Speeds in
JSON are bits per second. When stdout is not a terminal the result is plain
text without colour or graphs; set `NO_COLOR` to get the same in a terminal.

## How it works

1. **Discovery.** The API token is read from fast.com's JavaScript bundle and
   exchanged with `api.fast.com` for a handful of nearby test servers.
2. **Unloaded latency.** The median of five tiny requests over an
   already-open connection to the first server.
3. **Download.** Parallel HTTP/1.1 connections, spread across the servers,
   fetch 25 MB ranges in a loop. Meanwhile a separate connection keeps
   pinging to obtain the *loaded* latency.
4. **Upload.** The same, with POSTs of incompressible data.

Each test ignores a short warm-up (connection setup, TCP slow start), then
reports the average rate since. It ends once that figure has held within 3%
for two seconds, subject to the minimum and maximum durations.

This is an unofficial tool, not affiliated with Netflix. It relies on the
private API behind fast.com, which may change without notice.
