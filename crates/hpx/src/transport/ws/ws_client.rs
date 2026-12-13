//! User-facing WebSocket client API.
//!
//! The [`WsClient`] provides a clean, ergonomic interface for WebSocket
//! communication with support for both request-response and subscription patterns.

use std::{
    marker::PhantomData,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use serde::{Serialize, de::DeserializeOwned};
use tokio::{
    sync::mpsc::{self, Receiver},
    task::JoinHandle,
};

use super::{
    config::WsConfig,
    connection::{Connection, Event, SubscriptionGuard},
    protocol::{ProtocolHandler, WsMessage},
    types::Topic,
};
use crate::transport::error::TransportResult;

/// WebSocket client for dual-pattern communication.
///
/// Supports both:
/// - **Request-Response**: Correlated requests with automatic timeout
/// - **Subscriptions**: Topic-based event streams via broadcast channels
///
/// The client is cheap to clone and can be shared across tasks.
///
/// # Example
///
/// ```rust,ignore
/// let config = WsConfig::new("wss://api.example.com/ws");
/// let handler = MyProtocolHandler::new();
/// let client = WsClient::connect(config, handler).await?;
///
/// // Subscribe to a topic
/// let mut guard = client.subscribe("orderbook.BTC").await?;
///
/// // Send a request
/// let response: MyResponse = client.request(&MyRequest::new()).await?;
///
/// // Receive subscription updates
/// while let Some(msg) = guard.recv().await {
///     println!("Update: {:?}", msg);
/// }
/// ```
#[derive(Clone)]
pub struct WsClient<H: ProtocolHandler> {
    /// Handle to the underlying connection.
    handle: super::connection::ConnectionHandle,
    /// Background task draining the event stream. Aborted by [`Self::close`];
    /// `close()` is idempotent and safe to call from any clone.
    stream_task: Arc<JoinHandle<()>>,
    /// Outbound event receiver, taken exactly once via [`Self::take_event_receiver`].
    event_rx: Arc<parking_lot::Mutex<Option<Receiver<Event>>>>,
    /// Whether the drain task should forward events into `event_rx`.
    forward_events: Arc<AtomicBool>,
    /// Protocol handler marker.
    _marker: PhantomData<H>,
}

impl<H: ProtocolHandler> WsClient<H> {
    /// Connect to a WebSocket server.
    ///
    /// Spawns a background actor to manage the connection lifecycle.
    pub async fn connect(config: WsConfig, handler: H) -> TransportResult<Self> {
        let url = config.url.clone();
        let (handle, stream) = Connection::connect(config.clone(), handler).await?;
        // Bounded control-event channel: events are a best-effort control
        // surface (heartbeats, reconnects, control frames), so when the
        // consumer is slower than the producer we drop the newest event
        // instead of buffering without bound. Dropped events are recoverable
        // (the next connection event or reconnect refreshes state).
        let (event_tx, event_rx) = mpsc::channel::<Event>(config.event_channel_capacity);
        let event_rx = Arc::new(parking_lot::Mutex::new(Some(event_rx)));
        let forward_events = Arc::new(AtomicBool::new(false));
        // Share the connection's drop counter so control-event drops surface
        // through the same resync signal as broadcast lag.
        let dropped = Arc::clone(handle.drop_counter());
        let stream_task = tokio::spawn({
            let forward_events = Arc::clone(&forward_events);
            async move {
                let mut stream = stream;
                while let Some(event) = stream.next().await {
                    // Only forward once the caller has taken the receiver out;
                    // otherwise silently drain so the internal bounded event
                    // channel keeps being consumed without backpressure.
                    if forward_events.load(Ordering::Acquire) {
                        match event_tx.try_send(event) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                // Consumer is not draining fast enough. Drop the
                                // newest control event rather than letting the
                                // queue grow without bound, and count it: a
                                // nonzero total means the consumer is behind and
                                // downstream state must be resynchronized.
                                let total = dropped.fetch_add(1, Ordering::Relaxed) + 1;
                                #[cfg(feature = "transport-metrics")]
                                crate::transport::metrics::record_dropped_events(1);
                                tracing::warn!(
                                    total,
                                    "websocket event channel full; dropping control event"
                                );
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                // The optional event receiver is a best-effort control
                                // surface. If the caller drops it, keep draining the
                                // underlying connection stream so transport control
                                // frames do not back up and start emitting spurious
                                // "channel closed" warnings every heartbeat tick.
                                forward_events.store(false, Ordering::Release);
                                tracing::debug!(
                                    "websocket event receiver dropped; disabling event forwarding"
                                );
                            }
                        }
                    }
                }
            }
        });

        tracing::info!(url = %url, "WebSocket client created");

        Ok(Self {
            handle,
            stream_task: Arc::new(stream_task),
            event_rx,
            forward_events,
            _marker: PhantomData,
        })
    }

    /// Check if the client can send commands.
    ///
    /// Returns `false` if the actor has shut down.
    pub fn is_connected(&self) -> bool {
        self.handle.is_connected()
    }

    /// Whether the connection is fully established and ready for traffic
    /// (WebSocket upgraded and, when `auth_on_connect` is set, authenticated).
    ///
    /// Unlike [`Self::is_connected`] (which only checks that the background
    /// actor is alive), this reflects the handshake state: it turns `true`
    /// only after the connection driver finishes establishing the socket and
    /// the auth handshake (if any).
    pub fn is_ready(&self) -> bool {
        self.handle.is_ready()
    }

    /// Take the outbound connection-event receiver.
    ///
    /// Once taken, the background drain task forwards every connection event —
    /// including [`Event::Message`] for System/Control/Unknown frames — to the
    /// returned receiver. Until then, events are silently drained so the
    /// internal bounded connection channel never stalls. This is a one-shot
    /// API: the second call returns `None`.
    pub fn take_event_receiver(&self) -> Option<Receiver<Event>> {
        self.forward_events.store(true, Ordering::Release);
        self.event_rx.lock().take()
    }

    // ========================================================================
    // Request-Response API
    // ========================================================================

    /// Send a typed request and await a typed response.
    ///
    /// Uses the default timeout from configuration.
    pub async fn request<R, T>(&self, request: &R) -> TransportResult<T>
    where
        R: Serialize,
        T: DeserializeOwned,
    {
        self.request_with_timeout(request, None).await
    }

    /// Send a typed request with a custom timeout.
    pub async fn request_with_timeout<R, T>(
        &self,
        request: &R,
        timeout: Option<Duration>,
    ) -> TransportResult<T>
    where
        R: Serialize,
        T: DeserializeOwned,
    {
        self.handle.request_with_timeout(request, timeout).await
    }

    /// Send a raw message and await a raw response.
    pub async fn request_raw(&self, message: WsMessage) -> TransportResult<String> {
        self.handle.request_raw(message).await
    }

    /// Send a raw message with a custom timeout.
    pub async fn request_raw_with_timeout(
        &self,
        message: WsMessage,
        timeout: Option<Duration>,
    ) -> TransportResult<String> {
        self.handle.request_raw_with_timeout(message, timeout).await
    }

    // ========================================================================
    // Subscription API
    // ========================================================================

    /// Subscribe to a topic.
    ///
    /// Returns a `SubscriptionGuard` for subscription updates.
    pub async fn subscribe(&self, topic: impl Into<Topic>) -> TransportResult<SubscriptionGuard> {
        self.handle.subscribe(topic).await
    }

    /// Subscribe to multiple topics.
    pub async fn subscribe_many(
        &self,
        topics: impl IntoIterator<Item = impl Into<Topic>>,
    ) -> TransportResult<Vec<SubscriptionGuard>> {
        self.handle.subscribe_many(topics).await
    }

    /// Unsubscribe from a topic.
    pub async fn unsubscribe(&self, topic: impl Into<Topic>) -> TransportResult<()> {
        self.handle.unsubscribe(topic).await
    }

    // ========================================================================
    // Low-Level API
    // ========================================================================

    /// Send a message without expecting a response.
    pub async fn send(&self, message: WsMessage) -> TransportResult<()> {
        self.handle.send(message).await
    }

    /// Send a JSON message without expecting a response.
    pub async fn send_json<T: Serialize>(&self, payload: &T) -> TransportResult<()> {
        let json = serde_json::to_string(payload)?;
        self.send(WsMessage::text(json)).await
    }

    /// Close the connection gracefully.
    ///
    /// Shuts down the connection driver and aborts the event-drain task.
    /// Idempotent: safe to call multiple times and from any clone. Call this
    /// instead of relying on `drop()` — dropping the last clone without
    /// `close()` leaves an infinite-retry driver running until the stream
    /// ends on its own.
    pub async fn close(&self) -> TransportResult<()> {
        let result = self.handle.close().await;
        self.stream_task.abort();
        result
    }

    /// Get the number of pending requests.
    pub fn pending_count(&self) -> usize {
        self.handle.pending_count()
    }

    /// Get the number of active subscriptions.
    pub fn subscription_count(&self) -> usize {
        self.handle.subscription_count()
    }

    /// Total frames dropped because the consumer fell behind.
    ///
    /// Covers broadcast-lag drops plus driver-side drops (event-channel
    /// backpressure, oversized frames, invalid UTF-8 payloads). Callers MUST
    /// treat a nonzero value as a resync trigger: order-book or position
    /// state derived from this feed is suspect until resynchronized.
    pub fn lagged_frames(&self) -> u64 {
        self.handle.lagged_frames()
    }

    /// Get all subscribed topics.
    pub fn subscribed_topics(&self) -> Vec<Topic> {
        self.handle.subscribed_topics()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures_util::StreamExt;
    use hpx_yawc::{Options, WebSocket};
    use http_body_util::Empty;
    use hyper::{
        Request, Response,
        body::{Bytes, Incoming},
        server::conn::http1,
        service::service_fn,
    };
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;

    use super::{super::types::RequestId, *};

    /// A minimal protocol handler for testing.
    struct TestHandler;

    impl ProtocolHandler for TestHandler {
        fn classify_message(&self, _message: &str) -> super::super::types::MessageKind {
            super::super::types::MessageKind::Update
        }

        fn extract_topic(&self, _message: &str) -> Option<Topic> {
            None
        }

        fn extract_request_id(&self, _message: &str) -> Option<RequestId> {
            None
        }

        fn build_subscribe(&self, _topics: &[Topic], _request_id: RequestId) -> WsMessage {
            WsMessage::text("{}")
        }

        fn build_unsubscribe(&self, _topics: &[Topic], _request_id: RequestId) -> WsMessage {
            WsMessage::text("{}")
        }
    }

    #[test]
    fn test_ws_client_is_send_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}

        // Verify WsClient is Send + Sync (required for sharing across tasks)
        assert_send::<WsClient<TestHandler>>();
        assert_sync::<WsClient<TestHandler>>();
    }

    #[test]
    fn ws_client_exposes_connection_handle() {
        fn assert_has_handle<H: ProtocolHandler>(client: &WsClient<H>) {
            let _ = &client.handle;
        }

        let _ = assert_has_handle::<TestHandler>;
    }

    /// A minimal WS server that accepts one connection and holds it open.
    async fn hold_open_upgrade(
        mut req: Request<Incoming>,
    ) -> hpx_yawc::Result<Response<Empty<Bytes>>> {
        let (response, fut) = WebSocket::upgrade_with_options(&mut req, Options::default())?;
        tokio::spawn(async move {
            if let Ok(mut ws) = fut.await {
                while let Some(_frame) = ws.next().await {}
            }
        });
        Ok(response)
    }

    #[tokio::test]
    async fn take_event_receiver_first_some_second_none() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let addr = listener.local_addr().expect("listener local addr");

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept connection");
            let io = TokioIo::new(stream);
            let conn_fut = http1::Builder::new()
                .serve_connection(io, service_fn(hold_open_upgrade))
                .with_upgrades();
            let _ = conn_fut.await;
        });

        let config = WsConfig::new(format!("ws://{addr}"))
            .connect_timeout(Duration::from_secs(1))
            .ping_interval(Duration::from_secs(60))
            .pong_timeout(Duration::from_secs(60))
            .reconnect_max_attempts(Some(0));

        let client = WsClient::connect(config, TestHandler)
            .await
            .expect("connect");

        // First call takes the receiver out; second call returns None.
        assert!(client.take_event_receiver().is_some());
        assert!(client.take_event_receiver().is_none());
    }
}

impl<H: ProtocolHandler> std::fmt::Debug for WsClient<H> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WsClient")
            .field("handle", &self.handle)
            .finish_non_exhaustive()
    }
}
