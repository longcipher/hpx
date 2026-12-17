//! Contention benchmark for the quota-pool acquisition fast path.
//!
//! Spawns 1/2/4/8/16 OS threads that acquire from one `QuotaPool` as fast as
//! possible. The window is one hour and the capacity is effectively unlimited,
//! so the measured path is the clock read, the atomic backoff check, and the
//! window lock/update.
//!
//! ```text
//! cargo run --release -p hpx --features exchange --example quota_bench
//! ```
//!
//! With `--features 'exchange,hotpath'` the same run emits a hotpath report
//! for the quota-pool fast path.
//!
//! `HPX_QUOTA_OPS` overrides the per-thread iteration count.

#![expect(
    clippy::print_stdout,
    reason = "benchmark harness reports quota throughput on stdout."
)]
#![expect(
    clippy::unwrap_used,
    reason = "benchmark harness treats acquisition and thread join failures as fatal."
)]

use std::{
    sync::{Arc, Barrier},
    thread,
    time::{Duration, Instant},
};

use hpx::exchange::quota::{QuotaConfig, QuotaKind, QuotaPool, SystemClock};

const DEFAULT_OPS: usize = 2_000_000;

#[cfg_attr(
    feature = "hotpath",
    hotpath::main(percentiles = [50.0, 90.0, 99.0], limit = 40)
)]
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
