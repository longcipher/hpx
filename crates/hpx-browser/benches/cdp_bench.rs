#![allow(missing_docs)]
#![allow(
    clippy::allow_attributes,
    clippy::assert_is_empty,
    clippy::borrow_as_ptr,
    clippy::cast_lossless,
    clippy::collection_is_never_read,
    clippy::collapsible_if,
    clippy::duration_suboptimal_units,
    clippy::explicit_iter_loop,
    clippy::expect_fun_call,
    clippy::expect_used,
    clippy::ignore_without_reason,
    clippy::ignored_unit_patterns,
    clippy::items_after_test_module,
    clippy::iter_kv_map,
    clippy::iter_with_drain,
    clippy::let_underscore_future,
    clippy::manual_div_ceil,
    clippy::manual_string_new,
    clippy::map_unwrap_or,
    clippy::needless_borrows_for_generic_args,
    clippy::needless_continue,
    clippy::needless_pass_by_ref_mut,
    clippy::needless_raw_string_hashes,
    clippy::nonminimal_bool,
    clippy::panic,
    clippy::print_stderr,
    clippy::print_stdout,
    clippy::redundant_async_block,
    clippy::redundant_clone,
    clippy::redundant_pattern_matching,
    clippy::struct_field_names,
    clippy::type_complexity,
    clippy::unchecked_time_subtraction,
    clippy::unreadable_literal,
    clippy::unnecessary_cast,
    clippy::unnecessary_trailing_comma,
    clippy::unnested_or_patterns,
    clippy::useless_borrows_in_formatting,
    clippy::useless_vec,
    clippy::use_self,
    clippy::unwrap_used,
    unfulfilled_lint_expectations
)]
use hotpath::criterion::{Criterion, criterion_group, criterion_main};
use hpx_browser::{
    cdp_client::cdp::{CdpClient, CdpMessage},
    har::HarCapture,
};
use tokio::sync::broadcast;

fn bench_cdp_message_routing(c: &mut Criterion) {
    let mut group = c.benchmark_group("cdp_message_routing");

    group.bench_function("dispatch_event_no_pending", |b| {
        let client = CdpClient::new();
        let mut _rx = client.subscribe_events();
        b.iter(|| {
            client.dispatch_message(CdpMessage {
                id: None,
                method: Some("Page.loadEventFired".to_string()),
                params: Some(serde_json::json!({})),
                result: None,
                error: None,
                session_id: None,
            });
        });
    });

    group.bench_function("subscribe_and_dispatch_event", |b| {
        let client = CdpClient::new();
        let mut rx = client.subscribe_events();
        b.iter(|| {
            client.dispatch_message(CdpMessage {
                id: None,
                method: Some("Network.requestWillBeSent".to_string()),
                params: Some(serde_json::json!({"requestId": "r1"})),
                result: None,
                error: None,
                session_id: None,
            });
            let _ = rx.try_recv();
        });
    });

    group.finish();
}

fn bench_har_capture_overhead(c: &mut Criterion) {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let mut group = c.benchmark_group("har_capture");

    group.bench_function("capture_via_broadcast_10_requests", |b| {
        b.iter(|| {
            rt.block_on(async {
                let (tx, rx) = broadcast::channel::<CdpMessage>(64);
                let mut capture = HarCapture::new(rx, None);
                for i in 0..10 {
                    let _ = tx.send(CdpMessage {
                        id: None,
                        method: Some("Network.requestWillBeSent".to_string()),
                        params: Some(serde_json::json!({
                            "requestId": format!("req-{i}"),
                            "timestamp": 1705321845.0,
                            "request": {
                                "method": "GET",
                                "url": format!("https://example.com/page/{i}"),
                                "httpVersion": "HTTP/1.1",
                                "headers": {}
                            }
                        })),
                        result: None,
                        error: None,
                        session_id: None,
                    });
                    let _ = tx.send(CdpMessage {
                        id: None,
                        method: Some("Network.responseReceived".to_string()),
                        params: Some(serde_json::json!({
                            "requestId": format!("req-{i}"),
                            "response": {
                                "status": 200,
                                "statusText": "OK",
                                "headers": { "content-type": "text/html" },
                                "bodySize": 1024
                            }
                        })),
                        result: None,
                        error: None,
                        session_id: None,
                    });
                    let _ = tx.send(CdpMessage {
                        id: None,
                        method: Some("Network.loadingFinished".to_string()),
                        params: Some(serde_json::json!({
                            "requestId": format!("req-{i}"),
                            "encodedDataLength": 1024
                        })),
                        result: None,
                        error: None,
                        session_id: None,
                    });
                }
                drop(tx);
                capture.stop().await.expect("stop");
            });
        });
    });

    group.bench_function("har_archive_serialization", |b| {
        let archive = rt.block_on(async {
            let (tx, rx) = broadcast::channel::<CdpMessage>(64);
            let mut capture = HarCapture::new(rx, None);
            for i in 0..100 {
                let _ = tx.send(CdpMessage {
                    id: None,
                    method: Some("Network.requestWillBeSent".to_string()),
                    params: Some(serde_json::json!({
                        "requestId": format!("req-{i}"),
                        "timestamp": 1705321845.0,
                        "request": {
                            "method": "GET",
                            "url": format!("https://example.com/page/{i}"),
                            "httpVersion": "HTTP/1.1",
                            "headers": {}
                        }
                    })),
                    result: None,
                    error: None,
                    session_id: None,
                });
                let _ = tx.send(CdpMessage {
                    id: None,
                    method: Some("Network.responseReceived".to_string()),
                    params: Some(serde_json::json!({
                        "requestId": format!("req-{i}"),
                        "response": {
                            "status": 200,
                            "statusText": "OK",
                            "headers": { "content-type": "text/html" },
                            "bodySize": 1024
                        }
                    })),
                    result: None,
                    error: None,
                    session_id: None,
                });
                let _ = tx.send(CdpMessage {
                    id: None,
                    method: Some("Network.loadingFinished".to_string()),
                    params: Some(serde_json::json!({
                        "requestId": format!("req-{i}"),
                        "encodedDataLength": 1024
                    })),
                    result: None,
                    error: None,
                    session_id: None,
                });
            }
            drop(tx);
            capture.stop().await.expect("stop")
        });

        b.iter(|| {
            serde_json::to_string(&archive).expect("serialize");
        });
    });

    group.finish();
}

criterion_group!(
    benches,
    bench_cdp_message_routing,
    bench_har_capture_overhead
);
criterion_main!(benches);
