//! bench: a small, dependency-light load generator for lacho-host.
//!
//! It speaks raw HTTP/1.1 (Connection: close) over tokio TCP so we avoid heavy
//! client crates. It supports two phases:
//!
//!   spread  - hit every app id exactly once (creates N distinct apps + DBs).
//!             Used to populate the fleet so we can then measure idle RSS.
//!   load    - drive `--concurrency` workers issuing `--requests` total hits,
//!             with a skewed (hot/cold) app distribution, and report latency
//!             percentiles (client round-trip + server-reported wake time).
//!
//! Usage:
//!   bench spread --apps 10000 [--base http://127.0.0.1:8080] [--concurrency 256]
//!   bench load   --apps 10000 --requests 50000 --concurrency 200 [--hot-frac 0.05] [--hot-prob 0.8]
//!   bench load   --apps 1 --requests 5000 --concurrency 1 --path /todos   # Javy warm hit
//!   bench load   --apps 9 --requests 1000 --prefix fx --path-cycle /todos,/api/health,/api/health
//!
//! App URLs are `/{prefix}-{i}{path}` (default prefix `app`). With `--path-cycle`, path is
//! chosen by `i % cycle.len()` so a multi-framework deploy mix can be load-tested.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Clone)]
struct Args {
    phase: String,
    host: String,
    port: u16,
    apps: u64,
    requests: u64,
    concurrency: u64,
    hot_frac: f64,
    hot_prob: f64,
    /// Sub-path after `/{app_id}` (e.g. `/todos` for the Javy Express app).
    subpath: String,
    /// App id prefix: requests hit `/{prefix}-{n}…` (default `app`).
    prefix: String,
    /// If non-empty, path for app `n` is `path_cycle[n % len]` (overrides `--path`).
    path_cycle: Vec<String>,
}

fn parse_args() -> Args {
    let mut a = Args {
        phase: "load".into(),
        host: "127.0.0.1".into(),
        port: 8080,
        apps: 10_000,
        requests: 50_000,
        concurrency: 200,
        hot_frac: 0.05,
        hot_prob: 0.8,
        subpath: String::new(),
        prefix: "app".into(),
        path_cycle: Vec::new(),
    };
    let mut it = std::env::args().skip(1);
    if let Some(p) = it.next() {
        if !p.starts_with("--") {
            a.phase = p;
        }
    }
    let rest: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < rest.len() {
        let k = &rest[i];
        let mut val = |i: &mut usize| -> String {
            *i += 1;
            rest.get(*i).cloned().unwrap_or_default()
        };
        match k.as_str() {
            "--base" => {
                let v = val(&mut i);
                let v = v.trim_start_matches("http://");
                let mut parts = v.splitn(2, ':');
                a.host = parts.next().unwrap_or("127.0.0.1").to_string();
                a.port = parts.next().and_then(|s| s.parse().ok()).unwrap_or(8080);
            }
            "--apps" => a.apps = val(&mut i).parse().unwrap_or(a.apps),
            "--requests" => a.requests = val(&mut i).parse().unwrap_or(a.requests),
            "--concurrency" => a.concurrency = val(&mut i).parse().unwrap_or(a.concurrency),
            "--hot-frac" => a.hot_frac = val(&mut i).parse().unwrap_or(a.hot_frac),
            "--hot-prob" => a.hot_prob = val(&mut i).parse().unwrap_or(a.hot_prob),
            "--path" => a.subpath = val(&mut i),
            "--prefix" => a.prefix = val(&mut i),
            "--path-cycle" => {
                let v = val(&mut i);
                a.path_cycle = v
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            _ => {}
        }
        i += 1;
    }
    a
}

fn app_path(args: &Args, app: u64) -> String {
    let sub = if args.path_cycle.is_empty() {
        args.subpath.as_str()
    } else {
        args.path_cycle[(app as usize) % args.path_cycle.len()].as_str()
    };
    format!("/{}-{}{}", args.prefix, app, sub)
}

/// xorshift64* — tiny fast PRNG so we don't pull in the `rand` crate.
#[inline]
fn next_rand(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    *state = x;
    x.wrapping_mul(0x2545F4914F6CDD1D)
}

struct Outcome {
    client_us: Vec<u64>,
    server_us: Vec<u64>,
    ok: u64,
    err: u64,
    bytes: u64,
}

/// One HTTP GET over a fresh TCP connection. Returns (ok, server_wake_us, bytes).
async fn fetch(host: &str, port: u16, path: &str) -> Option<(u64, u64)> {
    let mut stream = TcpStream::connect((host, port)).await.ok()?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await.ok()?;
    let mut buf = Vec::with_capacity(8192);
    stream.read_to_end(&mut buf).await.ok()?;

    // Parse the server-reported wake time header if present.
    let mut server_us = 0u64;
    if let Some(hdr_end) = find(&buf, b"\r\n\r\n") {
        let head = &buf[..hdr_end];
        if let Some(pos) = find_ci(head, b"x-lacho-wake-micros:") {
            let after = &head[pos + b"x-lacho-wake-micros:".len()..];
            let line_end = find(after, b"\r\n").unwrap_or(after.len());
            let s = std::str::from_utf8(&after[..line_end]).unwrap_or("").trim();
            server_us = s.parse().unwrap_or(0);
        }
    }
    let ok = buf.starts_with(b"HTTP/1.1 200");
    if ok {
        Some((server_us, buf.len() as u64))
    } else {
        None
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn find_ci(hay: &[u8], needle_lower: &[u8]) -> Option<usize> {
    hay.windows(needle_lower.len())
        .position(|w| w.eq_ignore_ascii_case(needle_lower))
}

fn percentile(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((p / 100.0) * (sorted.len() as f64 - 1.0)).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn report(label: &str, mut v: Vec<u64>) {
    v.sort_unstable();
    let n = v.len();
    let mean = if n > 0 {
        v.iter().sum::<u64>() as f64 / n as f64
    } else {
        0.0
    };
    println!(
        "  {label:<14} n={n:<7} mean={:.0}us  p50={}us  p90={}us  p99={}us  max={}us",
        mean,
        percentile(&v, 50.0),
        percentile(&v, 90.0),
        percentile(&v, 99.0),
        percentile(&v, 99.9),
    );
}

#[tokio::main]
async fn main() {
    let args = parse_args();
    println!(
        "[bench] phase={} apps={} concurrency={} target={}:{} prefix={} path={} path_cycle={:?}",
        args.phase,
        args.apps,
        args.concurrency,
        args.host,
        args.port,
        args.prefix,
        args.subpath,
        args.path_cycle
    );

    let total = if args.phase == "spread" {
        args.apps
    } else {
        args.requests
    };

    let next_idx = Arc::new(AtomicU64::new(0));
    let started = Instant::now();
    let mut handles = Vec::new();

    for w in 0..args.concurrency {
        let args = args.clone();
        let next_idx = next_idx.clone();
        handles.push(tokio::spawn(async move {
            let mut rng = 0x9E3779B97F4A7C15u64 ^ (w.wrapping_mul(0xD1B54A32D192ED03));
            if rng == 0 {
                rng = 1;
            }
            let mut out = Outcome {
                client_us: Vec::new(),
                server_us: Vec::new(),
                ok: 0,
                err: 0,
                bytes: 0,
            };
            let hot_n = ((args.apps as f64 * args.hot_frac).max(1.0)) as u64;
            loop {
                let seq = next_idx.fetch_add(1, Ordering::Relaxed);
                if seq >= total {
                    break;
                }
                // Pick the app id.
                let app = if args.phase == "spread" {
                    seq % args.apps
                } else {
                    let r = next_rand(&mut rng);
                    if (r as f64 / u64::MAX as f64) < args.hot_prob {
                        next_rand(&mut rng) % hot_n
                    } else {
                        next_rand(&mut rng) % args.apps
                    }
                };
                let path = app_path(&args, app);
                let t0 = Instant::now();
                match fetch(&args.host, args.port, &path).await {
                    Some((server_us, bytes)) => {
                        out.client_us.push(t0.elapsed().as_micros() as u64);
                        out.server_us.push(server_us);
                        out.ok += 1;
                        out.bytes += bytes;
                    }
                    None => out.err += 1,
                }
            }
            out
        }));
    }

    let mut client_us = Vec::new();
    let mut server_us = Vec::new();
    let (mut ok, mut err, mut bytes) = (0u64, 0u64, 0u64);
    for h in handles {
        if let Ok(o) = h.await {
            client_us.extend(o.client_us);
            server_us.extend(o.server_us);
            ok += o.ok;
            err += o.err;
            bytes += o.bytes;
        }
    }

    let elapsed = started.elapsed().as_secs_f64();
    let rps = ok as f64 / elapsed;
    println!(
        "[bench] done in {elapsed:.2}s  ok={ok} err={err}  throughput={rps:.0} req/s  body_total={:.1}MB",
        bytes as f64 / 1e6
    );
    report("client", client_us);
    report("server-wake", server_us);
}
