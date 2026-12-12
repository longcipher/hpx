//! Low-noise HTTP/1 client micro-benchmark.
//!
//! Unlike `hpx_hotpath_load`, the server is a minimal TCP loop that writes a
//! pre-serialized response, so the measured throughput is dominated by the
//! client pipeline and the kernel rather than by axum and JSON formatting.
//! Each worker builds its URL once and reuses one keep-alive connection.
//!
//! ```text
//! cargo run --release -p hpx --example hpx_http_micro
//! cargo run --release -p hpx --example hpx_http_micro --features 'hotpath,hotpath-alloc'
//! ```
//!
//! Environment:
//! - `HPX_MICRO_TASKS` (default 8)
//! - `HPX_MICRO_PER_TASK` (default 50,000, capped at 1,000,000)
//! - `HPX_MICRO_BODY_BYTES` (default 38): response body size
//! - `HPX_RUNTIME_HANDLE=1`: bind connection tasks to the caller runtime
//! - `HOTPATH_OUTPUT_PATH` / `HOTPATH_OUTPUT_FORMAT`: profiler report

#![expect(
    clippy::print_stdout,
    reason = "benchmark harness reports measurements on stdout."
)]
#![expect(
    clippy::unwrap_used,
    reason = "benchmark harness treats setup and request failures as fatal."
)]

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
};

const TASKS: usize = 8;
const PER_TASK: usize = 50_000;
const MAX_PER_TASK: usize = 1_000_000;
const BODY_BYTES: usize = 38;

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

async fn serve_connection(mut socket: TcpStream, response: Arc<Vec<u8>>) {
    let mut scratch = vec![0u8; 8192];
    let mut head = Vec::with_capacity(1024);
    loop {
        head.clear();
        loop {
            let Ok(read) = socket.read(&mut scratch).await else {
                return;
            };
            if read == 0 {
                return;
            }
            head.extend_from_slice(&scratch[..read]);
            if head.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
            if head.len() > 64 * 1024 {
                return;
            }
        }
        if socket.write_all(&response).await.is_err() {
            return;
        }
    }
}

fn response(body_bytes: usize) -> Vec<u8> {
    let body = "x".repeat(body_bytes);
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn print_percentiles(name: &str, mut samples: Vec<Duration>) {
    if samples.is_empty() {
        return;
    }
    samples.sort_unstable();
    let len = samples.len();
    let at = |p: f64| samples[(p * (len as f64 - 1.0)) as usize].as_secs_f64() * 1e3;
    let total: u64 = samples.iter().map(|d| d.as_nanos() as u64).sum();
    let avg = total as f64 / len as f64 / 1e6;
    println!(
        "[{name}] n={len} avg={avg:.3}ms p50={:.3}ms p90={:.3}ms p99={:.3}ms p999={:.3}ms",
        at(0.5),
        at(0.9),
        at(0.99),
        at(0.999),
    );
}

#[tokio::main]
#[cfg_attr(
    feature = "hotpath",
    hotpath::main(percentiles = [50.0, 90.0, 99.0, 99.9], limit = 40)
)]
async fn main() -> Result<(), hpx::Error> {
    let tasks = env_usize("HPX_MICRO_TASKS", TASKS).max(1);
    let per_task = std::env::var("HPX_MICRO_PER_TASK")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(PER_TASK)
        .clamp(1, MAX_PER_TASK);
    let body_bytes = env_usize("HPX_MICRO_BODY_BYTES", BODY_BYTES);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let response = Arc::new(response(body_bytes));
    let connections = Arc::new(AtomicU64::new(0));
    let server_connections = Arc::clone(&connections);
    tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            server_connections.fetch_add(1, Ordering::Relaxed);
            let response = Arc::clone(&response);
            tokio::spawn(serve_connection(socket, response));
        }
    });

    let mut builder = hpx::Client::builder();
    if std::env::var("HPX_RUNTIME_HANDLE").is_ok() {
        builder = builder.runtime_handle(tokio::runtime::Handle::current());
    }
    let client = Arc::new(builder.build()?);
    let url = Arc::new(format!("http://{addr}/users/42"));

    let start = Instant::now();
    let samples = Arc::new(std::sync::Mutex::new(Vec::<Duration>::new()));
    let mut handles = Vec::with_capacity(tasks);
    for _ in 0..tasks {
        let client = Arc::clone(&client);
        let samples = Arc::clone(&samples);
        let url = Arc::clone(&url);
        handles.push(tokio::spawn(async move {
            let mut local = Vec::with_capacity(per_task);
            for _ in 0..per_task {
                let request_start = Instant::now();
                let response = client.get(url.as_str()).send().await.unwrap();
                let body = response.bytes().await.unwrap();
                assert_eq!(body.len(), body_bytes, "response body was truncated");
                local.push(request_start.elapsed());
            }
            samples.lock().unwrap().extend(local);
        }));
    }
    for handle in handles {
        handle.await.unwrap();
    }
    let total = start.elapsed();
    let samples = Arc::try_unwrap(samples).unwrap().into_inner().unwrap();

    let requests = tasks * per_task;
    println!(
        "[micro] {requests} requests in {total:?} ({:.0} req/s), body={body_bytes}B, server_conns={}",
        requests as f64 / total.as_secs_f64(),
        connections.load(Ordering::Relaxed),
    );
    print_percentiles("http", samples);
    Ok(())
}
