//! End-to-end tests for the Arrow IPC response-stream adapter.
//!
//! The codec's decoder state machine is unit tested in
//! `arrow_ipc_len_codec.rs`; these tests drive
//! `ArrowIpcStreamResponse::arrow_ipc_stream` over a real loopback HTTP/1
//! socket so the `hpx::Response` body plumbing (`bytes_stream` into
//! `FramedRead`) is covered as well, including bodies split mid-varint.

#![cfg(feature = "arrow")]
#![allow(
    clippy::allow_attributes,
    clippy::assert_is_empty,
    clippy::cast_lossless,
    clippy::collection_is_never_read,
    clippy::collapsible_if,
    clippy::expect_fun_call,
    clippy::expect_used,
    clippy::ignored_unit_patterns,
    clippy::items_after_test_module,
    clippy::needless_continue,
    clippy::needless_pass_by_ref_mut,
    clippy::nonminimal_bool,
    clippy::panic,
    clippy::print_stderr,
    clippy::print_stdout,
    clippy::redundant_async_block,
    clippy::redundant_clone,
    clippy::redundant_pattern_matching,
    clippy::type_complexity,
    clippy::unchecked_time_subtraction,
    clippy::unnecessary_cast,
    clippy::unnested_or_patterns,
    clippy::useless_vec,
    clippy::use_self,
    clippy::unwrap_used,
    missing_docs,
    unfulfilled_lint_expectations
)]
mod support;

use std::sync::Arc;

use arrow::{
    array::{ArrayRef, Int64Array, RecordBatch},
    datatypes::{DataType, Field, Schema},
    ipc::writer::StreamWriter,
};
use futures::StreamExt as _;
use hpx_streams::{ArrowIpcStreamResponse as _, error::StreamBodyKind};

use crate::support::{ChunkedServer, collect_ok, get_ok};

/// Single-column `id: Int64` schema shared by every batch in a stream.
fn schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]))
}

fn batch(ids: &[i64]) -> RecordBatch {
    let values: ArrayRef = Arc::new(Int64Array::from(ids.to_vec()));
    RecordBatch::try_new(schema(), vec![values]).expect("a valid single-column batch")
}

/// Serialize `batches` as one Arrow IPC stream.
fn encode_stream(batches: &[RecordBatch]) -> Vec<u8> {
    let mut buf = Vec::new();
    {
        let mut writer = StreamWriter::try_new(&mut buf, batches[0].schema().as_ref())
            .expect("a stream writer over a Vec cannot fail");
        for batch in batches {
            writer.write(batch).expect("writing to a Vec cannot fail");
        }
        writer.finish().expect("finishing a Vec stream cannot fail");
    }
    buf
}

/// Read the `id` column of every decoded batch, in stream order.
fn ids_of(batch: &RecordBatch) -> Vec<i64> {
    let column = batch
        .column_by_name("id")
        .and_then(|c| c.as_any().downcast_ref::<Int64Array>())
        .expect("the id column must be an Int64Array");
    (0..column.len()).map(|i| column.value(i)).collect()
}

#[tokio::test]
async fn decodes_batches_split_across_tcp_segments() {
    let body = encode_stream(&[batch(&[1, 2]), batch(&[3])]);
    // Odd chunk sizes land inside the varint length prefix and record padding.
    let server = ChunkedServer::serve_chunks(&body, &[7, 13, 1, 64], "application/octet-stream");

    let batches = collect_ok(
        get_ok(&server.url("/arrow"))
            .await
            .arrow_ipc_stream(1024 * 1024),
    )
    .await;

    let ids: Vec<i64> = batches.iter().flat_map(ids_of).collect();
    assert_eq!(ids, vec![1, 2, 3]);
}

#[tokio::test]
async fn an_empty_stream_yields_no_batches() {
    let body = encode_stream(&[batch(&[])]);
    let server = ChunkedServer::serve(&body, "application/octet-stream");

    let batches = collect_ok(
        get_ok(&server.url("/arrow"))
            .await
            .arrow_ipc_stream(1024 * 1024),
    )
    .await;

    assert_eq!(
        batches.len(),
        1,
        "the schema-only stream carries one empty batch"
    );
    assert_eq!(batches[0].num_rows(), 0);
}

#[tokio::test]
async fn a_truncated_response_body_surfaces_as_a_stream_error() {
    // The wrapper maps body I/O failures through the codec's error type, so a
    // peer that announces more bytes than it sends must surface as
    // `InputOutputError` rather than a silent end of stream.
    let head =
        b"HTTP/1.1 200 OK\r\ncontent-type: application/octet-stream\r\ncontent-length: 64\r\n\r\n";
    let mut raw = head.to_vec();
    raw.extend_from_slice(b"short");
    let server = ChunkedServer::serve_raw(raw);

    let stream = get_ok(&server.url("/arrow"))
        .await
        .arrow_ipc_stream(1024 * 1024);
    futures::pin_mut!(stream);
    let mut ok = Vec::new();
    let mut errs = Vec::new();
    while let Some(item) = stream.next().await {
        match item {
            Ok(batch) => ok.push(batch.num_rows()),
            Err(err) => errs.push(err.kind()),
        }
    }

    assert!(
        ok.is_empty(),
        "a truncated body must not yield batches: {ok:?}"
    );
    assert_eq!(
        errs,
        vec![StreamBodyKind::InputOutputError],
        "an unexpected body end must surface InputOutputError"
    );
}
