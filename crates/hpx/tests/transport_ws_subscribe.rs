//! Transport integration tests.
#![cfg(feature = "transport-ws")]
//! Integration test: connect to a local WS echo server, subscribe, receive data.
#![expect(
    clippy::expect_used,
    reason = "integration harness asserts setup success"
)]
#![expect(clippy::print_stderr)]

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use hpx::transport::ws::{
    MessageKind, ProtocolHandler, RequestId, Topic, WsClient, WsConfig, WsMessage,
};
use hpx_yawc::{
    Options, WebSocket,
    frame::{Frame, OpCode},
};
use http_body_util::Empty;
use hyper::{
    Request, Response,
    body::{Bytes, Incoming},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use tokio::{net::TcpListener, time::sleep};

#[derive(Debug, Clone)]
struct EchoHandler;

impl ProtocolHandler for EchoHandler {
    fn classify_message(&self, msg: &str) -> MessageKind {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(msg) else {
            return MessageKind::Unknown;
        };
        if v.get("ping").is_some() {
            return MessageKind::Control;
        }
        if v.get("status").is_some() && v.get("subbed").is_some() {
            return MessageKind::Response;
        }
        if v.get("ch").is_some() {
            return MessageKind::Update;
        }
        MessageKind::Unknown
    }

    fn extract_request_id(&self, msg: &str) -> Option<RequestId> {
        serde_json::from_str::<serde_json::Value>(msg)
            .ok()
            .and_then(|v| {
                v.get("id")?
                    .as_str()
                    .map(|s| RequestId::from_string(s.to_string()))
            })
    }

    fn extract_topic(&self, msg: &str) -> Option<Topic> {
        serde_json::from_str::<serde_json::Value>(msg)
            .ok()
            .and_then(|v| v.get("ch")?.as_str().map(Topic::new))
    }

    fn build_subscribe(&self, topics: &[Topic], request_id: RequestId) -> WsMessage {
        let sub: Vec<&str> = topics.iter().map(|t| t.as_str()).collect();
        WsMessage::text(serde_json::json!({"sub": sub, "id": request_id.as_str()}).to_string())
    }

    fn build_unsubscribe(&self, topics: &[Topic], request_id: RequestId) -> WsMessage {
        let unsub: Vec<&str> = topics.iter().map(|t| t.as_str()).collect();
        WsMessage::text(serde_json::json!({"unsub": unsub, "id": request_id.as_str()}).to_string())
    }

    fn is_server_ping(&self, msg: &str) -> bool {
        serde_json::from_str::<serde_json::Value>(msg)
            .ok()
            .and_then(|v| v.get("ping").cloned())
            .is_some()
    }

    fn build_pong(&self, ping_data: &[u8]) -> Option<WsMessage> {
        let parsed: serde_json::Value = serde_json::from_slice(ping_data).ok()?;
        let ts = parsed.get("ping")?;
        Some(WsMessage::text(serde_json::json!({"pong": ts}).to_string()))
    }
}

/// Bind an ephemeral port and return the real bound address.
///
/// The previous version hard-coded port 19876 and then slept 500 ms hoping the
/// listener had come up. Both are avoidable: binding inside the spawned task
/// still leaves a race, so the listener is bound *here* and only the accept
/// loop moves into the background. The caller gets the address the OS chose,
/// which cannot collide with a parallel test run or a local process.
async fn start_echo_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("failed to bind echo server");
    let addr = listener
        .local_addr()
        .expect("failed to read echo server address");

    tokio::spawn(async move {
        loop {
            let (stream, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => return,
            };

            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let conn_fut = http1::Builder::new()
                    .serve_connection(io, service_fn(server_handler))
                    .with_upgrades();
                let _ = conn_fut.await;
            });
        }
    });

    format!("ws://{addr}")
}

async fn server_handler(mut req: Request<Incoming>) -> hpx_yawc::Result<Response<Empty<Bytes>>> {
    let (response, fut) = WebSocket::upgrade_with_options(&mut req, Options::default())?;

    tokio::spawn(async move {
        let mut ws = match fut.await {
            Ok(ws) => ws,
            Err(_) => return,
        };

        while let Some(frame) = ws.next().await {
            match frame.opcode() {
                OpCode::Text => {
                    let Ok(text) = std::str::from_utf8(frame.payload()) else {
                        continue;
                    };
                    let text = text.to_string();
                    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text) else {
                        let _ = ws.send(Frame::text(text)).await;
                        continue;
                    };

                    // Handle ping — echo back
                    if let Some(ts) = parsed.get("ping") {
                        let pong = serde_json::json!({"ping": ts}).to_string();
                        let _ = ws.send(Frame::text(pong)).await;
                        continue;
                    }

                    // Handle subscription
                    if let Some(sub_val) = parsed.get("sub") {
                        let id = parsed.get("id").and_then(|i| i.as_str()).unwrap_or("");

                        let topics: Vec<&str> = if let Some(arr) = sub_val.as_array() {
                            arr.iter().filter_map(|v| v.as_str()).collect()
                        } else if let Some(s) = sub_val.as_str() {
                            vec![s]
                        } else {
                            continue;
                        };

                        for t in &topics {
                            let resp = serde_json::json!({
                                "id": id,
                                "status": "ok",
                                "subbed": t,
                                "ts": 1_700_000_000_000i64
                            })
                            .to_string();
                            let _ = ws.send(Frame::text(resp)).await;
                        }

                        for t in &topics {
                            let tick = serde_json::json!({
                                "ch": t,
                                "ts": 1_700_000_001_000i64,
                                "tick": {
                                    "bids": [[100_000.0, 0.5]],
                                    "asks": [[100_001.0, 0.3]]
                                }
                            })
                            .to_string();
                            let _ = ws.send(Frame::text(tick)).await;
                        }

                        continue;
                    }

                    // Echo unknown messages
                    let _ = ws.send(Frame::text(text)).await;
                }
                OpCode::Ping => {
                    let _ = ws.send(Frame::pong(frame.payload().clone())).await;
                }
                OpCode::Close => {
                    break;
                }
                _ => {}
            }
        }
    });

    Ok(response)
}

#[tokio::test]
async fn subscribe_and_receive_data() {
    let url = start_echo_server().await;

    let config = WsConfig::new(&url)
        .connect_timeout(Duration::from_secs(5))
        .ping_interval(Duration::from_secs(60))
        .pong_timeout(Duration::from_secs(10));

    let client = WsClient::connect(config, EchoHandler)
        .await
        .expect("test echo server connect must succeed");

    let mut guard = client
        .subscribe(Topic::new("market.btcusdt.depth.step0"))
        .await
        .expect("test echo server subscribe must succeed");

    let mut _got_sub_ok = false;
    let mut got_data = false;

    for _ in 0..5 {
        tokio::select! {
            msg = guard.recv() => {
                let Some(msg) = msg else {
                    break;
                };
                let Some(text) = msg.as_text() else {
                    continue;
                };
                if text.contains("\"status\":\"ok\"") {
                    _got_sub_ok = true;
                }
                if text.contains("\"ch\":") {
                    got_data = true;
                }
            }
            () = sleep(Duration::from_secs(3)) => break,
        }
    }

    assert!(got_data, "did not receive data push");
}

#[derive(Debug, Clone)]
struct HtxHandler;

impl ProtocolHandler for HtxHandler {
    fn classify_message(&self, msg: &str) -> MessageKind {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(msg) else {
            return MessageKind::Unknown;
        };
        if v.get("ping").is_some() {
            return MessageKind::Control;
        }
        if v.get("subbed").is_some() {
            return MessageKind::Response;
        }
        if v.get("ch").is_some() {
            return MessageKind::Update;
        }
        MessageKind::Unknown
    }

    fn extract_request_id(&self, _msg: &str) -> Option<RequestId> {
        None
    }

    fn extract_topic(&self, msg: &str) -> Option<Topic> {
        serde_json::from_str::<serde_json::Value>(msg)
            .ok()
            .and_then(|v| v.get("ch")?.as_str().map(Topic::new))
    }

    fn build_subscribe(&self, topics: &[Topic], request_id: RequestId) -> WsMessage {
        let sub: Vec<&str> = topics.iter().map(|t| t.as_str()).collect();
        WsMessage::text(serde_json::json!({"sub": sub, "id": request_id.as_str()}).to_string())
    }

    fn build_unsubscribe(&self, topics: &[Topic], request_id: RequestId) -> WsMessage {
        let unsub: Vec<&str> = topics.iter().map(|t| t.as_str()).collect();
        WsMessage::text(serde_json::json!({"unsub": unsub, "id": request_id.as_str()}).to_string())
    }

    fn is_server_ping(&self, msg: &str) -> bool {
        serde_json::from_str::<serde_json::Value>(msg)
            .ok()
            .and_then(|v| v.get("ping").cloned())
            .is_some()
    }

    fn build_pong(&self, ping_data: &[u8]) -> Option<WsMessage> {
        let parsed: serde_json::Value = serde_json::from_slice(ping_data).ok()?;
        let ts = parsed.get("ping")?;
        Some(WsMessage::text(serde_json::json!({"pong": ts}).to_string()))
    }

    fn decode_binary(&self, data: &[u8]) -> hpx::transport::error::TransportResult<String> {
        use std::io::Read;

        use flate2::read::GzDecoder;
        let mut decoder = GzDecoder::new(data);
        let mut decoded = String::new();
        decoder.read_to_string(&mut decoded).map_err(|e| {
            hpx::transport::error::TransportError::protocol_error(format!(
                "gzip decode failed: {e}"
            ))
        })?;
        Ok(decoded)
    }
}

#[tokio::test]
async fn htx_live_subscribe_and_receive_data() {
    if std::env::var("HTX_LIVE_TEST").is_err() {
        eprintln!("[HTX] Skipping live test (set HTX_LIVE_TEST=1 to enable)");
        return;
    }
    let config = WsConfig::new("wss://api.huobi.pro/ws")
        .connect_timeout(Duration::from_secs(3))
        .ping_interval(Duration::from_secs(60))
        .pong_timeout(Duration::from_secs(10));

    eprintln!("[HTX] Connecting...");
    let client = match WsClient::connect(config, HtxHandler).await {
        Ok(c) => {
            eprintln!("[HTX] Connected!");
            c
        }
        Err(e) => {
            unreachable!("live endpoint connect must succeed: {e}");
        }
    };

    tokio::time::sleep(Duration::from_secs(5)).await;

    eprintln!("[HTX] Subscribing to market.btcusdt.depth.step0...");
    let mut guard = match client
        .subscribe(Topic::new("market.btcusdt.depth.step0"))
        .await
    {
        Ok(g) => {
            eprintln!("[HTX] Subscribe returned OK");
            g
        }
        Err(e) => {
            unreachable!("live endpoint subscribe must succeed: {e}");
        }
    };

    let mut got_data = false;

    for i in 0..10 {
        tokio::select! {
            msg = guard.recv() => {
                if let Some(msg) = msg {
                    if let Some(text) = msg.as_text() {
                        eprintln!("[HTX] Got text ({i}): {} bytes: {}", text.len(), &text[..text.len().min(100)]);
                        if text.contains("\"ch\":") {
                            got_data = true;
                        }
                    } else {
                        eprintln!("[HTX] Got non-text ({i})");
                    }
                } else {
                    eprintln!("[HTX] Channel closed ({i})");
                    break;
                }
            }
            () = tokio::time::sleep(Duration::from_secs(3)) => {
                eprintln!("[HTX] TIMEOUT ({i})");
                break;
            }
        }
    }

    assert!(got_data, "did not receive data from HTX");
}
