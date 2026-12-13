use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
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
use serde_json::json;
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
    time::timeout,
};

use super::super::protocol::ProtocolHandler;
use super::*;
use crate::transport::error::TransportError;

fn test_config() -> Arc<WsConfig> {
    Arc::new(
        WsConfig::new("wss://test.com")
            .request_timeout(Duration::from_millis(50))
            .max_pending_requests(4),
    )
}

#[tokio::test]
async fn backoff_wait_retries_immediately_on_reconnect_command() {
    let (tx, mut rx) = mpsc::channel(4);
    tx.send(ControlCommand::Reconnect {
        reason: "stream desync".to_string(),
    })
    .await
    .expect("send reconnect");

    // A long delay would hang if the command were ignored; the Reconnect
    // must skip the remaining backoff and report "retry".
    assert!(wait_reconnect_backoff(&mut rx, Duration::from_secs(3600)).await);
}

#[tokio::test]
async fn backoff_wait_stops_on_close_command() {
    let (tx, mut rx) = mpsc::channel(4);
    tx.send(ControlCommand::Close).await.expect("send close");

    assert!(!wait_reconnect_backoff(&mut rx, Duration::from_secs(3600)).await);
}

#[tokio::test]
async fn backoff_wait_stops_when_control_handle_dropped() {
    let (tx, mut rx) = mpsc::channel::<ControlCommand>(4);
    drop(tx);

    assert!(!wait_reconnect_backoff(&mut rx, Duration::from_secs(3600)).await);
}

#[tokio::test]
async fn backoff_wait_retries_after_delay_when_no_command() {
    let (_tx, mut rx) = mpsc::channel::<ControlCommand>(4);

    assert!(wait_reconnect_backoff(&mut rx, Duration::from_millis(1)).await);
}

fn build_handle_with_ready(
    ready_state: bool,
) -> (
    ConnectionHandle,
    mpsc::Receiver<DataCommand>,
    Arc<PendingRequestStore>,
) {
    let config = test_config();
    let (ctrl_tx, _ctrl_rx) = mpsc::channel(1);
    let (cmd_tx, cmd_rx) = mpsc::channel(4);
    let pending = Arc::new(PendingRequestStore::new(Arc::clone(&config)));
    let subs = Arc::new(SubscriptionStore::new(Arc::clone(&config)));
    let ready = Arc::new(AtomicBool::new(ready_state));
    let handle = ConnectionHandle {
        ctrl_tx,
        cmd_tx,
        pending: Arc::clone(&pending),
        subs,
        ready,
        config,
        lagged_frames: Arc::new(AtomicU64::new(0)),
    };
    (handle, cmd_rx, pending)
}

fn build_handle() -> (
    ConnectionHandle,
    mpsc::Receiver<DataCommand>,
    Arc<PendingRequestStore>,
) {
    build_handle_with_ready(true)
}

struct SinkWriter<W> {
    inner: W,
}

impl<W> SinkWriter<W> {
    fn new(inner: W) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl<W> WsWriter for SinkWriter<W>
where
    W: futures_util::Sink<Message, Error = TransportError> + Unpin + Send,
{
    async fn send_ws(&mut self, message: Message) -> TransportResult<()> {
        self.inner.send(message).await
    }
}

#[test]
fn connection_types_compile() {
    let _epoch = ConnectionEpoch(1);

    let _control = ControlCommand::Close;
    let _data = DataCommand::Subscribe {
        topics: vec![Topic::from("trades.BTC")],
    };

    let message = IncomingMessage {
        raw: WsMessage::text("update"),
        text: Some("update".to_string()),
        kind: MessageKind::Unknown,
        topic: None,
    };

    let _event = Event::Message(message);
}

#[tokio::test]
async fn connection_handle_request_times_out_and_cleans_pending() {
    let (handle, mut cmd_rx, pending) = build_handle();
    let result: TransportResult<serde_json::Value> = handle.request(&json!({"op": "ping"})).await;

    assert!(matches!(result, Err(TransportError::RequestTimeout { .. })));
    assert_eq!(pending.len(), 0);

    let cmd = cmd_rx.recv().await.expect("expected request command");
    assert!(matches!(cmd, DataCommand::Request { .. }));
}

#[tokio::test]
async fn connection_handle_subscribe_sends_command() {
    let (handle, mut cmd_rx, _pending) = build_handle();
    let _guard = handle.subscribe("trades.BTC").await.expect("subscribe");

    let cmd = cmd_rx.recv().await.expect("expected subscribe command");
    assert!(matches!(
        cmd,
        DataCommand::Subscribe { topics } if topics == vec![Topic::from("trades.BTC")]
    ));
}

#[tokio::test]
async fn connection_handle_unsubscribe_sends_command_when_last() {
    let (handle, mut cmd_rx, _pending) = build_handle();
    let _guard = handle.subscribe("trades.BTC").await.expect("subscribe");
    let _ = cmd_rx.recv().await.expect("subscribe command");

    handle.unsubscribe("trades.BTC").await.expect("unsubscribe");

    let cmd = cmd_rx.recv().await.expect("expected unsubscribe command");
    assert!(matches!(
        cmd,
        DataCommand::Unsubscribe { topics } if topics == vec![Topic::from("trades.BTC")]
    ));
}

#[test]
fn subscription_guard_drop_without_runtime_still_unsubscribes() {
    let config = test_config();
    let subs = Arc::new(SubscriptionStore::new(config));
    let ready = Arc::new(AtomicBool::new(true));
    let topic = Topic::from("trades.BTC");
    let (rx, is_new) = subs.subscribe(topic.clone());
    assert!(is_new);

    let (cmd_tx, mut cmd_rx) = mpsc::channel(1);
    {
        let _guard = SubscriptionGuard::new(
            topic.clone(),
            subs,
            cmd_tx,
            ready,
            rx,
            Arc::new(AtomicU64::new(0)),
            false,
            mpsc::channel(1).0,
        );
    }

    let cmd = cmd_rx.try_recv().expect("expected unsubscribe command");
    assert!(matches!(
        cmd,
        DataCommand::Unsubscribe { topics } if topics == vec![topic]
    ));
}

#[tokio::test]
async fn connection_stream_yields_events() {
    let (tx, rx) = mpsc::channel(2);
    let mut stream = ConnectionStream::new(rx);

    tx.send(Event::Connected {
        epoch: ConnectionEpoch(1),
    })
    .await
    .expect("send");

    match stream.next().await {
        Some(Event::Connected { epoch }) => assert_eq!(epoch.0, 1),
        other => unreachable!("unexpected event: {other:?}"),
    }
}

#[tokio::test]
async fn connection_task_emits_control_events() {
    struct TestHandler;

    impl ProtocolHandler for TestHandler {
        fn classify_message(&self, message: &str) -> MessageKind {
            if message == "control" {
                MessageKind::Control
            } else {
                MessageKind::Unknown
            }
        }

        fn extract_request_id(&self, _message: &str) -> Option<RequestId> {
            None
        }

        fn extract_topic(&self, _message: &str) -> Option<Topic> {
            None
        }

        fn build_subscribe(&self, _topics: &[Topic], _request_id: RequestId) -> WsMessage {
            WsMessage::text("sub")
        }

        fn build_unsubscribe(&self, _topics: &[Topic], _request_id: RequestId) -> WsMessage {
            WsMessage::text("unsub")
        }
    }

    let mut config = WsConfig::new("wss://test");
    config.ping_interval = Duration::from_secs(60);
    config.pending_cleanup_interval = Duration::from_secs(60);
    let config = Arc::new(config);

    let (ctrl_tx, mut ctrl_rx) = mpsc::channel(1);
    let (cmd_tx, mut cmd_rx) = mpsc::channel(1);
    let (event_tx, mut event_rx) = mpsc::channel(2);
    let pending = Arc::new(PendingRequestStore::new(Arc::clone(&config)));
    let subs = Arc::new(SubscriptionStore::new(Arc::clone(&config)));
    let ready = Arc::new(AtomicBool::new(true));

    let ws_read = futures_util::stream::iter(vec![Ok(Message::text("control"))]);
    let ws_write = SinkWriter::new(
        futures_util::sink::drain()
            .sink_map_err(|_| TransportError::internal("drain sink should not error")),
    );

    let handler = TestHandler;
    let task = tokio::spawn(async move {
        connection_task(
            &config,
            &handler,
            &mut ctrl_rx,
            &mut cmd_rx,
            &event_tx,
            &pending,
            &subs,
            &ready,
            &Arc::new(AtomicU64::new(0)),
            ws_read,
            ws_write,
        )
        .await
    });

    let event = event_rx.recv().await.expect("event");
    match event {
        Event::Message(msg) => assert_eq!(msg.kind, MessageKind::Control),
        other => unreachable!("unexpected event: {other:?}"),
    }

    drop(ctrl_tx);
    drop(cmd_tx);
    let _ = task.await;
}

#[tokio::test]
async fn connection_task_event_backpressure_does_not_block() {
    struct TestHandler;

    impl ProtocolHandler for TestHandler {
        fn classify_message(&self, message: &str) -> MessageKind {
            if message == "control" {
                MessageKind::Control
            } else {
                MessageKind::Unknown
            }
        }

        fn extract_request_id(&self, _message: &str) -> Option<RequestId> {
            None
        }

        fn extract_topic(&self, _message: &str) -> Option<Topic> {
            None
        }

        fn build_subscribe(&self, _topics: &[Topic], _request_id: RequestId) -> WsMessage {
            WsMessage::text("sub")
        }

        fn build_unsubscribe(&self, _topics: &[Topic], _request_id: RequestId) -> WsMessage {
            WsMessage::text("unsub")
        }
    }

    let mut config = WsConfig::new("wss://test");
    config.ping_interval = Duration::from_secs(60);
    config.pending_cleanup_interval = Duration::from_secs(60);
    let config = Arc::new(config);

    let (ctrl_tx, mut ctrl_rx) = mpsc::channel(1);
    let (cmd_tx, mut cmd_rx) = mpsc::channel(1);
    let (event_tx, _event_rx) = mpsc::channel(1);
    let pending = Arc::new(PendingRequestStore::new(Arc::clone(&config)));
    let subs = Arc::new(SubscriptionStore::new(Arc::clone(&config)));
    let ready = Arc::new(AtomicBool::new(true));

    event_tx
        .send(Event::Connected {
            epoch: ConnectionEpoch(1),
        })
        .await
        .expect("seed event");

    let ws_read = futures_util::stream::iter(vec![Ok(Message::text("control"))]);
    let ws_write = SinkWriter::new(
        futures_util::sink::drain()
            .sink_map_err(|_| TransportError::internal("drain sink should not error")),
    );

    let handler = TestHandler;
    let task = tokio::spawn(async move {
        connection_task(
            &config,
            &handler,
            &mut ctrl_rx,
            &mut cmd_rx,
            &event_tx,
            &pending,
            &subs,
            &ready,
            &Arc::new(AtomicU64::new(0)),
            ws_read,
            ws_write,
        )
        .await
    });

    tokio::time::sleep(Duration::from_millis(10)).await;
    let _ = ctrl_tx.send(ControlCommand::Close).await;

    let task_result = timeout(Duration::from_secs(1), task)
        .await
        .expect("task should not block on full event channel");
    let _ = task_result.expect("task join failed");

    drop(cmd_tx);
}

struct AuthServerState {
    conn_count: AtomicU64,
    auth_tx: Mutex<Option<oneshot::Sender<()>>>,
    sub_tx: Mutex<Option<oneshot::Sender<()>>>,
}

async fn start_auth_server(state: Arc<AuthServerState>) -> std::io::Result<String> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;

    tokio::spawn(async move {
        loop {
            let (stream, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => return,
            };

            let state = Arc::clone(&state);
            tokio::spawn(async move {
                state.conn_count.fetch_add(1, Ordering::Relaxed);
                let io = TokioIo::new(stream);
                let conn_fut = http1::Builder::new()
                    .serve_connection(
                        io,
                        service_fn(move |req| auth_server_upgrade(req, Arc::clone(&state))),
                    )
                    .with_upgrades();
                let _ = conn_fut.await;
            });
        }
    });

    Ok(format!("ws://{}", addr))
}

async fn auth_server_upgrade(
    mut req: Request<Incoming>,
    state: Arc<AuthServerState>,
) -> hpx_yawc::Result<Response<Empty<Bytes>>> {
    let (response, fut) = WebSocket::upgrade_with_options(&mut req, Options::default())?;

    tokio::spawn(async move {
        let mut ws = match fut.await {
            Ok(ws) => ws,
            Err(_) => return,
        };

        while let Some(frame) = ws.next().await {
            if frame.opcode() != OpCode::Text {
                continue;
            }

            let text = match std::str::from_utf8(frame.payload()) {
                Ok(text) => text,
                Err(_) => continue,
            };

            if text == "AUTH" {
                let _ = ws.send(Frame::text("AUTH_OK")).await;
                if let Some(tx) = state
                    .auth_tx
                    .lock()
                    .expect("test lock must not be poisoned")
                    .take()
                {
                    let _ = tx.send(());
                }
                continue;
            }

            if text.starts_with("SUB:")
                && let Some(tx) = state
                    .sub_tx
                    .lock()
                    .expect("test lock must not be poisoned")
                    .take()
            {
                let _ = tx.send(());
            }
        }
    });

    Ok(response)
}

struct ReconnectServerState {
    conn_count: AtomicU64,
    sub_txs: Mutex<VecDeque<oneshot::Sender<()>>>,
}

struct SubscriptionProbeServerState {
    sub_tx: mpsc::Sender<String>,
}

async fn start_reconnect_server(state: Arc<ReconnectServerState>) -> std::io::Result<String> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;

    tokio::spawn(async move {
        loop {
            let (stream, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => return,
            };

            let state = Arc::clone(&state);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let conn_fut = http1::Builder::new()
                    .serve_connection(
                        io,
                        service_fn(move |req| reconnect_server_upgrade(req, Arc::clone(&state))),
                    )
                    .with_upgrades();
                let _ = conn_fut.await;
            });
        }
    });

    Ok(format!("ws://{}", addr))
}

async fn reconnect_server_upgrade(
    mut req: Request<Incoming>,
    state: Arc<ReconnectServerState>,
) -> hpx_yawc::Result<Response<Empty<Bytes>>> {
    let (response, fut) = WebSocket::upgrade_with_options(&mut req, Options::default())?;

    tokio::spawn(async move {
        let mut ws = match fut.await {
            Ok(ws) => ws,
            Err(_) => return,
        };

        let conn_index = state.conn_count.fetch_add(1, Ordering::Relaxed);
        let should_close_after_sub = conn_index == 0;

        while let Some(frame) = ws.next().await {
            if frame.opcode() != OpCode::Text {
                continue;
            }

            let text = match std::str::from_utf8(frame.payload()) {
                Ok(text) => text,
                Err(_) => continue,
            };

            if text.starts_with("SUB:") {
                if let Some(tx) = state
                    .sub_txs
                    .lock()
                    .expect("test lock must not be poisoned")
                    .pop_front()
                {
                    let _ = tx.send(());
                }

                if should_close_after_sub {
                    return;
                }
            }
        }
    });

    Ok(response)
}

async fn start_subscription_probe_server(
    state: Arc<SubscriptionProbeServerState>,
) -> TransportResult<String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| TransportError::internal(e.to_string()))?;
    let addr = listener
        .local_addr()
        .map_err(|e| TransportError::internal(e.to_string()))?;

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
                        service_fn(move |req| {
                            subscription_probe_server_upgrade(req, Arc::clone(&state))
                        }),
                    )
                    .with_upgrades();

                let _ = connection.await;
            });
        }
    });

    Ok(format!("ws://{}", addr))
}

async fn subscription_probe_server_upgrade(
    mut req: Request<Incoming>,
    state: Arc<SubscriptionProbeServerState>,
) -> hpx_yawc::Result<Response<Empty<Bytes>>> {
    let (response, fut) = WebSocket::upgrade_with_options(&mut req, Options::default())?;

    tokio::spawn(async move {
        let mut ws = match fut.await {
            Ok(ws) => ws,
            Err(_) => return,
        };

        while let Some(frame) = ws.next().await {
            if frame.opcode() != OpCode::Text {
                continue;
            }

            let text = match std::str::from_utf8(frame.payload()) {
                Ok(text) => text,
                Err(_) => continue,
            };

            if text.starts_with("SUB:") {
                let _ = state.sub_tx.send(text.to_string()).await;
            }
        }
    });

    Ok(response)
}

#[tokio::test]
async fn establish_connection_auth_and_resubscribe() -> TransportResult<()> {
    struct AuthHandler;

    impl ProtocolHandler for AuthHandler {
        fn build_auth_message(&self) -> Option<WsMessage> {
            Some(WsMessage::text("AUTH"))
        }

        fn is_auth_success(&self, message: &str) -> bool {
            message == "AUTH_OK"
        }

        fn is_auth_failure(&self, message: &str) -> bool {
            message == "AUTH_FAIL"
        }

        fn classify_message(&self, _message: &str) -> MessageKind {
            MessageKind::Unknown
        }

        fn extract_request_id(&self, _message: &str) -> Option<RequestId> {
            None
        }

        fn extract_topic(&self, _message: &str) -> Option<Topic> {
            None
        }

        fn build_subscribe(&self, topics: &[Topic], _request_id: RequestId) -> WsMessage {
            let topic = topics.first().map_or("unknown", |t| t.as_str());
            WsMessage::text(format!("SUB:{topic}"))
        }

        fn build_unsubscribe(&self, topics: &[Topic], _request_id: RequestId) -> WsMessage {
            let topic = topics.first().map_or("unknown", |t| t.as_str());
            WsMessage::text(format!("UNSUB:{topic}"))
        }
    }

    let (auth_tx, auth_rx) = oneshot::channel();
    let (sub_tx, sub_rx) = oneshot::channel();
    let state = Arc::new(AuthServerState {
        conn_count: AtomicU64::new(0),
        auth_tx: Mutex::new(Some(auth_tx)),
        sub_tx: Mutex::new(Some(sub_tx)),
    });

    let url = start_auth_server(Arc::clone(&state)).await.expect("server");
    let mut config = WsConfig::new(url).auth_on_connect(true);
    config.request_timeout = Duration::from_secs(1);
    let config = Arc::new(config);

    let subs = SubscriptionStore::new(Arc::clone(&config));
    let _ = subs.subscribe(Topic::from("trades.BTC"));

    let pending = Arc::new(PendingRequestStore::new(Arc::clone(&config)));
    let (event_tx, mut event_rx) = mpsc::channel(2);
    let ready = Arc::new(AtomicBool::new(false));
    let mut epoch = ConnectionEpoch(0);

    let _ = establish_connection(
        &config,
        &AuthHandler,
        &subs,
        &pending,
        &event_tx,
        &mut epoch,
        &ready,
    )
    .await?;

    timeout(Duration::from_secs(1), auth_rx)
        .await
        .map_err(|_| TransportError::internal("auth timeout"))?
        .map_err(|_| TransportError::internal("auth channel closed"))?;

    timeout(Duration::from_secs(1), sub_rx)
        .await
        .map_err(|_| TransportError::internal("subscribe timeout"))?
        .map_err(|_| TransportError::internal("subscribe channel closed"))?;

    let event = timeout(Duration::from_secs(1), event_rx.recv())
        .await
        .map_err(|_| TransportError::internal("event timeout"))?
        .ok_or_else(|| TransportError::internal("event channel closed"))?;

    match event {
        Event::Connected {
            epoch: connected_epoch,
        } => {
            assert_eq!(connected_epoch.0, 1);
        }
        other => unreachable!("unexpected event: {other:?}"),
    }

    assert_eq!(epoch.0, 1);
    // HEAD redirect check is skipped, so only 1 TCP connection (WebSocket upgrade)
    assert_eq!(state.conn_count.load(Ordering::Relaxed), 1);

    Ok(())
}

#[test]
fn backoff_without_jitter_is_deterministic() {
    let config = BackoffConfig {
        initial_delay: Duration::from_millis(100),
        max_delay: Duration::from_millis(1000),
        factor: 2.0,
        jitter: 0.0,
    };
    let mut backoff = config.build();

    // backon uses f32 arithmetic for exponential growth, so compare at
    // millisecond granularity to tolerate sub-microsecond drift.
    assert_eq!(backoff.next().map(|d| d.as_millis()), Some(100));
    assert_eq!(backoff.next().map(|d| d.as_millis()), Some(200));
    assert_eq!(backoff.next().map(|d| d.as_millis()), Some(400));
    assert_eq!(backoff.next().map(|d| d.as_millis()), Some(800));
    assert_eq!(backoff.next().map(|d| d.as_millis()), Some(1000));
}

#[tokio::test]
#[ignore = "requires connected WS server, use --include-ignored"]
async fn connection_driver_reconnects_and_resubscribes() -> TransportResult<()> {
    struct ReconnectHandler;

    impl ProtocolHandler for ReconnectHandler {
        fn classify_message(&self, _message: &str) -> MessageKind {
            MessageKind::Unknown
        }

        fn extract_request_id(&self, _message: &str) -> Option<RequestId> {
            None
        }

        fn extract_topic(&self, _message: &str) -> Option<Topic> {
            None
        }

        fn build_subscribe(&self, topics: &[Topic], _request_id: RequestId) -> WsMessage {
            let topic = topics.first().map_or("unknown", |t| t.as_str());
            WsMessage::text(format!("SUB:{topic}"))
        }

        fn build_unsubscribe(&self, topics: &[Topic], _request_id: RequestId) -> WsMessage {
            let topic = topics.first().map_or("unknown", |t| t.as_str());
            WsMessage::text(format!("UNSUB:{topic}"))
        }
    }

    let (first_tx, first_rx) = oneshot::channel();
    let (second_tx, second_rx) = oneshot::channel();
    let state = Arc::new(ReconnectServerState {
        conn_count: AtomicU64::new(0),
        sub_txs: Mutex::new(VecDeque::from([first_tx, second_tx])),
    });

    let url = start_reconnect_server(Arc::clone(&state))
        .await
        .expect("server");
    let mut config = WsConfig::new(url);
    config.reconnect_initial_delay = Duration::from_millis(10);
    config.reconnect_max_delay = Duration::from_millis(20);
    config.reconnect_backoff_factor = 2.0;
    config.reconnect_jitter = 0.0;
    config.ping_interval = Duration::from_secs(60);
    config.pending_cleanup_interval = Duration::from_secs(60);
    let config = Arc::new(config);

    let pending = Arc::new(PendingRequestStore::new(Arc::clone(&config)));
    let subs = Arc::new(SubscriptionStore::new(Arc::clone(&config)));
    let ready = Arc::new(AtomicBool::new(false));
    let _ = subs.subscribe(Topic::from("trades.BTC"));

    let (ctrl_tx, ctrl_rx) = mpsc::channel(1);
    let (cmd_tx, cmd_rx) = mpsc::channel(1);
    let (event_tx, mut event_rx) = mpsc::channel(4);

    let driver = tokio::spawn(connection_driver(
        Arc::clone(&config),
        ReconnectHandler,
        ctrl_rx,
        cmd_rx,
        event_tx,
        Arc::clone(&pending),
        Arc::clone(&subs),
        Arc::clone(&ready),
        Arc::new(AtomicU64::new(0)),
    ));

    timeout(Duration::from_secs(3), first_rx)
        .await
        .map_err(|_| TransportError::internal("first subscribe timeout"))?
        .map_err(|_| TransportError::internal("first subscribe channel closed"))?;

    let mut saw_connected = false;
    let mut saw_disconnected = false;
    for _ in 0..3 {
        if let Ok(Some(event)) = timeout(Duration::from_secs(3), event_rx.recv()).await {
            match event {
                Event::Connected { .. } => saw_connected = true,
                Event::Disconnected { .. } => saw_disconnected = true,
                Event::Message(_) => {}
            }
        }
        if saw_connected && saw_disconnected {
            break;
        }
    }

    timeout(Duration::from_secs(3), second_rx)
        .await
        .map_err(|_| TransportError::internal("second subscribe timeout"))?
        .map_err(|_| TransportError::internal("second subscribe channel closed"))?;

    assert!(saw_connected, "expected at least one Connected event");
    assert!(saw_disconnected, "expected a Disconnected event after drop");
    assert!(state.conn_count.load(Ordering::Relaxed) >= 2);

    let _ = ctrl_tx.send(ControlCommand::Close).await;
    drop(cmd_tx);
    let _ = driver.await;

    Ok(())
}

/// Regression test: an app-level pong ("pong" text answering our "ping"
/// text, as Bitget does with `use_websocket_ping(false)`) must clear the
/// pending-ping flag exactly like a WS-level Pong. Before the fix, every
/// app-ping connection died ~one ping-interval after its last data frame
/// even though the server answered every ping — the chronic "Pong
/// timeout" storm on quiet private streams.
#[tokio::test]
async fn app_level_pong_keeps_idle_connection_alive() -> TransportResult<()> {
    struct PingPongHandler;

    impl ProtocolHandler for PingPongHandler {
        fn classify_message(&self, _message: &str) -> MessageKind {
            MessageKind::Unknown
        }

        fn extract_request_id(&self, _message: &str) -> Option<RequestId> {
            None
        }

        fn extract_topic(&self, _message: &str) -> Option<Topic> {
            None
        }

        fn build_subscribe(&self, topics: &[Topic], _request_id: RequestId) -> WsMessage {
            let topic = topics.first().map_or("unknown", |t| t.as_str());
            WsMessage::text(format!("SUB:{topic}"))
        }

        fn build_unsubscribe(&self, topics: &[Topic], _request_id: RequestId) -> WsMessage {
            let topic = topics.first().map_or("unknown", |t| t.as_str());
            WsMessage::text(format!("UNSUB:{topic}"))
        }

        fn build_ping(&self) -> Option<WsMessage> {
            Some(WsMessage::text("ping"))
        }

        fn is_pong_response(&self, message: &str) -> bool {
            message == "pong"
        }
    }

    let ping_count = Arc::new(AtomicU64::new(0));
    let ping_count_for_server = Arc::clone(&ping_count);
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|err| TransportError::internal(err.to_string()))?;
    let addr = listener
        .local_addr()
        .map_err(|err| TransportError::internal(err.to_string()))?;

    async fn pingpong_server_upgrade(
        mut req: Request<Incoming>,
        ping_count: Arc<AtomicU64>,
    ) -> hpx_yawc::Result<Response<Empty<Bytes>>> {
        let (response, fut) = WebSocket::upgrade_with_options(&mut req, Options::default())?;
        tokio::spawn(async move {
            let mut ws = fut.await.expect("test upgrade must succeed");
            use futures_util::SinkExt;
            while let Some(frame) = ws.next().await {
                if frame.opcode() != OpCode::Text {
                    continue;
                }
                let Ok(text) = std::str::from_utf8(frame.payload()) else {
                    continue;
                };
                // Answer app pings, stay silent otherwise: the
                // connection is fully idle apart from heartbeat.
                if text == "ping" {
                    ping_count.fetch_add(1, Ordering::Relaxed);
                    let _ = ws.send(Frame::text(Bytes::from_static(b"pong"))).await;
                }
            }
        });
        Ok(response)
    }

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("test accept must succeed");
        let io = TokioIo::new(stream);
        let conn = http1::Builder::new()
            .serve_connection(
                io,
                service_fn(move |req: Request<Incoming>| {
                    pingpong_server_upgrade(req, Arc::clone(&ping_count_for_server))
                }),
            )
            .with_upgrades();
        let _ = conn.await;
    });

    let mut config = WsConfig::new(format!("ws://{addr}"));
    config.use_websocket_ping = false;
    // NOTE: pong_timeout must be SHORTER than ping_interval here (as in
    // production: 10s vs 25s). The bug only bites then: with the flag
    // never cleared, the second tick sees elapsed > timeout and kills a
    // healthy connection. Equal/longer timeouts mask it because every
    // pong refreshes last_activity first.
    config.ping_interval = Duration::from_millis(100);
    config.pong_timeout = Duration::from_millis(30);
    config.reconnect_initial_delay = Duration::from_secs(60);
    config.reconnect_max_delay = Duration::from_secs(60);
    let config = Arc::new(config);

    let pending = Arc::new(PendingRequestStore::new(Arc::clone(&config)));
    let subs = Arc::new(SubscriptionStore::new(Arc::clone(&config)));
    let ready = Arc::new(AtomicBool::new(false));

    let (ctrl_tx, ctrl_rx) = mpsc::channel(1);
    let (cmd_tx, cmd_rx) = mpsc::channel(1);
    let (event_tx, mut event_rx) = mpsc::channel(16);

    let driver = tokio::spawn(connection_driver(
        Arc::clone(&config),
        PingPongHandler,
        ctrl_rx,
        cmd_rx,
        event_tx,
        Arc::clone(&pending),
        Arc::clone(&subs),
        Arc::clone(&ready),
        Arc::new(AtomicU64::new(0)),
    ));

    // ~600ms covers several ping cycles on a fully idle connection.
    // Before the fix the driver died on the second cycle (Pong timeout)
    // and emitted Disconnected; after the fix it stays Connected.
    let deadline = tokio::time::Instant::now() + Duration::from_millis(600);
    let mut saw_disconnected = false;
    while tokio::time::Instant::now() < deadline {
        match timeout(Duration::from_millis(100), event_rx.recv()).await {
            Ok(Some(Event::Disconnected { .. })) => {
                saw_disconnected = true;
                break;
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }
    assert!(
        !saw_disconnected,
        "idle connection must survive on app-level pongs"
    );
    assert!(
        ping_count.load(Ordering::Relaxed) >= 2,
        "server must have observed multiple app pings"
    );

    let _ = ctrl_tx.send(ControlCommand::Close).await;
    drop(cmd_tx);
    let _ = timeout(Duration::from_secs(3), driver).await;

    Ok(())
}

#[tokio::test]
#[ignore = "requires connected WS server, use --include-ignored"]
async fn initial_subscription_is_sent_once_even_if_requested_before_ready() -> TransportResult<()> {
    #[derive(Clone)]
    struct ProbeHandler;

    impl ProtocolHandler for ProbeHandler {
        fn classify_message(&self, _message: &str) -> MessageKind {
            MessageKind::Unknown
        }

        fn extract_request_id(&self, _message: &str) -> Option<RequestId> {
            None
        }

        fn extract_topic(&self, _message: &str) -> Option<Topic> {
            None
        }

        fn build_subscribe(&self, topics: &[Topic], _request_id: RequestId) -> WsMessage {
            let topic = topics.first().map_or("unknown", |topic| topic.as_str());
            WsMessage::text(format!("SUB:{topic}"))
        }

        fn build_unsubscribe(&self, topics: &[Topic], _request_id: RequestId) -> WsMessage {
            let topic = topics.first().map_or("unknown", |topic| topic.as_str());
            WsMessage::text(format!("UNSUB:{topic}"))
        }
    }

    let (sub_tx, mut sub_rx) = mpsc::channel(4);
    let state = Arc::new(SubscriptionProbeServerState { sub_tx });
    let url = start_subscription_probe_server(state).await?;

    let config = WsConfig::new(url)
        .connect_timeout(Duration::from_secs(1))
        .request_timeout(Duration::from_secs(1))
        .ping_interval(Duration::from_secs(60))
        .pong_timeout(Duration::from_secs(60))
        .reconnect_max_attempts(Some(0));

    let client = crate::transport::ws::ws_client::WsClient::connect(config, ProbeHandler).await?;
    let _guard = client.subscribe("trades.BTC").await?;

    let first = timeout(Duration::from_secs(3), sub_rx.recv())
        .await
        .map_err(|_| TransportError::internal("first subscribe timeout"))?
        .ok_or_else(|| TransportError::internal("first subscribe channel closed"))?;
    assert_eq!(first, "SUB:trades.BTC");

    assert!(
        timeout(Duration::from_millis(500), sub_rx.recv())
            .await
            .is_err(),
        "initial connect should not emit a duplicate subscribe for the same topic"
    );

    client.close().await?;

    Ok(())
}

#[tokio::test]
async fn connection_handle_subscribe_defers_command_until_ready() {
    let (handle, mut cmd_rx, _pending) = build_handle_with_ready(false);
    let _guard = handle.subscribe("trades.BTC").await.expect("subscribe");

    assert!(
        cmd_rx.try_recv().is_err(),
        "subscribe should stay buffered until ready"
    );
}
