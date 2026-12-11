//! Header-composition throughput harness.
//!
//! Builds a browser-like header set and composes it repeatedly. The input
//! conversion (`&str` to `String`) is part of the measured operation because
//! `HeaderComposer` owns its header vectors; the compose dedup path is the
//! target of the comparison.
//!
//! ```text
//! cargo run --release -p hpx-emulation --example compose_bench
//! cargo run --release -p hpx-emulation --example compose_bench --features 'hotpath,hotpath/hotpath-alloc'
//! ```
//!
//! `HPX_COMPOSE_ITERS` overrides the iteration count.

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

use std::{hint::black_box, time::Instant};

use hpx_emulation::fingerprint::HeaderComposer;

const ITERS: usize = 1_000_000;

const FINGERPRINT: &[(&str, &str)] = &[
    (
        "user-agent",
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/147.0.0.0",
    ),
    (
        "accept",
        "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
    ),
    ("accept-language", "en-US,en;q=0.9"),
    ("accept-encoding", "gzip, deflate, br, zstd"),
    (
        "sec-ch-ua",
        "\"Chromium\";v=\"147\", \"Not.A/Brand\";v=\"99\"",
    ),
    ("sec-ch-ua-mobile", "?0"),
    ("sec-ch-ua-platform", "\"Windows\""),
    ("sec-fetch-dest", "document"),
    ("sec-fetch-mode", "navigate"),
    ("sec-fetch-site", "none"),
];

const CUSTOM: &[(&str, &str)] = &[
    ("user-agent", "custom-agent/1.0"),
    ("x-api-key", "secret"),
    ("accept", "application/json"),
];

#[cfg_attr(
    feature = "hotpath",
    hotpath::main(percentiles = [50.0, 90.0, 99.0], limit = 20)
)]
fn main() {
    let iters = std::env::var("HPX_COMPOSE_ITERS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(ITERS);

    // Warm up allocator/TLS-free code paths.
    for _ in 0..1000 {
        black_box(
            HeaderComposer::new()
                .with_fingerprint_headers(FINGERPRINT.iter().copied())
                .with_custom_headers(CUSTOM.iter().copied())
                .compose()
                .unwrap(),
        );
    }

    let start = Instant::now();
    for _ in 0..iters {
        let headers = HeaderComposer::new()
            .with_fingerprint_headers(FINGERPRINT.iter().copied())
            .with_custom_headers(CUSTOM.iter().copied())
            .compose()
            .unwrap();
        black_box(headers);
    }
    let elapsed = start.elapsed();
    println!(
        "[compose] iters={iters} elapsed={elapsed:?} composes/s={:.0}",
        iters as f64 / elapsed.as_secs_f64(),
    );
}
