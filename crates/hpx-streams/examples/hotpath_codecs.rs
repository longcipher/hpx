//! CPU-bound throughput harness for the `hpx-streams` decoders.
//!
//! Builds one in-memory `hpx::Response` per format (JSON array, JSON Lines,
//! CSV, length-prefixed Protobuf) and drains it through the public streaming
//! APIs. No sockets are involved, so the measured time is the codec path
//! rather than loopback I/O.
//!
//! Run one format at a time so hotpath reports are not mixed:
//!
//! ```text
//! cargo run --release -p hpx-streams --example hotpath_codecs \
//!   --features 'json,csv,protobuf,hotpath,hotpath-alloc' -- csv
//! ```
//!
//! The default item count is 200,000; override it with `HPX_CODEC_ITEMS`.
//! `HOTPATH_OUTPUT_PATH` / `HOTPATH_OUTPUT_FORMAT` select the hotpath report
//! destination.

#![expect(
    clippy::print_stdout,
    clippy::unwrap_used,
    reason = "benchmark harness prints its measurements"
)]
#![allow(
    clippy::allow_attributes,
    clippy::cast_precision_loss,
    clippy::collection_is_never_read,
    clippy::items_after_test_module,
    clippy::panic,
    clippy::redundant_clone,
    clippy::unreadable_literal,
    clippy::unused_trait_names,
    missing_docs,
    unfulfilled_lint_expectations
)]

use std::{
    fmt::Write as _,
    hint::black_box,
    time::{Duration, Instant},
};

use futures::{Stream, StreamExt as _};
use hpx_streams::{CsvStreamResponse as _, JsonStreamResponse as _, ProtobufStreamResponse as _};
use prost::Message as _;
use serde::Deserialize;

const DEFAULT_ITEMS: usize = 200_000;

#[expect(
    dead_code,
    reason = "fields are populated by the deserializer; the whole item is black-boxed"
)]
#[derive(Debug, Deserialize)]
struct JsonRecord {
    id: u64,
    symbol: String,
    price: f64,
    qty: f64,
}

#[expect(
    dead_code,
    reason = "fields are populated by the deserializer; the whole item is black-boxed"
)]
#[derive(Debug, Deserialize)]
struct CsvRecord {
    id: u64,
    symbol: String,
    price: f64,
    qty: f64,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ProtoRecord {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(string, tag = "2")]
    symbol: String,
    #[prost(double, tag = "3")]
    price: f64,
    #[prost(double, tag = "4")]
    qty: f64,
}

fn items() -> usize {
    std::env::var("HPX_CODEC_ITEMS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_ITEMS)
}

fn json_array(items: usize) -> Vec<u8> {
    let mut out = String::with_capacity(items * 80);
    out.push('[');
    for id in 0..items {
        if id > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            r#"{{"id":{id},"symbol":"BTCUSDT","price":67213.5,"qty":1.25}}"#
        );
    }
    out.push(']');
    out.into_bytes()
}

fn json_lines(items: usize) -> Vec<u8> {
    let mut out = String::with_capacity(items * 80);
    for id in 0..items {
        let _ = writeln!(
            out,
            r#"{{"id":{id},"symbol":"BTCUSDT","price":67213.5,"qty":1.25}}"#
        );
    }
    out.into_bytes()
}

fn csv(items: usize) -> Vec<u8> {
    let mut out = String::with_capacity(items * 40);
    out.push_str("id,symbol,price,qty\n");
    for id in 0..items {
        let _ = writeln!(out, "{id},BTCUSDT,67213.5,1.25");
    }
    out.into_bytes()
}

fn push_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(u8::try_from(value & 0x7f).unwrap() | 0x80);
        value >>= 7;
    }
    out.push(u8::try_from(value).unwrap());
}

fn protobuf(items: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(items * 40);
    for id in 0..items {
        let record = ProtoRecord {
            id: u64::try_from(id).unwrap(),
            symbol: "BTCUSDT".to_owned(),
            price: 67213.5,
            qty: 1.25,
        };
        push_varint(&mut out, record.encoded_len() as u64);
        record.encode(&mut out).unwrap();
    }
    out
}

fn response(body: Vec<u8>) -> hpx::Response {
    hpx::Response::from_http(
        http::Uri::from_static("http://bench.local/stream"),
        http::Response::new(hpx::Body::from(body)),
    )
}

async fn drain<S, T, E>(stream: S) -> usize
where
    S: Stream<Item = Result<T, E>>,
    E: std::fmt::Debug,
{
    futures::pin_mut!(stream);
    let mut count = 0usize;
    while let Some(item) = stream.next().await {
        black_box(item.unwrap());
        count += 1;
    }
    count
}

async fn run(format: &str, items: usize) -> (Duration, usize) {
    let start = Instant::now();
    let count = match format {
        "json-array" => {
            let payload = json_array(items);
            let stream = response(payload).json_array_stream::<JsonRecord>(1 << 20);
            drain(stream).await
        }
        "json-nl" => {
            let payload = json_lines(items);
            let stream = response(payload).json_nl_stream::<JsonRecord>(1 << 20);
            drain(stream).await
        }
        "csv" => {
            let payload = csv(items);
            let stream = response(payload).csv_stream::<CsvRecord>(1 << 20, true, b',');
            drain(stream).await
        }
        "protobuf" => {
            let payload = protobuf(items);
            let stream = response(payload).protobuf_stream::<ProtoRecord>(1 << 20);
            drain(stream).await
        }
        other => panic!("unknown format {other}"),
    };
    (start.elapsed(), count)
}

#[tokio::main]
#[cfg_attr(
    feature = "hotpath",
    hotpath::main(percentiles = [50.0, 90.0, 99.0], limit = 40)
)]
async fn main() {
    let format = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "json-array".to_owned());
    let items = items();
    let (elapsed, count) = run(&format, items).await;
    let seconds = elapsed.as_secs_f64();
    println!(
        "[{format}] items={count} elapsed={elapsed:?} items/s={:.0}",
        count as f64 / seconds
    );
    assert_eq!(count, items, "{format} dropped items");
}
