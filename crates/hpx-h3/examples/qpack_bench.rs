//! QPACK header-block encode/decode throughput harness.
//!
//! Encodes a realistic request header list repeatedly through one encoder
//! (so the dynamic table reaches steady state) and reports blocks/s. Pass
//! `decode` as the first argument to benchmark the decode path instead.
//!
//! ```text
//! cargo run --release -p hpx-h3 --example qpack_bench
//! cargo run --release -p hpx-h3 --example qpack_bench --features 'hotpath,hotpath/hotpath-alloc'
//! ```
//!
//! `HPX_QPACK_ITERS` overrides the iteration count; `HOTPATH_OUTPUT_PATH`
//! selects the profiler report destination.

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

use bytes::BytesMut;
use hpx_h3::qpack::{Decoder, Encoder, HeaderField};

const ITERS: usize = 200_000;
const TABLE_SIZE: usize = 4096;

fn fields() -> Vec<HeaderField> {
    vec![
        HeaderField::new(":method", "GET"),
        HeaderField::new(":scheme", "https"),
        HeaderField::new(":authority", "api.exchange.example"),
        HeaderField::new(":path", "/v1/market/ticker?symbol=BTCUSDT"),
        HeaderField::new("user-agent", "hpx-bench/1.0"),
        HeaderField::new("accept", "application/json"),
        HeaderField::new("accept-encoding", "gzip, br, zstd"),
        HeaderField::new("x-request-id", "01HQ8Y6R4T9V3W2X1Y0Z"),
    ]
}

fn bench_encode(iters: usize, fields: &[HeaderField]) {
    let mut encoder = Encoder::default();
    encoder.set_max_size(TABLE_SIZE).unwrap();

    let mut block = BytesMut::with_capacity(512);
    let mut encoder_stream = BytesMut::with_capacity(512);

    // Warm the dynamic table with the first block before timing.
    encoder
        .encode(0, &mut block, &mut encoder_stream, fields)
        .unwrap();
    block.clear();
    encoder_stream.clear();

    let start = Instant::now();
    let mut encoded_bytes = 0usize;
    for i in 0..iters {
        encoder
            .encode(i as u64, &mut block, &mut encoder_stream, fields)
            .unwrap();
        encoded_bytes += block.len() + encoder_stream.len();
        black_box((&block, &encoder_stream));
        block.clear();
        encoder_stream.clear();
    }
    let elapsed = start.elapsed();
    println!(
        "[qpack encode] blocks={iters} elapsed={elapsed:?} blocks/s={:.0} bytes/s={:.0}",
        iters as f64 / elapsed.as_secs_f64(),
        encoded_bytes as f64 / elapsed.as_secs_f64(),
    );
}

/// One decode call in a non-generic wrapper.
///
/// `Decoder::decode_header` is generic over `Buf`; instrumenting the concrete
/// call here gives hotpath a measurable (and allocation-attributable) frame.
#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn decode_one(decoder: &Decoder, block: &[u8]) -> usize {
    let mut slice = block;
    let decoded = decoder.decode_header(&mut slice).unwrap();
    black_box(decoded.fields.len());
    decoded.mem_size as usize
}

fn bench_decode(iters: usize, fields: &[HeaderField]) {
    // Encode one static/literal-only block (dynamic table disabled) and
    // decode it repeatedly. This isolates the header-block decode path.
    let mut encoder = Encoder::default();
    encoder.set_max_size(0).unwrap();
    let mut block = BytesMut::with_capacity(512);
    let mut encoder_stream = BytesMut::with_capacity(512);
    encoder
        .encode(0, &mut block, &mut encoder_stream, fields)
        .unwrap();
    let block = block.freeze();
    let decoder = Decoder::default();

    let start = Instant::now();
    let mut decoded_bytes = 0usize;
    for _ in 0..iters {
        decoded_bytes += decode_one(&decoder, block.as_ref());
    }
    let elapsed = start.elapsed();
    println!(
        "[qpack decode] blocks={iters} elapsed={elapsed:?} blocks/s={:.0} bytes/s={:.0}",
        iters as f64 / elapsed.as_secs_f64(),
        decoded_bytes as f64 / elapsed.as_secs_f64(),
    );
}

#[cfg_attr(
    feature = "hotpath",
    hotpath::main(percentiles = [50.0, 90.0, 99.0], limit = 30)
)]
fn main() {
    let iters = std::env::var("HPX_QPACK_ITERS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(ITERS);
    let fields = fields();
    match std::env::args().nth(1).as_deref() {
        Some("decode") => bench_decode(iters, &fields),
        _ => bench_encode(iters, &fields),
    }
}
