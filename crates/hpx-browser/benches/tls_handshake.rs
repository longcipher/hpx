//! Benchmarks for building browser TLS fingerprints.
//!
//! Fingerprint data has a single source of truth: `hpx-emulation`. These
//! benchmarks measure the cost of turning an [`Emulation`] profile into the
//! wire-level options `hpx` applies per connection. They used to benchmark a
//! duplicate hard-coded profile table in this crate, which has been removed.

#![allow(missing_docs)]

use hotpath::criterion::{Criterion, criterion_group, criterion_main};
use hpx::EmulationFactory as _;
use hpx_emulation::Emulation;

fn bench_fingerprint_build(c: &mut Criterion) {
    // A live TLS handshake needs a server; constructing the profile is the
    // per-connection overhead that matters here.
    let mut group = c.benchmark_group("tls");
    group.bench_function("fingerprint_chrome", |b| {
        b.iter(|| Emulation::Chrome147.emulation());
    });
    group.bench_function("fingerprint_safari", |b| {
        b.iter(|| Emulation::Safari18.emulation());
    });
    group.bench_function("fingerprint_firefox", |b| {
        b.iter(|| Emulation::Firefox135.emulation());
    });
    group.bench_function("to_tls_options", |b| {
        b.iter(|| Emulation::Chrome147.emulation().tls_options_mut().clone());
    });
    group.finish();
}

criterion_group!(benches, bench_fingerprint_build);
criterion_main!(benches);
