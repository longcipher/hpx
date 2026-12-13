//! Transport integration tests.
#![cfg(feature = "transport-ws")]
#![expect(
    clippy::expect_used,
    reason = "integration harness asserts setup success"
)]
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use hpx::transport::ws::{
    KeyedTypedWebSocketSupervisor, MessageKind, ProtocolHandler, RequestId, Topic,
    TypedSubscriptionGuard, TypedSubscriptionSpec, WsClient, WsConfig, WsMessage,
};
use hpx_yawc::{
    Options, WebSocket,
    frame::{Frame, OpCode},
};
use http_body_util::Empty;
use hyper::{Request, Response, body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use tokio::{net::TcpListener, sync::Mutex};

#[derive(Clone)]
struct TestHandler;

impl ProtocolHandler for TestHandler {
    fn classify_message(&self, message: &str) -> MessageKind {
        if message.contains("\"topic\"") {
            MessageKind::Update
        } else {
            MessageKind::Control
        }
    }

    fn extract_request_id(&self, _message: &str) -> Option<RequestId> {
        None
    }

    fn extract_topic(&self, message: &str) -> Option<Topic> {
        let value: serde_json::Value = serde_json::from_str(message).ok()?;
        let topic = value.get("topic")?.as_str()?;
        Some(Topic::new(topic))
    }

    fn build_subscribe(&self, topics: &[Topic], request_id: RequestId) -> WsMessage {
        let topic = topics.first().expect("expected at least one topic");
        WsMessage::text(
            serde_json::json!({
                "op": "subscribe",
                "topic": topic.as_str(),
                "request_id": request_id.as_str(),
            })
            .to_string(),
        )
    }

    fn build_unsubscribe(&self, topics: &[Topic], request_id: RequestId) -> WsMessage {
        let topic = topics.first().expect("expected at least one topic");
        WsMessage::text(
            serde_json::json!({
                "op": "unsubscribe",
                "topic": topic.as_str(),
                "request_id": request_id.as_str(),
            })
            .to_string(),
        )
    }
}

#[derive(Default)]
struct TestServerState {
    subscribe_messages: AtomicUsize,
    unsubscribe_messages: AtomicUsize,
    connections_by_path: Mutex<BTreeMap<String, usize>>,
}

async fn start_test_server(state: Arc<TestServerState>) -> hpx::transport::TransportResult<String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| hpx::transport::TransportError::internal(e.to_string()))?;
    let addr = listener
        .local_addr()
        .map_err(|e| hpx::transport::TransportError::internal(e.to_string()))?;

    tokio::spawn(async move {
        loop {
            let (stream, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => return,
            };

            let state = Arc::clone(&state);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let connection = http1::Builder::new()
                    .serve_connection(
                        io,
                        service_fn(move |req| test_server_upgrade(req, Arc::clone(&state))),
                    )
                    .with_upgrades();

                let _ = connection.await;
            });
        }
    });

    Ok(format!("ws://{addr}"))
}

async fn test_server_upgrade(
    mut req: Request<Incoming>,
    state: Arc<TestServerState>,
) -> hpx_yawc::Result<Response<Empty<Bytes>>> {
    let path = req.uri().path().to_string();
    let (response, fut) = WebSocket::upgrade_with_options(&mut req, Options::default())?;

    tokio::spawn(async move {
        if let Ok(mut ws) = fut.await {
            {
                let mut connections = state.connections_by_path.lock().await;
                *connections.entry(path.clone()).or_default() += 1;
            }

            while let Some(frame) = ws.next().await {
                if frame.opcode() == OpCode::Close {
                    break;
                }

                if frame.opcode() == OpCode::Ping {
                    let _ = ws.send(Frame::pong(frame.payload().clone())).await;
                    continue;
                }

                if let Ok(text) = std::str::from_utf8(frame.payload())
                    && let Ok(value) = serde_json::from_str::<serde_json::Value>(text)
                {
                    match value.get("op").and_then(|op| op.as_str()) {
                        Some("subscribe") => {
                            state.subscribe_messages.fetch_add(1, Ordering::Relaxed);

                            let update = Frame::text(Bytes::from_static(
                                br#"{"topic":"book.BTC","value":7}"#,
                            ));
                            let _ = ws.send(update).await;
                        }
                        Some("unsubscribe") => {
                            state.unsubscribe_messages.fetch_add(1, Ordering::Relaxed);
                        }
                        _ => {}
                    }
                }
            }
        }
    });

    Ok(response)
}

async fn connect_test_client(
    base_url: &str,
    path: String,
) -> hpx::transport::TransportResult<WsClient<TestHandler>> {
    let mut config = WsConfig::new(format!("{base_url}{path}"));
    config.ping_interval = Duration::from_secs(60);
    config.request_timeout = Duration::from_secs(1);

    let client = WsClient::connect(config, TestHandler).await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    Ok(client)
}

#[tokio::test]
async fn typed_subscription_guard_forwards_messages() {
    let (tx, rx) = tokio::sync::broadcast::channel(8);
    let mut guard = TypedSubscriptionGuard::from_receiver(rx);

    tx.send(42_u32).expect("send should succeed");

    assert_eq!(guard.try_recv(), Some(42));
}

#[tokio::test]
async fn typed_keyed_supervisor_deduplicates_raw_subscriptions()
-> hpx::transport::TransportResult<()> {
    let state = Arc::new(TestServerState::default());
    let base_url = start_test_server(Arc::clone(&state)).await?;
    let supervisor = Arc::new(KeyedTypedWebSocketSupervisor::<
        String,
        TestHandler,
        String,
        u64,
    >::new());

    let spec =
        TypedSubscriptionSpec::new("book-btc".to_string(), "book.BTC", |message: &WsMessage| {
            let text = message.as_text()?;
            let value: serde_json::Value = serde_json::from_str(text).ok()?;
            value.get("value")?.as_u64()
        });

    let mut first = supervisor
        .subscribe("spot".to_string(), spec.clone(), |key| {
            let base_url = base_url.clone();
            async move { connect_test_client(&base_url, format!("/{key}")).await }
        })
        .await?;

    let mut second = supervisor
        .subscribe("spot".to_string(), spec, |key| {
            let base_url = base_url.clone();
            async move { connect_test_client(&base_url, format!("/{key}")).await }
        })
        .await?;

    let first_value = first.recv().await;
    let second_value = second.recv().await;

    assert_eq!(first_value, Some(7));
    assert_eq!(second_value, Some(7));
    assert_eq!(state.subscribe_messages.load(Ordering::Relaxed), 1);
    assert_eq!(supervisor.len(), 1);

    drop(first);
    drop(second);

    tokio::time::sleep(Duration::from_millis(100)).await;

    assert_eq!(state.unsubscribe_messages.load(Ordering::Relaxed), 1);
    assert!(supervisor.is_empty());

    Ok(())
}
