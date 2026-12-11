//! Checksum throughput harness for `hpx-dl`.
//!
//! Writes a temporary file once, then hashes it with every supported
//! algorithm. The hashing itself is CPU-bound, so this isolates the
//! `compute_checksum`/`hash_file` path from network and segment state.
//!
//! ```text
//! cargo run --release -p hpx-dl --example checksum_bench
//! cargo run --release -p hpx-dl --example checksum_bench --features 'hotpath,hotpath/hotpath-alloc'
//! ```
//!
//! `HPX_DL_CHECKSUM_MB` overrides the file size (default 256 MiB).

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

use std::{io::Write as _, time::Instant};

use hpx_dl::{HashAlgorithm, compute_checksum};

const CHUNK: usize = 1024 * 1024;

fn file_size() -> usize {
    std::env::var("HPX_DL_CHECKSUM_MB")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(256)
        * CHUNK
}

#[tokio::main(flavor = "current_thread")]
#[cfg_attr(
    feature = "hotpath",
    hotpath::main(percentiles = [50.0, 90.0, 99.0], limit = 20)
)]
async fn main() {
    let bytes = file_size();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("checksum.bin");
    let mut file = std::fs::File::create(&path).unwrap();
    let chunk = vec![0xA5u8; CHUNK];
    for _ in 0..bytes / CHUNK {
        file.write_all(&chunk).unwrap();
    }
    file.sync_all().unwrap();
    drop(file);

    for algorithm in [
        HashAlgorithm::Md5,
        HashAlgorithm::Sha1,
        HashAlgorithm::Sha256,
        HashAlgorithm::Sha512,
    ] {
        let start = Instant::now();
        let digest = compute_checksum(&path, algorithm).await.unwrap();
        let elapsed = start.elapsed();
        println!(
            "[checksum] {algorithm:?} bytes={bytes} elapsed={elapsed:?} throughput={:.0} MiB/s digest={}",
            bytes as f64 / elapsed.as_secs_f64() / (1024.0 * 1024.0),
            &digest[..8],
        );
    }
}
