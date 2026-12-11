//! End-to-end segmented-download harness for `hpx-dl`.
//!
//! Starts a local Range-capable HTTP server, downloads a generated file
//! through `DownloadEngine` with in-memory metadata storage, verifies every
//! byte, and reports wall time and throughput.
//!
//! ```text
//! cargo run --release -p hpx-dl --example engine_bench --features test
//! cargo run --release -p hpx-dl --example engine_bench \
//!   --features 'test,hotpath,hotpath/hotpath-alloc'
//! ```
//!
//! Environment:
//! - `HPX_DL_ENGINE_MB` (default 32)
//! - `HPX_DL_ENGINE_CONNECTIONS` (default 8)
//! - `HPX_DL_ENGINE_MIN_SEGMENT_KB` (default 1024)
//! - `HPX_DL_ENGINE_COALESCE_MS` (default 5, matching `hpx-cli`; the library
//!   default is 50 ms for callers that batch many downloads)
//! - `HOTPATH_OUTPUT_PATH` / `HOTPATH_OUTPUT_FORMAT`

#![expect(
    clippy::print_stdout,
    clippy::unwrap_used,
    reason = "benchmark harness prints its measurements"
)]
#![allow(
    clippy::allow_attributes,
    clippy::cast_precision_loss,
    clippy::items_after_test_module,
    clippy::panic,
    clippy::unreadable_literal,
    missing_docs,
    unfulfilled_lint_expectations
)]

use std::{
    fmt::Write as _,
    sync::Arc,
    time::{Duration, Instant},
};

use hpx_dl::{DownloadEngine, DownloadRequest, DownloadState, EngineConfig, MemoryStorage};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
};

const DEFAULT_MIB: usize = 32;
const DEFAULT_CONNECTIONS: usize = 8;
const DEFAULT_MIN_SEGMENT_KIB: usize = 1024;
const MIB: usize = 1024 * 1024;

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

fn payload(len: usize) -> Vec<u8> {
    (0..len).map(|index| (index % 251) as u8).collect()
}

fn parse_range(value: &str, total: usize) -> Option<(usize, usize)> {
    let raw = value.trim().strip_prefix("bytes=")?;
    let (start, end) = raw.split_once('-')?;
    let start: usize = start.parse().ok()?;
    if start >= total {
        return None;
    }
    let end = if end.is_empty() {
        total - 1
    } else {
        end.parse::<usize>().ok()?.min(total - 1)
    };
    (start <= end).then_some((start, end))
}

async fn serve_connection(mut socket: TcpStream, data: Arc<Vec<u8>>) {
    let total = data.len();
    let mut scratch = vec![0u8; 64 * 1024];
    let mut head = Vec::with_capacity(2048);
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

        let text = String::from_utf8_lossy(&head);
        let mut lines = text.split("\r\n");
        let request_line = lines.next().unwrap_or_default();
        let is_head = request_line.starts_with("HEAD ");
        let mut range = None;
        for line in lines {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            if name.trim().eq_ignore_ascii_case("range") {
                range = parse_range(value, total);
            }
        }

        let (status, start, end) = if is_head {
            (200u16, 0, total - 1)
        } else if let Some((start, end)) = range {
            (206, start, end)
        } else {
            (200, 0, total - 1)
        };
        let body = &data[start..=end];

        let mut response_head = String::with_capacity(256);
        if status == 206 {
            let _ = write!(
                response_head,
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \"bench\"\r\n\r\n",
                body.len()
            );
        } else {
            let _ = write!(
                response_head,
                "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nETag: \"bench\"\r\n\r\n"
            );
        }

        if socket.write_all(response_head.as_bytes()).await.is_err() {
            return;
        }
        if !is_head && socket.write_all(body).await.is_err() {
            return;
        }
    }
}

async fn start_server(data: Arc<Vec<u8>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            let data = Arc::clone(&data);
            tokio::spawn(serve_connection(socket, data));
        }
    });
    format!("http://{addr}/file.bin")
}

#[tokio::main]
#[cfg_attr(
    feature = "hotpath",
    hotpath::main(percentiles = [50.0, 90.0, 99.0], limit = 40)
)]
async fn main() {
    let total = env_usize("HPX_DL_ENGINE_MB", DEFAULT_MIB).max(1) * MIB;
    let connections = env_usize("HPX_DL_ENGINE_CONNECTIONS", DEFAULT_CONNECTIONS);
    let min_segment = env_usize("HPX_DL_ENGINE_MIN_SEGMENT_KB", DEFAULT_MIN_SEGMENT_KIB) * 1024;
    let data = Arc::new(payload(total));
    let url = start_server(Arc::clone(&data)).await;

    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("engine-bench.bin");

    let coalesce_ms = std::env::var("HPX_DL_ENGINE_COALESCE_MS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(5);

    let engine = DownloadEngine::builder()
        .client(hpx::Client::new())
        .storage(Arc::new(MemoryStorage::new()))
        .config(EngineConfig {
            min_segment_size: min_segment as u64,
            ..Default::default()
        })
        .max_connections(connections)
        .scheduler_coalesce_delay(Duration::from_millis(coalesce_ms))
        .build()
        .unwrap();

    let request = DownloadRequest::builder(url, &dest)
        .max_connections(connections)
        .build()
        .unwrap();
    let start = Instant::now();
    let id = engine.add(request).await.unwrap();

    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let status = engine.status(id).unwrap();
        match status.state {
            DownloadState::Completed => break,
            DownloadState::Failed => panic!("download failed"),
            _ => {}
        }
        assert!(
            Instant::now() < deadline,
            "download did not finish: {status:?}"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let elapsed = start.elapsed();

    let written = std::fs::read(&dest).unwrap();
    assert_eq!(written.len(), total, "destination size mismatch");
    assert_eq!(written, *data, "destination content mismatch");
    engine.shutdown().await.unwrap();

    println!(
        "[hpx-dl] bytes={total} connections={connections} min_segment={min_segment} elapsed={elapsed:?} throughput={:.1} MiB/s",
        total as f64 / elapsed.as_secs_f64() / MIB as f64,
    );
}
