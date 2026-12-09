//! CDP integration tests for hpxless.
//!
//! Tests the CDP protocol end-to-end: server lifecycle, navigation,
//! evaluation, events, and multi-page support.

#![expect(
    clippy::print_stdout,
    reason = "integration test prints server logs to stdout"
)]
#![expect(
    clippy::print_stderr,
    reason = "integration test prints server logs to stderr"
)]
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
    missing_docs,
    unfulfilled_lint_expectations
)]
use futures_util::{SinkExt, StreamExt};
use hpx_browser::protocol::CdpServer;
use hpx_yawc::{Frame, WebSocket, frame::OpCode};
use serde_json::json;

struct CdpClient {
    ws: hpx_yawc::TcpWebSocket,
    next_id: u64,
    events: Vec<serde_json::Value>,
}

impl CdpClient {
    async fn connect(port: u16) -> Self {
        let url: url::Url = format!("ws://127.0.0.1:{port}").parse().unwrap();
        let ws = WebSocket::connect(url).await.expect("connect to CDP");
        Self {
            ws,
            next_id: 1,
            events: Vec::new(),
        }
    }

    async fn send(&mut self, method: &str, params: serde_json::Value) -> serde_json::Value {
        self.send_with_session(None, method, params).await
    }

    async fn start(&mut self, method: &str, params: serde_json::Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({"id": id, "method": method, "params": params});
        self.ws
            .send(Frame::text(msg.to_string()))
            .await
            .expect(&format!("start {method}"));
        id
    }

    async fn next_message(&mut self) -> serde_json::Value {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), self.ws.next())
            .await
            .expect("CDP message timeout")
            .expect("CDP connection closed");
        let text = frame.as_str().expect("text frame");
        let value: serde_json::Value = serde_json::from_str(text).expect("valid CDP JSON");
        if value.get("id").is_none() {
            self.events.push(value.clone());
        }
        value
    }

    async fn send_with_session(
        &mut self,
        session_id: Option<&str>,
        method: &str,
        params: serde_json::Value,
    ) -> serde_json::Value {
        let id = self.next_id;
        self.next_id += 1;
        let mut msg = json!({"id": id, "method": method, "params": params});
        if let Some(session_id) = session_id {
            msg["sessionId"] = json!(session_id);
        }
        self.ws
            .send(Frame::text(msg.to_string()))
            .await
            .expect(&format!("send {method}"));

        while let Some(frame) = self.ws.next().await {
            if frame.opcode() == OpCode::Text {
                let text = frame.as_str().expect("text frame decode");
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
                    if value.get("id").is_none() {
                        self.events.push(value);
                        continue;
                    }
                    if value.get("id").and_then(serde_json::Value::as_u64) == Some(id) {
                        return value;
                    }
                }
            }
        }
        panic!("no {method} response received");
    }

    fn take_events(&mut self) -> Vec<serde_json::Value> {
        std::mem::take(&mut self.events)
    }
}

// ── Server Lifecycle ─────────────────────────────────────────────────────

#[tokio::test]
async fn server_starts_on_ephemeral_port() {
    let server = CdpServer::start_ephemeral("").unwrap();
    assert!(server.port() > 0, "port should be nonzero");
    drop(server);
}

#[tokio::test]
async fn server_starts_with_html() {
    let server = CdpServer::start("<html><body>hello</body></html>", 0, false, None).unwrap();
    assert!(server.port() > 0);
    drop(server);
}

#[tokio::test]
async fn server_starts_with_stealth() {
    let server = CdpServer::start("", 0, true, None).unwrap();
    assert!(server.port() > 0);
    drop(server);
}

// ── Browser.getVersion ───────────────────────────────────────────────────

#[tokio::test]
async fn browser_get_version() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;

    let resp = client.send("Browser.getVersion", json!({})).await;
    let result = resp.get("result").expect("result field");
    assert!(
        result.get("protocolVersion").is_some(),
        "should have protocolVersion"
    );
    assert!(result.get("product").is_some(), "should have product");
}

// ── Runtime.evaluate ─────────────────────────────────────────────────────

#[tokio::test]
async fn runtime_evaluate_simple_expression() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;

    let resp = client
        .send(
            "Runtime.evaluate",
            json!({"expression": "1 + 2", "returnByValue": true}),
        )
        .await;
    let value = resp
        .get("result")
        .and_then(|r| r.get("result"))
        .and_then(|r| r.get("value"))
        .and_then(serde_json::Value::as_i64);
    assert_eq!(value, Some(3), "1+2 should equal 3");
}

#[tokio::test]
async fn runtime_evaluate_string() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;

    let resp = client
        .send(
            "Runtime.evaluate",
            json!({"expression": "'hello ' + 'world'", "returnByValue": true}),
        )
        .await;
    let value = resp
        .get("result")
        .and_then(|r| r.get("result"))
        .and_then(|r| r.get("value"))
        .and_then(serde_json::Value::as_str);
    assert_eq!(value, Some("hello world"));
}

#[tokio::test]
async fn runtime_evaluate_boolean() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;

    let resp = client
        .send(
            "Runtime.evaluate",
            json!({"expression": "true", "returnByValue": true}),
        )
        .await;
    let value = resp
        .get("result")
        .and_then(|r| r.get("result"))
        .and_then(|r| r.get("value"))
        .and_then(serde_json::Value::as_bool);
    assert_eq!(value, Some(true));
}

// ── Page.navigate + Lifecycle Events ─────────────────────────────────────

#[tokio::test]
async fn page_navigate_with_data_url() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;

    // Enable Page domain for lifecycle events
    client.send("Page.enable", json!({})).await;

    let resp = client
        .send(
            "Page.navigate",
            json!({"url": "data:text/html,<h1>Hello</h1>"}),
        )
        .await;

    // Should get a frameId
    let frame_id = resp.get("result").and_then(|r| r.get("frameId"));
    assert!(frame_id.is_some(), "should return frameId");

    // Should receive lifecycle events
    let events = client.take_events();
    let event_methods: Vec<_> = events
        .iter()
        .map(|e| {
            e.get("method")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
        })
        .collect();

    assert!(
        event_methods.contains(&"Page.frameNavigated"),
        "should receive Page.frameNavigated, got: {event_methods:?}"
    );
    assert!(
        event_methods.contains(&"Page.loadEventFired"),
        "should receive Page.loadEventFired, got: {event_methods:?}"
    );
}

#[tokio::test]
async fn page_navigate_with_network_events() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;

    // Enable both Page and Network domains
    client.send("Page.enable", json!({})).await;
    client.send("Network.enable", json!({})).await;

    client
        .send(
            "Page.navigate",
            json!({"url": "data:text/html,<p>test</p>"}),
        )
        .await;

    let events = client.take_events();
    let event_methods: Vec<_> = events
        .iter()
        .map(|e| {
            e.get("method")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
        })
        .collect();

    assert!(
        event_methods.contains(&"Network.requestWillBeSent"),
        "should receive Network.requestWillBeSent, got: {event_methods:?}"
    );
    assert!(
        event_methods.contains(&"Network.responseReceived"),
        "should receive Network.responseReceived, got: {event_methods:?}"
    );
}

#[tokio::test]
async fn page_navigate_reports_subresources_and_their_bodies() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let read = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                let (content_type, body) = if request.starts_with("GET /style.css") {
                    ("text/css", "body { color: red }")
                } else {
                    (
                        "text/html",
                        "<html><head><link rel=\"stylesheet\" href=\"/style.css\"></head><body>x</body></html>",
                    )
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    let cdp = CdpServer::start_with_options(
        "",
        0,
        false,
        None,
        hpx_browser::protocol::ServerOptions {
            allow_private_network: true,
            ..Default::default()
        },
    )
    .unwrap();
    let mut client = CdpClient::connect(cdp.port()).await;
    client.send("Network.enable", json!({})).await;
    client
        .send("Page.navigate", json!({ "url": format!("http://{addr}/") }))
        .await;

    let events = client.take_events();
    let requests: Vec<_> = events
        .iter()
        .filter(|event| event["method"] == "Network.requestWillBeSent")
        .collect();
    let style_request = requests
        .iter()
        .find(|event| {
            event["params"]["request"]["url"]
                .as_str()
                .is_some_and(|url| url.ends_with("/style.css"))
        })
        .expect("stylesheet request event");
    let request_id = style_request["params"]["requestId"]
        .as_str()
        .expect("request id")
        .to_string();
    assert!(
        events
            .iter()
            .any(|event| event["method"] == "Network.responseReceived"
                && event["params"]["requestId"] == request_id),
        "missing response for {request_id}: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| event["method"] == "Network.loadingFinished"
                && event["params"]["requestId"] == request_id),
        "missing finish for {request_id}: {events:?}"
    );

    let body = client
        .send(
            "Network.getResponseBody",
            json!({ "requestId": request_id }),
        )
        .await;
    let decoded = base64_decode(body["result"]["body"].as_str().expect("body"));
    assert!(
        String::from_utf8_lossy(&decoded).contains("color: red"),
        "{body}"
    );

    server.abort();
}

#[tokio::test]
async fn page_navigate_can_target_a_child_frame() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let read = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                let (status, body) = if request.starts_with("GET /child") {
                    ("200 OK", "<html><body>old</body></html>")
                } else if request.starts_with("GET /new") {
                    ("200 OK", "<html><body>new</body></html>")
                } else if request.starts_with("GET / ") || request.starts_with("GET / HTTP") {
                    (
                        "200 OK",
                        "<html><body><iframe src=\"/child\"></iframe></body></html>",
                    )
                } else {
                    ("404 Not Found", "missing")
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    let cdp = CdpServer::start_with_options(
        "",
        0,
        false,
        None,
        hpx_browser::protocol::ServerOptions {
            allow_private_network: true,
            ..Default::default()
        },
    )
    .unwrap();
    let mut client = CdpClient::connect(cdp.port()).await;
    client.send("Page.enable", json!({})).await;
    client.send("Runtime.enable", json!({})).await;
    client
        .send("Page.navigate", json!({ "url": format!("http://{addr}/") }))
        .await;

    let tree = client.send("Page.getFrameTree", json!({})).await;
    let frame_id = tree["result"]["frameTree"]["childFrames"][0]["frame"]["id"]
        .as_str()
        .expect("child frame id")
        .to_string();

    let navigated = client
        .send(
            "Page.navigate",
            json!({ "frameId": frame_id, "url": format!("http://{addr}/new") }),
        )
        .await;
    assert_eq!(navigated["result"]["frameId"], frame_id, "{navigated}");

    let tree2 = client.send("Page.getFrameTree", json!({})).await;
    let child_url = tree2["result"]["frameTree"]["childFrames"][0]["frame"]["url"]
        .as_str()
        .unwrap_or_default();
    assert_eq!(child_url, format!("http://{addr}/new"), "{tree2}");

    let text = client
        .send(
            "Runtime.evaluate",
            json!({
                "expression": "document.body.textContent",
                "contextId": 2,
                "returnByValue": true,
            }),
        )
        .await;
    assert_eq!(text["result"]["result"]["value"], "new", "{text}");

    server.abort();
}

// ── DOM.getDocument ──────────────────────────────────────────────────────

#[tokio::test]
async fn dom_get_document() {
    let server = CdpServer::start("<html><body>test</body></html>", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;

    client.send("DOM.enable", json!({})).await;
    let resp = client.send("DOM.getDocument", json!({})).await;

    let root = resp.get("result").and_then(|r| r.get("root"));
    assert!(root.is_some(), "should return root node");
}

// ── Multiple Sequential Connections ───────────────────────────────────────
// Note: V8 isolates are !Send, so true concurrent connections across threads
// will crash. The CDP server uses spawn_local (same thread). Testing sequential
// connections verifies the server handles multiple accept cycles.

#[tokio::test]
async fn multiple_sequential_connections() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let port = server.port();

    for i in 0..5 {
        let mut client = CdpClient::connect(port).await;
        let resp = client
            .send(
                "Runtime.evaluate",
                json!({"expression": format!("{i} * 10"), "returnByValue": true}),
            )
            .await;
        let value = resp
            .get("result")
            .and_then(|r| r.get("result"))
            .and_then(|r| r.get("value"))
            .and_then(serde_json::Value::as_i64);
        assert_eq!(value, Some(i * 10));
    }
}

// ── Unknown Method Error ─────────────────────────────────────────────────

#[tokio::test]
async fn unknown_method_returns_error() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;

    let resp = client.send("FakeMethod.doesNotExist", json!({})).await;
    let error = resp.get("error");
    assert!(error.is_some(), "unknown method should return error");
    let code = error
        .and_then(|e| e.get("code"))
        .and_then(serde_json::Value::as_i64);
    assert_eq!(code, Some(-32601), "should return method not found error");
}

// ── Page.enable + DOM.enable ─────────────────────────────────────────────

#[tokio::test]
async fn page_enable_returns_ok() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;

    let resp = client.send("Page.enable", json!({})).await;
    assert!(resp.get("result").is_some(), "Page.enable should succeed");
}

#[tokio::test]
async fn network_enable_returns_ok() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;

    let resp = client.send("Network.enable", json!({})).await;
    assert!(
        resp.get("result").is_some(),
        "Network.enable should succeed"
    );
}

// ── Runtime.evaluate with Initial HTML ───────────────────────────────────

#[tokio::test]
async fn evaluate_after_initial_html() {
    let html = r#"<html><body><p>Hello</p></body></html>"#;
    let server = CdpServer::start(html, 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;

    // Use document.body.textContent since querySelector is not yet implemented
    let resp = client
        .send(
            "Runtime.evaluate",
            json!({"expression": "document.body.textContent.trim()", "returnByValue": true}),
        )
        .await;
    let value = resp
        .get("result")
        .and_then(|r| r.get("result"))
        .and_then(|r| r.get("value"))
        .and_then(serde_json::Value::as_str);
    assert_eq!(value, Some("Hello"), "should read DOM content");
}

// ── HTTP Endpoints ───────────────────────────────────────────────────────

#[tokio::test]
async fn http_hello_endpoint() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let port = server.port();

    let mut stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{port}"))
        .await
        .expect("connect");
    tokio::io::AsyncWriteExt::write_all(
        &mut stream,
        b"GET /hello HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();

    let mut buf = vec![0u8; 4096];
    let n = tokio::io::AsyncReadExt::read(&mut stream, &mut buf)
        .await
        .unwrap();
    let response = String::from_utf8_lossy(&buf[..n]);
    assert!(response.contains("200 OK"), "should return 200: {response}");
}

#[tokio::test]
async fn http_json_version_endpoint() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let port = server.port();

    let mut stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{port}"))
        .await
        .expect("connect");
    tokio::io::AsyncWriteExt::write_all(
        &mut stream,
        b"GET /json/version HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();

    let mut buf = vec![0u8; 4096];
    let n = tokio::io::AsyncReadExt::read(&mut stream, &mut buf)
        .await
        .unwrap();
    let response = String::from_utf8_lossy(&buf[..n]);
    assert!(response.contains("200 OK"), "should return 200: {response}");
}

// ── Runtime value semantics ──────────────────────────────────────────────

#[tokio::test]
async fn runtime_evaluate_object_returns_structured_value() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;

    let resp = client
        .send(
            "Runtime.evaluate",
            json!({
                "expression": "({ a: 1, b: [2, 'x'], c: null })",
                "returnByValue": true,
            }),
        )
        .await;
    assert_eq!(
        resp["result"]["result"]["value"],
        json!({ "a": 1, "b": [2, "x"], "c": null }),
        "object must survive the CDP boundary: {resp}"
    );
    assert_eq!(resp["result"]["result"]["type"], "object");
}

#[tokio::test]
async fn runtime_evaluate_reports_unserializable_numbers() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;

    for (expression, expected) in [
        ("NaN", "NaN"),
        ("Infinity", "Infinity"),
        ("-Infinity", "-Infinity"),
        ("-0", "-0"),
        ("123n", "123n"),
    ] {
        let resp = client
            .send(
                "Runtime.evaluate",
                json!({ "expression": expression, "returnByValue": true }),
            )
            .await;
        assert_eq!(
            resp["result"]["result"]["unserializableValue"], expected,
            "{expression}: {resp}"
        );
    }
}

#[tokio::test]
async fn runtime_evaluate_await_promise() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;

    let resp = client
        .send(
            "Runtime.evaluate",
            json!({
                "expression": "Promise.resolve({ ok: true, count: 3 })",
                "returnByValue": true,
                "awaitPromise": true,
            }),
        )
        .await;
    assert_eq!(
        resp["result"]["result"]["value"],
        json!({ "ok": true, "count": 3 }),
        "promise result: {resp}"
    );
}

#[tokio::test]
async fn runtime_call_function_on_dom_node() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;

    client.send("Page.enable", json!({})).await;
    client
        .send(
            "Page.navigate",
            json!({ "url": "data:text/html,<div id=root><span class=x>one</span><span class=x>two</span></div>" }),
        )
        .await;

    let doc = client.send("DOM.getDocument", json!({ "depth": -1 })).await;
    let root = doc["result"]["root"]["nodeId"].as_u64().expect("root id");
    assert!(root > 0);

    let found = client
        .send(
            "DOM.querySelector",
            json!({ "nodeId": root, "selector": "#root > span.x" }),
        )
        .await;
    let node_id = found["result"]["nodeId"].as_u64().expect("span id");
    assert!(node_id > 0, "selector should match: {found}");

    let resolved = client
        .send("DOM.resolveNode", json!({ "nodeId": node_id }))
        .await;
    let object_id = resolved["result"]["object"]["objectId"]
        .as_str()
        .expect("objectId")
        .to_string();

    let called = client
        .send(
            "Runtime.callFunctionOn",
            json!({
                "objectId": object_id,
                "functionDeclaration": "function () { return this.textContent; }",
                "returnByValue": true,
            }),
        )
        .await;
    assert_eq!(called["result"]["result"]["value"], "one", "{called}");
}

#[tokio::test]
async fn dom_get_box_model_returns_a_quad() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;

    client.send("Page.enable", json!({})).await;
    client
        .send(
            "Page.navigate",
            json!({ "url": "data:text/html,<div id=box style='width:100px;height:40px'>box</div>" }),
        )
        .await;

    let doc = client.send("DOM.getDocument", json!({ "depth": -1 })).await;
    let root = doc["result"]["root"]["nodeId"].as_u64().expect("root id");
    let found = client
        .send(
            "DOM.querySelector",
            json!({ "nodeId": root, "selector": "#box" }),
        )
        .await;
    let node_id = found["result"]["nodeId"].as_u64().expect("box id");

    let model = client
        .send("DOM.getBoxModel", json!({ "nodeId": node_id }))
        .await;
    let quad = model["result"]["model"]["content"]
        .as_array()
        .expect("content quad");
    assert_eq!(quad.len(), 8, "CDP quad has four points: {model}");
    assert!(
        model["result"]["model"]["width"].as_f64().unwrap_or(0.0) > 0.0,
        "expected a non-zero width: {model}"
    );
}

// ── Connection isolation ─────────────────────────────────────────────────

async fn slow_html_server(delay: std::time::Duration) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                tokio::time::sleep(delay).await;
                let body = "<html><head><title>slow</title></head><body><h1>ok</h1></body></html>";
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (format!("http://{addr}/"), handle)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_clients_do_not_serialize_on_a_global_v8_lock() {
    let (url, server) = slow_html_server(std::time::Duration::from_millis(600)).await;
    let cdp = CdpServer::start_with_options(
        "",
        0,
        false,
        None,
        hpx_browser::protocol::ServerOptions {
            allow_private_network: true,
            ..Default::default()
        },
    )
    .unwrap();
    let port = cdp.port();

    let started = std::time::Instant::now();
    let clients = (0..5).map(|_| {
        let url = url.clone();
        async move {
            let mut client = CdpClient::connect(port).await;
            client.send("Page.enable", json!({})).await;
            let nav = client.send("Page.navigate", json!({ "url": url })).await;
            assert!(nav.get("result").is_some(), "navigate: {nav}");
            let title = client
                .send(
                    "Runtime.evaluate",
                    json!({ "expression": "document.title", "returnByValue": true }),
                )
                .await;
            assert_eq!(title["result"]["result"]["value"], "slow");
        }
    });
    futures_util::future::join_all(clients).await;
    let elapsed = started.elapsed();
    server.abort();

    assert!(
        elapsed < std::time::Duration::from_millis(2200),
        "5 clients x 600ms should overlap, took {elapsed:?}"
    );
}

// ── Multi-target sessions ────────────────────────────────────────────────

#[tokio::test]
async fn target_create_attach_and_flat_session_routing() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;

    let targets = client.send("Target.getTargets", json!({})).await;
    assert_eq!(targets["result"]["targetInfos"][0]["targetId"], "target-1");

    let created = client
        .send(
            "Target.createTarget",
            json!({ "url": "data:text/html,<html><body><h1>second</h1></body></html>" }),
        )
        .await;
    let target_id = created["result"]["targetId"]
        .as_str()
        .expect("targetId")
        .to_string();
    assert_ne!(target_id, "target-1");

    let attached = client
        .send(
            "Target.attachToTarget",
            json!({ "targetId": target_id, "flatten": true }),
        )
        .await;
    let session_id = attached["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_string();

    let title = client
        .send_with_session(
            Some(&session_id),
            "Runtime.evaluate",
            json!({ "expression": "document.querySelector('h1').textContent", "returnByValue": true }),
        )
        .await;
    assert_eq!(title["result"]["result"]["value"], "second", "{title}");

    // The default target is still independent.
    let default_title = client
        .send(
            "Runtime.evaluate",
            json!({ "expression": "document.querySelector('h1') === null", "returnByValue": true }),
        )
        .await;
    assert_eq!(default_title["result"]["result"]["value"], true);

    let closed = client
        .send("Target.closeTarget", json!({ "targetId": target_id }))
        .await;
    assert_eq!(closed["result"]["success"], true);
}

#[tokio::test]
async fn closing_the_last_target_keeps_browser_commands_alive() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;

    let closed = client
        .send("Target.closeTarget", json!({ "targetId": "target-1" }))
        .await;
    assert_eq!(closed["result"]["success"], true);

    // Before the fix this indexed `targets[0]` on an empty vector and killed
    // the connection task.
    let version = client.send("Browser.getVersion", json!({})).await;
    assert!(
        version["result"]["product"]
            .as_str()
            .is_some_and(|product| product.contains("hpx-browser")),
        "{version}"
    );
}

// ── Rendering ────────────────────────────────────────────────────────────

#[tokio::test]
async fn page_capture_screenshot_returns_non_empty_png() {
    let server = CdpServer::start(
        "<html><body><div style='width:120px;height:60px;background:#3366cc'>shot</div></body></html>",
        0,
        false,
        None,
    )
    .unwrap();
    let mut client = CdpClient::connect(server.port()).await;
    client.send("Page.enable", json!({})).await;

    let shot = client
        .send(
            "Page.captureScreenshot",
            json!({ "format": "png", "captureBeyondViewport": false }),
        )
        .await;
    let data = shot["result"]["data"].as_str().expect("screenshot data");
    let bytes = base64_decode(data);
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "not a PNG: {shot}");
}

#[tokio::test]
async fn page_print_to_pdf_returns_a_pdf() {
    let server = CdpServer::start("<html><body><p>pdf</p></body></html>", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;
    let pdf = client
        .send("Page.printToPDF", json!({ "printBackground": true }))
        .await;
    let data = pdf["result"]["data"].as_str().expect("pdf data");
    let bytes = base64_decode(data);
    assert_eq!(&bytes[..4], b"%PDF", "not a PDF: {pdf}");
}

#[tokio::test]
async fn page_print_to_pdf_paginates_tall_documents() {
    let server = CdpServer::start(
        "<html><body><div style='height:6000px;background:#eeeeee'></div></body></html>",
        0,
        false,
        None,
    )
    .unwrap();
    let mut client = CdpClient::connect(server.port()).await;
    let pdf = client.send("Page.printToPDF", json!({})).await;
    let bytes = base64_decode(pdf["result"]["data"].as_str().expect("pdf data"));
    let document = lopdf::Document::load_mem(&bytes).expect("valid PDF");
    let pages = document.get_pages();
    assert!(
        pages.len() >= 2,
        "expected a paginated PDF, got {} pages: {pdf}",
        pages.len()
    );
    let page_id = *pages.values().next().expect("page");
    let dict = document.get_dictionary(page_id).expect("page dict");
    let media = dict
        .get(b"MediaBox")
        .expect("MediaBox")
        .as_array()
        .expect("array");
    let width = media[2].as_float().expect("width");
    let height = media[3].as_float().expect("height");
    assert!((width - 595.28).abs() < 0.5, "A4 width was {width}");
    assert!((height - 841.89).abs() < 0.5, "A4 height was {height}");
}

#[tokio::test]
async fn page_print_to_pdf_honours_paper_size() {
    let server =
        CdpServer::start("<html><body><p>poster</p></body></html>", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;
    let pdf = client
        .send(
            "Page.printToPDF",
            json!({ "paperWidth": 5.0, "paperHeight": 7.0, "marginTop": 0.5 }),
        )
        .await;
    let bytes = base64_decode(pdf["result"]["data"].as_str().expect("pdf data"));
    let document = lopdf::Document::load_mem(&bytes).expect("valid PDF");
    let page_id = *document.get_pages().values().next().expect("page");
    let dict = document.get_dictionary(page_id).expect("page dict");
    let media = dict
        .get(b"MediaBox")
        .expect("MediaBox")
        .as_array()
        .expect("array");
    let width = media[2].as_float().expect("width");
    let height = media[3].as_float().expect("height");
    assert!((width - 360.0).abs() < 0.5, "5in width was {width}");
    assert!((height - 504.0).abs() < 0.5, "7in height was {height}");
}

fn base64_decode(input: &str) -> Vec<u8> {
    use base64_simd::STANDARD;
    STANDARD.decode_to_vec(input).expect("valid base64")
}

#[tokio::test]
async fn initial_url_navigates_before_first_command() {
    let server = CdpServer::start_with_options(
        "",
        0,
        false,
        None,
        hpx_browser::protocol::ServerOptions {
            initial_url: Some(
                "data:text/html,<html><head><title>initial</title></head><body></body></html>"
                    .to_string(),
            ),
            ..Default::default()
        },
    )
    .unwrap();
    let mut client = CdpClient::connect(server.port()).await;
    let title = client
        .send(
            "Runtime.evaluate",
            json!({ "expression": "document.title", "returnByValue": true }),
        )
        .await;
    assert_eq!(title["result"]["result"]["value"], "initial");
}

#[tokio::test]
async fn network_cookies_round_trip_through_the_page_session() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                let body = "<html><body>cookies</body></html>";
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nSet-Cookie: sid=abc; Path=/\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    let url = format!("http://{addr}/");

    let cdp = CdpServer::start_with_options(
        "",
        0,
        false,
        None,
        hpx_browser::protocol::ServerOptions {
            allow_private_network: true,
            ..Default::default()
        },
    )
    .unwrap();
    let mut client = CdpClient::connect(cdp.port()).await;
    client.send("Page.enable", json!({})).await;
    client.send("Network.enable", json!({})).await;
    client.send("Page.navigate", json!({ "url": url })).await;

    let cookies = client
        .send("Network.getCookies", json!({ "urls": [url] }))
        .await;
    let list = cookies["result"]["cookies"].as_array().expect("cookies");
    assert!(
        list.iter()
            .any(|cookie| cookie["name"] == "sid" && cookie["value"] == "abc"),
        "Set-Cookie not visible through CDP: {cookies}"
    );

    client
        .send(
            "Network.setCookies",
            json!({ "cookies": [{ "name": "extra", "value": "1", "url": url, "path": "/" }] }),
        )
        .await;
    let cookies = client
        .send("Network.getCookies", json!({ "urls": [url] }))
        .await;
    assert!(
        cookies["result"]["cookies"]
            .as_array()
            .unwrap()
            .iter()
            .any(|cookie| cookie["name"] == "extra"),
        "Network.setCookies did not persist: {cookies}"
    );
    server.abort();
}

#[tokio::test]
async fn emulation_device_metrics_change_screenshot_size() {
    let server = CdpServer::start("<html><body>viewport</body></html>", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;
    client
        .send(
            "Emulation.setDeviceMetricsOverride",
            json!({ "width": 320, "height": 240, "deviceScaleFactor": 1.0, "mobile": false }),
        )
        .await;

    let shot = client
        .send("Page.captureScreenshot", json!({ "format": "png" }))
        .await;
    let bytes = base64_decode(shot["result"]["data"].as_str().expect("png"));
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    assert_eq!((width, height), (320, 240), "screenshot size: {shot}");
}

#[tokio::test]
async fn http_devtools_routes_expose_target_urls() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let port = server.port();

    for (path, expected) in [
        ("/json/version", "webSocketDebuggerUrl"),
        ("/devtools/browser", "webSocketDebuggerUrl"),
        ("/json/list", "target-1"),
        ("/devtools/page/target-1", "target-1"),
    ] {
        let mut stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .expect("connect");
        tokio::io::AsyncWriteExt::write_all(
            &mut stream,
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
        let mut buf = vec![0u8; 8192];
        let n = tokio::io::AsyncReadExt::read(&mut stream, &mut buf)
            .await
            .unwrap();
        let response = String::from_utf8_lossy(&buf[..n]);
        assert!(response.contains("200 OK"), "{path}: {response}");
        assert!(response.contains(expected), "{path}: {response}");
    }
}

#[tokio::test]
async fn page_history_round_trips_data_urls() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;
    client.send("Page.enable", json!({})).await;

    for title in ["first", "second"] {
        let url =
            format!("data:text/html,<html><head><title>{title}</title></head><body></body></html>");
        client.send("Page.navigate", json!({ "url": url })).await;
    }

    let history = client.send("Page.getNavigationHistory", json!({})).await;
    let entries = history["result"]["entries"].as_array().expect("entries");
    assert_eq!(entries.len(), 2, "{history}");
    assert_eq!(history["result"]["currentIndex"], 1);

    client.send("Page.goBack", json!({})).await;
    let title = client
        .send(
            "Runtime.evaluate",
            json!({ "expression": "document.title", "returnByValue": true }),
        )
        .await;
    assert_eq!(title["result"]["result"]["value"], "first");

    client.send("Page.goForward", json!({})).await;
    let title = client
        .send(
            "Runtime.evaluate",
            json!({ "expression": "document.title", "returnByValue": true }),
        )
        .await;
    assert_eq!(title["result"]["result"]["value"], "second");
}

#[tokio::test]
async fn page_frame_tree_lists_iframes() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;
    client.send("Page.enable", json!({})).await;
    client
        .send(
            "Page.navigate",
            json!({ "url": "data:text/html,<html><body><iframe srcdoc='<p>child</p>'></iframe></body></html>" }),
        )
        .await;

    let tree = client.send("Page.getFrameTree", json!({})).await;
    let children = tree["result"]["frameTree"]["childFrames"]
        .as_array()
        .expect("childFrames");
    assert_eq!(children.len(), 1, "{tree}");
    assert_eq!(children[0]["frame"]["url"], "about:srcdoc");
    assert_eq!(children[0]["frame"]["parentId"], "frame-1");
}

#[tokio::test]
async fn input_dispatches_trusted_click_and_insert_text() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;
    client.send("Page.enable", json!({})).await;
    client
        .send(
            "Page.navigate",
            json!({ "url": "data:text/html,<html><body><button id='b' onclick='window.clicked=true'>go</button><input id='i'></body></html>" }),
        )
        .await;

    client
        .send(
            "Input.dispatchMouseEvent",
            json!({ "type": "mousePressed", "x": 20, "y": 20, "button": 0, "clickCount": 1 }),
        )
        .await;
    client
        .send(
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseReleased", "x": 20, "y": 20, "button": 0, "clickCount": 1 }),
        )
        .await;
    let clicked = client
        .send(
            "Runtime.evaluate",
            json!({ "expression": "window.clicked === true", "returnByValue": true }),
        )
        .await;
    assert_eq!(clicked["result"]["result"]["value"], true, "{clicked}");

    client
        .send(
            "Runtime.evaluate",
            json!({ "expression": "document.getElementById('i').focus()" }),
        )
        .await;
    client
        .send("Input.insertText", json!({ "text": "hello" }))
        .await;
    let value = client
        .send(
            "Runtime.evaluate",
            json!({ "expression": "document.getElementById('i').value", "returnByValue": true }),
        )
        .await;
    assert_eq!(value["result"]["result"]["value"], "hello", "{value}");
}

#[tokio::test]
async fn runtime_console_messages_become_cdp_events() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;
    client.send("Runtime.enable", json!({})).await;
    let _ = client.take_events();

    client
        .send(
            "Runtime.evaluate",
            json!({ "expression": "console.log('hello-cdp')" }),
        )
        .await;
    let events = client.take_events();
    assert!(
        events.iter().any(|event| {
            event["method"] == "Runtime.consoleAPICalled"
                && event["params"]["args"][0]["value"] == "hello-cdp"
        }),
        "console event missing: {events:?}"
    );
}

#[tokio::test]
async fn hpx_agent_domain_extracts_article_and_visible_text() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;
    client.send("Page.enable", json!({})).await;
    client
        .send(
            "Page.navigate",
            json!({ "url": "data:text/html,<html><head><title>Agent Article</title></head><body><nav>NAV</nav><article><h1>Agent Article</h1><p>This is the main content with enough words for readability to keep it.</p></article><footer>FOOT</footer></body></html>" }),
        )
        .await;

    let article = client.send("HPX.getArticle", json!({})).await;
    assert_eq!(article["result"]["title"], "Agent Article", "{article}");
    assert!(
        article["result"]["text"]
            .as_str()
            .unwrap()
            .contains("main content"),
        "{article}"
    );

    let visible = client
        .send("HPX.getVisibleText", json!({ "policy": "moderate" }))
        .await;
    let text = visible["result"]["text"].as_str().unwrap();
    assert!(text.contains("main content"), "{text}");
    assert!(!text.contains("NAV"), "{text}");
    assert!(!text.contains("FOOT"), "{text}");

    let markdown = client.send("HPX.getMarkdown", json!({})).await;
    assert!(
        markdown["result"]["markdown"]
            .as_str()
            .unwrap()
            .contains("Agent"),
        "{markdown}"
    );
}

#[tokio::test]
async fn network_extra_headers_reach_the_document_request() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut buf = [0u8; 2048];
        let n = stream.read(&mut buf).await.unwrap();
        let request = String::from_utf8_lossy(&buf[..n]);
        let body = if request.to_ascii_lowercase().contains("x-test: yes") {
            "header-present"
        } else {
            "header-missing"
        };
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
    });
    let url = format!("http://{addr}/");

    let cdp = CdpServer::start_with_options(
        "",
        0,
        false,
        None,
        hpx_browser::protocol::ServerOptions {
            allow_private_network: true,
            ..Default::default()
        },
    )
    .unwrap();
    let mut client = CdpClient::connect(cdp.port()).await;
    client.send("Network.enable", json!({})).await;
    client
        .send(
            "Network.setExtraHTTPHeaders",
            json!({ "headers": { "X-Test": "yes" } }),
        )
        .await;
    client.send("Page.navigate", json!({ "url": url })).await;

    let text = client
        .send(
            "Runtime.evaluate",
            json!({ "expression": "document.body.textContent", "returnByValue": true }),
        )
        .await;
    assert_eq!(
        text["result"]["result"]["value"], "header-present",
        "{text}"
    );
    server.abort();
}

#[tokio::test]
async fn emulation_user_agent_override_reaches_navigator() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;
    client
        .send(
            "Emulation.setUserAgentOverride",
            json!({ "userAgent": "TestUA/1.0" }),
        )
        .await;
    let ua = client
        .send(
            "Runtime.evaluate",
            json!({ "expression": "navigator.userAgent", "returnByValue": true }),
        )
        .await;
    assert_eq!(ua["result"]["result"]["value"], "TestUA/1.0", "{ua}");
}

#[tokio::test]
async fn hpx_accessibility_tree_contains_nodes() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;
    client.send("Page.enable", json!({})).await;
    client
        .send(
            "Page.navigate",
            json!({ "url": "data:text/html,<html><body><button aria-label='Save'>Save</button><a href='/x'>Link</a></body></html>" }),
        )
        .await;
    let tree = client.send("HPX.getAccessibilityTree", json!({})).await;
    let nodes = tree["result"]["nodes"].as_array().expect("nodes");
    assert!(!nodes.is_empty(), "{tree}");
}

#[tokio::test]
async fn fetch_fulfill_intercepts_main_document_navigation() {
    let cdp = CdpServer::start_with_options(
        "",
        0,
        false,
        None,
        hpx_browser::protocol::ServerOptions {
            allow_private_network: true,
            ..Default::default()
        },
    )
    .unwrap();
    let mut client = CdpClient::connect(cdp.port()).await;
    client.send("Page.enable", json!({})).await;
    client
        .send(
            "Fetch.enable",
            json!({ "patterns": [{ "urlPattern": "*" }] }),
        )
        .await;

    client
        .start(
            "Page.navigate",
            json!({ "url": "http://127.0.0.1:9/intercepted" }),
        )
        .await;

    let paused = loop {
        let message = client.next_message().await;
        if message["method"] == "Fetch.requestPaused" {
            break message;
        }
    };
    let request_id = paused["params"]["requestId"]
        .as_str()
        .expect("requestId")
        .to_string();
    client
        .send(
            "Fetch.fulfillRequest",
            json!({
                "requestId": request_id,
                "responseCode": 200,
                "responseHeaders": [{ "name": "content-type", "value": "text/html" }],
                "body": base64_encode("<html><body>INTERCEPTED</body></html>"),
            }),
        )
        .await;

    let text = client
        .send(
            "Runtime.evaluate",
            json!({ "expression": "document.body.textContent", "returnByValue": true }),
        )
        .await;
    assert_eq!(text["result"]["result"]["value"], "INTERCEPTED", "{text}");
}

#[tokio::test]
async fn fetch_fulfill_intercepts_a_subresource() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 2048];
        let _ = stream.read(&mut buf).await;
        let body = "<html><head><link rel=\"stylesheet\" href=\"http://127.0.0.1:9/style.css\"></head><body>x</body></html>";
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
    });

    let cdp = CdpServer::start_with_options(
        "",
        0,
        false,
        None,
        hpx_browser::protocol::ServerOptions {
            allow_private_network: true,
            ..Default::default()
        },
    )
    .unwrap();
    let mut client = CdpClient::connect(cdp.port()).await;
    client.send("Page.enable", json!({})).await;
    client
        .send(
            "Fetch.enable",
            json!({ "patterns": [{ "urlPattern": "*style.css*", "resourceType": "Stylesheet" }] }),
        )
        .await;

    client
        .start("Page.navigate", json!({ "url": format!("http://{addr}/") }))
        .await;

    let paused = loop {
        let message = client.next_message().await;
        if message["method"] == "Fetch.requestPaused" {
            break message;
        }
    };
    assert_eq!(paused["params"]["resourceType"], "Stylesheet", "{paused}");
    let request_id = paused["params"]["requestId"]
        .as_str()
        .expect("requestId")
        .to_string();
    client
        .send(
            "Fetch.fulfillRequest",
            json!({
                "requestId": request_id,
                "responseCode": 200,
                "responseHeaders": [{ "name": "content-type", "value": "text/css" }],
                "body": base64_encode("body { color: rgb(1, 2, 3); }"),
            }),
        )
        .await;

    let style = client
        .send(
            "Runtime.evaluate",
            json!({
                "expression": "document.querySelector('style')?.textContent ?? 'MISSING'",
                "returnByValue": true,
            }),
        )
        .await;
    let text = style["result"]["result"]["value"]
        .as_str()
        .unwrap_or_default();
    assert!(text.contains("rgb(1, 2, 3)"), "{style}");

    server.abort();
}

#[tokio::test]
async fn fetch_fulfill_intercepts_an_iframe_document() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 2048];
        let _ = stream.read(&mut buf).await;
        let body = "<html><body><iframe src=\"/child\"></iframe></body></html>";
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
    });

    let cdp = CdpServer::start_with_options(
        "",
        0,
        false,
        None,
        hpx_browser::protocol::ServerOptions {
            allow_private_network: true,
            ..Default::default()
        },
    )
    .unwrap();
    let mut client = CdpClient::connect(cdp.port()).await;
    client.send("Page.enable", json!({})).await;
    client.send("Network.enable", json!({})).await;
    client.send("Runtime.enable", json!({})).await;
    client
        .send(
            "Fetch.enable",
            json!({ "patterns": [{ "urlPattern": "*child*", "resourceType": "Document" }] }),
        )
        .await;

    client
        .start("Page.navigate", json!({ "url": format!("http://{addr}/") }))
        .await;

    let paused = loop {
        let message = client.next_message().await;
        if message["method"] == "Fetch.requestPaused" {
            break message;
        }
    };
    assert_eq!(paused["params"]["resourceType"], "Document", "{paused}");
    let request_id = paused["params"]["requestId"]
        .as_str()
        .expect("requestId")
        .to_string();
    client
        .send(
            "Fetch.fulfillRequest",
            json!({
                "requestId": request_id,
                "responseCode": 200,
                "responseHeaders": [{ "name": "content-type", "value": "text/html" }],
                "body": base64_encode("<html><body>iframe-body</body></html>"),
            }),
        )
        .await;

    let text = client
        .send(
            "Runtime.evaluate",
            json!({
                "expression": "document.body.textContent",
                "contextId": 2,
                "returnByValue": true,
            }),
        )
        .await;
    assert_eq!(text["result"]["result"]["value"], "iframe-body", "{text}");

    let events = client.take_events();
    assert!(
        events
            .iter()
            .any(|event| event["method"] == "Network.responseReceived"
                && event["params"]["type"] == "Document"
                && event["params"]["response"]["url"]
                    .as_str()
                    .is_some_and(|url| url.ends_with("/child"))),
        "missing iframe network response: {events:?}"
    );

    server.abort();
}

fn base64_encode(input: &str) -> String {
    use base64_simd::STANDARD;
    STANDARD.encode_to_string(input.as_bytes())
}

#[tokio::test]
async fn fetch_fail_request_fails_the_navigation() {
    let cdp = CdpServer::start_with_options(
        "",
        0,
        false,
        None,
        hpx_browser::protocol::ServerOptions {
            allow_private_network: true,
            ..Default::default()
        },
    )
    .unwrap();
    let mut client = CdpClient::connect(cdp.port()).await;
    client.send("Page.enable", json!({})).await;
    client
        .send(
            "Fetch.enable",
            json!({ "patterns": [{ "urlPattern": "*" }] }),
        )
        .await;
    let nav_id = client
        .start("Page.navigate", json!({ "url": "http://127.0.0.1:9/fail" }))
        .await;

    let paused = loop {
        let message = client.next_message().await;
        if message["method"] == "Fetch.requestPaused" {
            break message;
        }
    };
    let request_id = paused["params"]["requestId"].as_str().unwrap();
    client
        .send(
            "Fetch.failRequest",
            json!({ "requestId": request_id, "errorReason": "Aborted" }),
        )
        .await;

    let response = loop {
        let message = client.next_message().await;
        if message["id"].as_u64() == Some(nav_id) {
            break message;
        }
    };
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("Fetch.failRequest"),
        "{response}"
    );
}

#[tokio::test]
async fn accessibility_full_tree_exposes_roles_and_names() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;
    client.send("Page.enable", json!({})).await;
    client
        .send(
            "Page.navigate",
            json!({ "url": "data:text/html,<html><body><button aria-label='Save'>Save</button></body></html>" }),
        )
        .await;
    let tree = client.send("Accessibility.getFullAXTree", json!({})).await;
    let nodes = tree["result"]["nodes"].as_array().expect("nodes");
    assert!(!nodes.is_empty(), "{tree}");
    assert!(
        nodes.iter().any(|node| {
            node["role"]["value"]
                .as_str()
                .is_some_and(|role| role.contains("button"))
        }),
        "{tree}"
    );
}

#[tokio::test]
async fn network_get_response_body_returns_the_document() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut buf = [0u8; 1024];
        let _ = stream.read(&mut buf).await;
        let body = "<html><body>RESPONSE-BODY</body></html>";
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
    });
    let url = format!("http://{addr}/");

    let cdp = CdpServer::start_with_options(
        "",
        0,
        false,
        None,
        hpx_browser::protocol::ServerOptions {
            allow_private_network: true,
            ..Default::default()
        },
    )
    .unwrap();
    let mut client = CdpClient::connect(cdp.port()).await;
    client.send("Network.enable", json!({})).await;
    let nav = client.send("Page.navigate", json!({ "url": url })).await;
    let loader_id = nav["result"]["loaderId"]
        .as_str()
        .expect("navigation loaderId")
        .to_string();

    let body = client
        .send("Network.getResponseBody", json!({ "requestId": loader_id }))
        .await;
    let encoded = body["result"]["body"].as_str().expect("body");
    let decoded = base64_decode(encoded);
    assert!(
        String::from_utf8_lossy(&decoded).contains("RESPONSE-BODY"),
        "{body}"
    );

    // An id that was never emitted must fail instead of returning the last
    // document body.
    let missing = client
        .send(
            "Network.getResponseBody",
            json!({ "requestId": "loader-404" }),
        )
        .await;
    assert!(missing.get("error").is_some(), "{missing}");
    server.abort();
}

#[tokio::test]
async fn iframe_srcdoc_gets_an_independent_js_realm() {
    let server = CdpServer::start("", 0, false, None).unwrap();
    let mut client = CdpClient::connect(server.port()).await;
    client.send("Page.enable", json!({})).await;
    client
        .send(
            "Page.navigate",
            json!({ "url": "data:text/html,<html><body><iframe srcdoc=\"<html><body><script>window.child='yes'</script></body></html>\"></iframe></body></html>" }),
        )
        .await;

    client.send("Runtime.enable", json!({})).await;
    let events = client.take_events();
    assert!(
        events.iter().any(|event| {
            event["method"] == "Runtime.executionContextCreated"
                && event["params"]["context"]["id"] == 2
                && event["params"]["context"]["auxData"]["frameId"] == "frame-1-frame-1"
        }),
        "missing child execution context: {events:?}"
    );

    let child = client
        .send(
            "Runtime.evaluate",
            json!({ "contextId": 2, "expression": "window.child", "returnByValue": true }),
        )
        .await;
    assert_eq!(child["result"]["result"]["value"], "yes", "{child}");

    let parent = client
        .send(
            "Runtime.evaluate",
            json!({ "expression": "typeof window.child", "returnByValue": true }),
        )
        .await;
    assert_eq!(parent["result"]["result"]["value"], "undefined", "{parent}");
}
