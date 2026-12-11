//! Contention benchmark for the quota-pool acquisition fast path.
//!
//! Spawns 1/2/4/8/16 OS threads that acquire from one `QuotaPool` as fast as
//! possible. The window is one hour and the capacity is effectively unlimited,
//! so the measured path is the clock read, the atomic backoff check, and the
//! window lock/update.
//!
//! ```text
//! cargo run --release -p hpx-transport --example quota_bench
//! ```
//!
//! `HPX_QUOTA_OPS` overrides the per-thread iteration count.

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
    sync::{Arc, Barrier},
    thread,
    time::{Duration, Instant},
};

use hpx_transport::rate_limit::{QuotaConfig, QuotaKind, QuotaPool, SystemClock};

const DEFAULT_OPS: usize = 2_000_000;

fn main() {
    let ops = std::env::var("HPX_QUOTA_OPS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_OPS);

    for threads in [1usize, 2, 4, 8, 16] {
        let pool = Arc::new(QuotaPool::new(
            QuotaKind::IpWeight,
            QuotaConfig::new(u64::MAX / 4, Duration::from_secs(3600)),
            SystemClock,
        ));
        let barrier = Arc::new(Barrier::new(threads));
        let start = Instant::now();
        let mut handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            let pool = Arc::clone(&pool);
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                for _ in 0..ops {
                    pool.try_acquire(1).unwrap();
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let elapsed = start.elapsed();
        let total_ops = ops * threads;
        println!(
            "[quota] threads={threads:<2} ops={total_ops} elapsed={elapsed:?} ops/s={:.0} ns/op={:.2}",
            total_ops as f64 / elapsed.as_secs_f64(),
            elapsed.as_nanos() as f64 / total_ops as f64,
        );
    }
}
