use super::{
    Arc, AtomicBool, AtomicU64, Client, Context, DeserializeOwned, Duration, Instant, Message,
    MessageKind, Ordering, PendingRequestStore, Pin, Poll, ProtocolHandler, RequestId, Serialize,
    Stream, SubscriptionStore, Topic, TransportError, TransportResult, WebSocket,
    WebSocketRequestBuilder, WebSocketWrite, WsConfig, WsMessage, async_trait, broadcast,
    connection_driver, mpsc, resolve_env_proxy_url_for, timeout,
};

/// Monotonic generation number for one successful connection.
///
/// A reconnect increments the epoch, so downstream consumers can discard
/// state that belongs to the previous socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConnectionEpoch(pub u64);

/// Connection state machine states.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    /// Not connected.
    Disconnected,
    /// Attempting to connect.
    Connecting,
    /// WebSocket connection established.
    Connected,
    /// Performing authentication.
    Authenticating,
    /// Fully connected and authenticated, ready for traffic.
    Ready,
    /// Reconnecting after a disconnect.
    Reconnecting {
        /// Current attempt number.
        attempt: u32,
    },
    /// Gracefully closing.
    Closing,
    /// Fully closed, will not reconnect.
    Closed,
}

impl ConnectionState {
    /// Check if the connection is ready for traffic.
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }

    /// Check if the connection is closed (terminal state).
    pub fn is_closed(&self) -> bool {
        matches!(self, Self::Closed)
    }
}

/// Control-plane command accepted by the connection driver.
#[derive(Debug, Clone)]
pub enum ControlCommand {
    /// Gracefully close the connection and stop reconnecting.
    Close,
    /// Tear down the current socket and reconnect immediately.
    Reconnect {
        /// Human-readable reason recorded in the reconnect log.
        reason: String,
    },
}

/// Data-plane command accepted by the connection task.
#[derive(Debug, Clone)]
pub enum DataCommand {
    /// Subscribe to one or more topics.
    Subscribe {
        /// Topics to subscribe.
        topics: Vec<Topic>,
    },
    /// Unsubscribe from one or more topics.
    Unsubscribe {
        /// Topics to unsubscribe.
        topics: Vec<Topic>,
    },
    /// Send an arbitrary WebSocket message.
    Send {
        /// Message to send.
        message: WsMessage,
    },
    /// Send a request and correlate the response by `request_id`.
    Request {
        /// Request payload.
        message: WsMessage,
        /// Correlation id.
        request_id: RequestId,
    },
}

/// One inbound WebSocket frame after classification and routing.
#[derive(Debug, Clone)]
pub struct IncomingMessage {
    /// Raw frame.
    pub raw: WsMessage,
    /// UTF-8 text when the frame is text (or binary decoded by the handler).
    pub text: Option<String>,
    /// Classified message kind.
    pub kind: MessageKind,
    /// Topic extracted by the protocol handler, if any.
    pub topic: Option<Topic>,
}

/// Lifecycle and data events emitted by a connection.
#[derive(Debug, Clone)]
pub enum Event {
    /// A connection became ready (authenticated when configured).
    Connected {
        /// Epoch of the new connection.
        epoch: ConnectionEpoch,
    },
    /// A connection was lost; a reconnect may follow.
    Disconnected {
        /// Epoch of the lost connection.
        epoch: ConnectionEpoch,
        /// Reason reported by the driver.
        reason: String,
    },
    /// An inbound message.
    Message(IncomingMessage),
}

/// RAII guard for one topic subscription.
///
/// Dropping the last guard for a topic sends an unsubscribe command. A guard
/// can also be consumed into the broadcast receiver with
/// [`SubscriptionGuard::into_receiver`].
pub struct SubscriptionGuard {
    pub(crate) topic: Topic,
    pub(crate) subs: Arc<SubscriptionStore>,
    pub(crate) cmd_tx: mpsc::Sender<DataCommand>,
    pub(crate) ready: Arc<AtomicBool>,
    pub(crate) rx: Option<broadcast::Receiver<WsMessage>>,
    pub(crate) lagged_frames: Arc<AtomicU64>,
    /// When `true`, broadcast lag is treated as a stream desync: the guard
    /// surfaces a closed stream and asks the connection driver to reconnect
    /// (re-subscribe every topic, which re-arms venue snapshots).
    pub(crate) treat_lagged_as_stream_desync: bool,
    /// Control channel used to request a reconnect on stream desync.
    pub(crate) ctrl_tx: mpsc::Sender<ControlCommand>,
}

impl SubscriptionGuard {
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn new(
        topic: Topic,
        subs: Arc<SubscriptionStore>,
        cmd_tx: mpsc::Sender<DataCommand>,
        ready: Arc<AtomicBool>,
        rx: broadcast::Receiver<WsMessage>,
        lagged_frames: Arc<AtomicU64>,
        treat_lagged_as_stream_desync: bool,
        ctrl_tx: mpsc::Sender<ControlCommand>,
    ) -> Self {
        Self {
            topic,
            subs,
            cmd_tx,
            ready,
            rx: Some(rx),
            lagged_frames,
            treat_lagged_as_stream_desync,
            ctrl_tx,
        }
    }

    /// Take the subscription receiver without panicking.
    ///
    /// This is the panic-free form of [`Self::into_receiver`]: prefer it in
    /// new code so a double-take degrades to `None` instead of aborting the
    /// caller. A `None` means the guard no longer owns a receiver; treat it
    /// as a closed stream and resynchronize downstream state.
    pub fn try_into_receiver(mut self) -> Option<broadcast::Receiver<WsMessage>> {
        self.rx.take()
    }

    /// Take the subscription receiver.
    ///
    /// The receiver is always present on a freshly created guard and this
    /// method consumes `self`, so the empty case is unreachable in practice.
    /// The defensive fallback returns an already-closed receiver instead of
    /// panicking, so no public API in this crate can panic on caller input.
    pub fn into_receiver(self) -> broadcast::Receiver<WsMessage> {
        self.try_into_receiver().unwrap_or_else(|| {
            tracing::warn!("SubscriptionGuard receiver already taken; returning a closed receiver");
            let (_tx, rx) = broadcast::channel(1);
            rx
        })
    }

    /// Receive the next message from this subscription with broadcast status.
    pub async fn recv_result(&mut self) -> Result<WsMessage, broadcast::error::RecvError> {
        let Some(rx) = self.rx.as_mut() else {
            return Err(broadcast::error::RecvError::Closed);
        };

        match rx.recv().await {
            Ok(message) => Ok(message),
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                self.note_lagged(skipped);
                if self.treat_lagged_as_stream_desync {
                    self.request_reconnect_on_desync(skipped);
                    return Err(broadcast::error::RecvError::Closed);
                }
                Err(broadcast::error::RecvError::Lagged(skipped))
            }
            Err(err) => Err(err),
        }
    }

    /// Receive the next message from this subscription.
    pub async fn recv(&mut self) -> Option<WsMessage> {
        loop {
            match self.recv_result().await {
                Ok(message) => return Some(message),
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }

    /// Try to receive a message without blocking, preserving lagged state.
    pub fn try_recv_result(&mut self) -> Result<WsMessage, broadcast::error::TryRecvError> {
        let Some(rx) = self.rx.as_mut() else {
            return Err(broadcast::error::TryRecvError::Closed);
        };

        match rx.try_recv() {
            Ok(message) => Ok(message),
            Err(broadcast::error::TryRecvError::Lagged(skipped)) => {
                self.note_lagged(skipped);
                if self.treat_lagged_as_stream_desync {
                    self.request_reconnect_on_desync(skipped);
                    return Err(broadcast::error::TryRecvError::Closed);
                }
                Err(broadcast::error::TryRecvError::Lagged(skipped))
            }
            Err(err) => Err(err),
        }
    }

    /// Record a broadcast frame loss on the (rare) lagged path: accumulate the
    /// drop count atomically for local observability and export it to the
    /// OpenTelemetry metrics pipeline when the `metrics` feature is enabled.
    pub(crate) fn note_lagged(&self, skipped: u64) {
        self.lagged_frames.fetch_add(skipped, Ordering::Relaxed);
        #[cfg(feature = "transport-metrics")]
        crate::transport::metrics::record_lagged_frames(skipped);
        tracing::debug!(
            skipped,
            "WebSocket broadcast receiver fell behind; frames dropped"
        );
    }

    /// Request a connection-level reconnect after dropped broadcast frames.
    ///
    /// The connection driver tears down the current WebSocket and re-establishes
    /// it, re-subscribing every registered topic — venues re-send their
    /// snapshots, repairing any local state that the dropped frames corrupted.
    /// The reconnect is requested via `try_send` so a saturated control channel
    /// (or an already-shut-down driver) degrades to the existing "count and
    /// continue" behaviour instead of blocking the subscriber.
    pub(crate) fn request_reconnect_on_desync(&self, skipped: u64) {
        let reason = format!("broadcast lagged, skipped {skipped} frames");
        if matches!(
            self.ctrl_tx.try_send(ControlCommand::Reconnect { reason }),
            Ok(())
        ) {
            tracing::warn!(
                skipped,
                "WebSocket broadcast lag treated as stream desync, requesting reconnect"
            );
        } else {
            tracing::warn!(
                skipped,
                "WebSocket broadcast lag treated as stream desync, but reconnect request failed"
            );
        }
    }

    /// Try to receive a message without blocking.
    pub fn try_recv(&mut self) -> Option<WsMessage> {
        loop {
            match self.try_recv_result() {
                Ok(message) => return Some(message),
                Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                Err(
                    broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed,
                ) => {
                    return None;
                }
            }
        }
    }
}

impl Drop for SubscriptionGuard {
    fn drop(&mut self) {
        if self.rx.is_none() {
            return;
        }
        if let Some(remaining) = self.subs.decrement_ref(&self.topic)
            && self.ready.load(Ordering::Acquire)
            && remaining == 0
        {
            let cmd_tx = self.cmd_tx.clone();
            let topic = self.topic.clone();
            let unsubscribe = DataCommand::Unsubscribe {
                topics: vec![topic],
            };

            match cmd_tx.try_send(unsubscribe) {
                Ok(()) => {}
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                    // The connection task is already gone — this happens during
                    // graceful shutdown when guards are dropped after the task
                    // exits (the connection was intentionally closed). Expected
                    // lifecycle signal, not an error worth warning about.
                    tracing::debug!("Connection task closed while dropping SubscriptionGuard");
                }
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    // Control channel saturated: never spawn unbounded tasks or
                    // block the dropping thread. Unsubscribe is best-effort;
                    // the topic entry was already ref-counted down, and the
                    // next resubscribe cycle / connection teardown reconciles
                    // server-side state. Dropping here bounds Drop latency.
                    tracing::debug!(
                        topic = %self.topic,
                        "command channel full while dropping SubscriptionGuard; skipping unsubscribe (best-effort)"
                    );
                    let _ = cmd_tx;
                }
            }
        }
    }
}

/// Cloneable handle used to drive a connection.
#[derive(Clone)]
pub struct ConnectionHandle {
    pub(crate) ctrl_tx: mpsc::Sender<ControlCommand>,
    pub(crate) cmd_tx: mpsc::Sender<DataCommand>,
    pub(crate) pending: Arc<PendingRequestStore>,
    pub(crate) subs: Arc<SubscriptionStore>,
    pub(crate) ready: Arc<AtomicBool>,
    pub(crate) config: Arc<WsConfig>,
    pub(crate) lagged_frames: Arc<AtomicU64>,
}

impl ConnectionHandle {
    /// Send a JSON request and decode the JSON response.
    pub async fn request<R, T>(&self, req: &R) -> TransportResult<T>
    where
        R: Serialize,
        T: DeserializeOwned,
    {
        self.request_with_timeout(req, None).await
    }

    /// Send a JSON request with an explicit per-request timeout.
    pub async fn request_with_timeout<R, T>(
        &self,
        req: &R,
        timeout_override: Option<Duration>,
    ) -> TransportResult<T>
    where
        R: Serialize,
        T: DeserializeOwned,
    {
        let json = serde_json::to_string(req)?;
        let response = self
            .request_raw_with_timeout(WsMessage::text(json), timeout_override)
            .await?;
        let parsed = serde_json::from_str(&response)?;
        Ok(parsed)
    }

    /// Send a raw WebSocket request and return the raw response text.
    pub async fn request_raw(&self, message: WsMessage) -> TransportResult<String> {
        self.request_raw_with_timeout(message, None).await
    }

    /// Send a raw WebSocket request with an explicit timeout.
    pub async fn request_raw_with_timeout(
        &self,
        message: WsMessage,
        timeout_override: Option<Duration>,
    ) -> TransportResult<String> {
        let timeout_duration = timeout_override.unwrap_or(self.config.request_timeout);

        if !self.pending.has_capacity() {
            return Err(TransportError::capacity_exceeded(
                "Too many pending requests",
            ));
        }

        let request_id = RequestId::new();
        let rx = match self.pending.add(request_id.clone(), timeout_override) {
            Some(rx) => rx,
            None => {
                return Err(TransportError::capacity_exceeded(
                    "Too many pending requests",
                ));
            }
        };

        let started = Instant::now();
        match timeout(
            timeout_duration,
            self.cmd_tx.send(DataCommand::Request {
                message,
                request_id: request_id.clone(),
            }),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                self.pending.remove(&request_id);
                return Err(TransportError::connection_closed(Some(
                    "Connection task shut down".to_string(),
                )));
            }
            Err(_) => {
                self.pending.remove(&request_id);
                return Err(TransportError::request_timeout(
                    timeout_duration,
                    request_id.to_string(),
                ));
            }
        }

        let remaining = timeout_duration.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            self.pending.remove(&request_id);
            return Err(TransportError::request_timeout(
                timeout_duration,
                request_id.to_string(),
            ));
        }

        match timeout(remaining, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(TransportError::internal("Request channel dropped")),
            Err(_) => {
                self.pending.remove(&request_id);
                Err(TransportError::request_timeout(
                    timeout_duration,
                    request_id.to_string(),
                ))
            }
        }
    }

    /// Subscribe to one topic and return its guard.
    pub async fn subscribe(&self, topic: impl Into<Topic>) -> TransportResult<SubscriptionGuard> {
        let topic = topic.into();
        let (rx, is_new) = self.subs.subscribe(topic.clone());

        if is_new && self.ready.load(Ordering::Acquire) {
            self.cmd_tx
                .send(DataCommand::Subscribe {
                    topics: vec![topic.clone()],
                })
                .await
                .map_err(|_| {
                    self.subs.unsubscribe(&topic);
                    TransportError::connection_closed(Some("Connection task shut down".to_string()))
                })?;
        }

        Ok(SubscriptionGuard::new(
            topic,
            Arc::clone(&self.subs),
            self.cmd_tx.clone(),
            Arc::clone(&self.ready),
            rx,
            Arc::clone(&self.lagged_frames),
            self.config.treat_lagged_as_stream_desync,
            self.ctrl_tx.clone(),
        ))
    }

    /// Subscribe to many topics in one command.
    pub async fn subscribe_many(
        &self,
        topics: impl IntoIterator<Item = impl Into<Topic>>,
    ) -> TransportResult<Vec<SubscriptionGuard>> {
        let topics: Vec<Topic> = topics.into_iter().map(Into::into).collect();
        tracing::debug!(
            requested_topics = ?topics.iter().map(|t| t.as_str().to_string()).collect::<Vec<_>>(),
            "subscribe_many: entry"
        );
        let mut guards = Vec::with_capacity(topics.len());
        let mut new_topics = Vec::new();

        for topic in &topics {
            let (rx, is_new) = self.subs.subscribe(topic.clone());
            tracing::debug!(
                topic = %topic.as_str(),
                is_new,
                "subscribe_many: registered topic"
            );
            guards.push(SubscriptionGuard::new(
                topic.clone(),
                Arc::clone(&self.subs),
                self.cmd_tx.clone(),
                Arc::clone(&self.ready),
                rx,
                Arc::clone(&self.lagged_frames),
                self.config.treat_lagged_as_stream_desync,
                self.ctrl_tx.clone(),
            ));
            if is_new {
                new_topics.push(topic.clone());
            }
        }

        let ready = self.ready.load(Ordering::Acquire);
        tracing::debug!(
            new_topic_count = new_topics.len(),
            new_topics = ?new_topics.iter().map(|t| t.as_str().to_string()).collect::<Vec<_>>(),
            ready,
            "subscribe_many: checking whether to send DataCommand::Subscribe"
        );
        if !new_topics.is_empty() && ready {
            let topics_to_send = new_topics.clone();
            tracing::debug!("subscribe_many: sending DataCommand::Subscribe to cmd_tx");
            self.cmd_tx
                .send(DataCommand::Subscribe {
                    topics: topics_to_send,
                })
                .await
                .map_err(|e| {
                    tracing::error!(error = %e, "subscribe_many: cmd_tx.send failed");
                    for topic in &new_topics {
                        self.subs.unsubscribe(topic);
                    }
                    TransportError::connection_closed(Some("Connection task shut down".to_string()))
                })?;
            tracing::debug!("subscribe_many: DataCommand::Subscribe sent successfully");
        } else {
            // Cold-start state hint: the WS handshake may still be in flight
            // (`ready=false`) or the topic list is empty. Nothing was sent and
            // the caller will retry once the connection is ready, so this is
            // informational, not an anomaly.
            tracing::debug!(
                new_topic_count = new_topics.len(),
                ready,
                "subscribe_many: NOT sending DataCommand::Subscribe (empty or not ready)"
            );
        }

        Ok(guards)
    }

    /// Unsubscribe from one topic.
    pub async fn unsubscribe(&self, topic: impl Into<Topic>) -> TransportResult<()> {
        let topic = topic.into();
        let was_last = self.subs.unsubscribe(&topic);

        if was_last && self.ready.load(Ordering::Acquire) {
            self.cmd_tx
                .send(DataCommand::Unsubscribe {
                    topics: vec![topic],
                })
                .await
                .map_err(|_| {
                    TransportError::connection_closed(Some("Connection task shut down".to_string()))
                })?;
        }

        Ok(())
    }

    /// Send an arbitrary WebSocket message.
    pub async fn send(&self, message: WsMessage) -> TransportResult<()> {
        self.cmd_tx
            .send(DataCommand::Send { message })
            .await
            .map_err(|_| {
                TransportError::connection_closed(Some("Connection task shut down".to_string()))
            })
    }

    /// Gracefully close the connection.
    pub async fn close(&self) -> TransportResult<()> {
        // Explicit, user-initiated shutdown — log at debug, not warn. Every
        // graceful service stop sends this command; it is the expected path.
        tracing::debug!(url = %self.config.url, "ConnectionHandle::close() invoked — sending ControlCommand::Close");
        self.ctrl_tx.send(ControlCommand::Close).await.map_err(|_| {
            TransportError::connection_closed(Some("Connection task shut down".to_string()))
        })
    }

    /// Whether the driver task is still alive.
    pub fn is_connected(&self) -> bool {
        !self.ctrl_tx.is_closed()
    }

    /// Whether the connection is fully established and ready for traffic
    /// (WebSocket upgraded and, when `auth_on_connect` is set, authenticated).
    ///
    /// This is set by the connection driver only after `establish_connection`
    /// completes, so callers can distinguish "actor spawned" (see
    /// [`Self::is_connected`]) from "handshake finished".
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Number of requests awaiting a response.
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Number of active topic subscriptions.
    pub fn subscription_count(&self) -> usize {
        self.subs.len()
    }

    /// Snapshot of the currently subscribed topics.
    pub fn subscribed_topics(&self) -> Vec<Topic> {
        self.subs.get_all_topics()
    }

    /// Total WebSocket frames dropped because a consumer fell behind.
    ///
    /// Counts broadcast-lag drops (a subscriber outran the ring buffer) plus
    /// driver-side drops: event-channel backpressure, oversized frames, and
    /// invalid UTF-8 payloads.
    ///
    /// A non-zero value indicates the subscriber (collector/strategy) cannot
    /// keep up with the venue feed; order-book state derived from that feed
    /// must be treated as suspect until resynchronized. Callers MUST treat a
    /// nonzero value as a resync trigger, not as a best-effort hint.
    pub fn lagged_frames(&self) -> u64 {
        self.lagged_frames.load(Ordering::Relaxed)
    }

    /// Borrow the shared drop counter for the background driver tasks.
    ///
    /// The driver increments the same counter [`Self::lagged_frames`] reports,
    /// so every drop source stays visible through one resync signal.
    pub(crate) fn drop_counter(&self) -> &Arc<AtomicU64> {
        &self.lagged_frames
    }
}

/// Consumable stream of connection events.
#[derive(Debug)]
pub struct ConnectionStream {
    pub(crate) rx: mpsc::Receiver<Event>,
}

impl ConnectionStream {
    /// Wrap an event receiver.
    pub fn new(rx: mpsc::Receiver<Event>) -> Self {
        Self { rx }
    }

    /// Receive the next event, or `None` once the driver has stopped.
    pub async fn next(&mut self) -> Option<Event> {
        self.rx.recv().await
    }
}

impl Stream for ConnectionStream {
    type Item = Event;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        Pin::new(&mut this.rx).poll_recv(cx)
    }
}

/// A running WebSocket connection with its handle and event stream.
pub struct Connection {
    pub(crate) handle: ConnectionHandle,
    pub(crate) stream: ConnectionStream,
}

impl Connection {
    #[expect(clippy::unused_async_trait_impl)]
    /// Connect and split the result into a handle and an event stream.
    pub async fn connect<H>(
        config: WsConfig,
        handler: H,
    ) -> TransportResult<(ConnectionHandle, ConnectionStream)>
    where
        H: ProtocolHandler,
    {
        let connection = Self::connect_stream(config, handler)?;
        Ok(connection.split())
    }

    /// Connect and keep the handle and stream together.
    pub fn connect_stream<H>(config: WsConfig, handler: H) -> TransportResult<Self>
    where
        H: ProtocolHandler,
    {
        config.validate().map_err(TransportError::config)?;

        let config = Arc::new(config);
        let (ctrl_tx, ctrl_rx) = mpsc::channel(config.command_channel_capacity);
        let (cmd_tx, cmd_rx) = mpsc::channel(config.command_channel_capacity);
        let (event_tx, event_rx) = mpsc::channel(config.event_channel_capacity);
        let pending = Arc::new(PendingRequestStore::new(Arc::clone(&config)));
        let subs = Arc::new(SubscriptionStore::new(Arc::clone(&config)));
        let ready = Arc::new(AtomicBool::new(false));

        let handle = ConnectionHandle {
            ctrl_tx,
            cmd_tx,
            pending: Arc::clone(&pending),
            subs: Arc::clone(&subs),
            ready: Arc::clone(&ready),
            config: Arc::clone(&config),
            lagged_frames: Arc::new(AtomicU64::new(0)),
        };
        let driver_drops = Arc::clone(&handle.lagged_frames);

        tokio::spawn(connection_driver(
            Arc::clone(&config),
            handler,
            ctrl_rx,
            cmd_rx,
            event_tx,
            pending,
            subs,
            ready,
            driver_drops,
        ));

        let stream = ConnectionStream::new(event_rx);

        Ok(Self { handle, stream })
    }

    /// Split the connection into its driving handle and event stream.
    pub fn split(self) -> (ConnectionHandle, ConnectionStream) {
        (self.handle, self.stream)
    }

    /// Borrow the connection handle.
    pub fn handle(&self) -> &ConnectionHandle {
        &self.handle
    }
}

impl Stream for Connection {
    type Item = Event;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        Pin::new(&mut this.stream).poll_next(cx)
    }
}

#[async_trait]
pub(crate) trait WsWriter: Send {
    async fn send_ws(&mut self, message: Message) -> TransportResult<()>;
}

#[async_trait]
impl WsWriter for WebSocketWrite {
    async fn send_ws(&mut self, message: Message) -> TransportResult<()> {
        self.send(message)
            .await
            .map_err(|e| TransportError::websocket(e.to_string()))
    }
}

pub(crate) async fn send_ws_message<W>(ws_write: &mut W, msg: &WsMessage) -> TransportResult<()>
where
    W: WsWriter,
{
    let message = match msg {
        WsMessage::Text(text) => {
            // Cold path (outbound control/request frames): re-encode the
            // shared buffer into hpx's UTF-8 message type.
            let text_str = std::str::from_utf8(text).map_err(|e| {
                TransportError::protocol_error(format!("Invalid UTF-8 in outbound text frame: {e}"))
            })?;
            Message::text(text_str)
        }
        WsMessage::Binary(data) => Message::binary(data.clone()),
    };

    ws_write.send_ws(message).await
}

pub(crate) fn message_to_text<H: ProtocolHandler>(handler: &H, msg: &Message) -> Option<String> {
    match msg {
        Message::Text(text) => Some(text.to_string()),
        Message::Binary(data) => handler.decode_binary(data).ok(),
        _ => None,
    }
}

pub(crate) async fn connect_websocket(config: &WsConfig) -> TransportResult<WebSocket> {
    let mut builder = Client::builder().connect_timeout(config.connect_timeout);

    // Resolve proxy: config > env vars (respecting NO_PROXY for the target host).
    // Env vars are re-read on every connection so proxy rotation is visible
    // without restarting the process; this runs once per connection.
    let proxy_url: Option<String> = match config.proxy_url.clone() {
        Some(url) => Some(url),
        None => resolve_env_proxy_url_for(&config.url),
    };

    // Configure proxy on hpx client (for HEAD redirect check)
    // AND pass to yawc (for WebSocket connection)
    let proxy = if let Some(proxy_url) = proxy_url.as_deref() {
        let p = crate::Proxy::all(proxy_url)
            .map_err(|e| TransportError::config(format!("Invalid proxy URL: {e}")))?;
        let pool = crate::proxy_pool::ProxyPool::with_strategy(
            vec![p.clone()],
            crate::proxy_pool::ProxyPoolStrategy::StickyFailover,
        )
        .map_err(|e| TransportError::config(format!("Proxy pool build failed: {e}")))?;
        builder = builder.proxy_pool(pool);
        Some(p)
    } else {
        None
    };

    let client = builder
        .build()
        .map_err(|e| TransportError::config(format!("Failed to build client: {e}")))?;

    let req = client.get(&config.url);
    let mut ws_req = WebSocketRequestBuilder::new(req).max_message_size(config.max_message_size);
    for (name, value) in &config.extra_headers {
        ws_req = ws_req.header(name.clone(), value.clone());
    }
    if let Some(p) = proxy {
        tracing::debug!("WS: setting proxy on WebSocketRequestBuilder");
        ws_req = ws_req.proxy(p);
    } else {
        tracing::debug!("WS: no proxy configured");
    }

    let resp = timeout(config.connect_timeout, ws_req.send())
        .await
        .map_err(|_| TransportError::timeout(config.connect_timeout))?
        .map_err(TransportError::Http)?;

    timeout(config.connect_timeout, resp.into_websocket())
        .await
        .map_err(|_| TransportError::timeout(config.connect_timeout))?
        .map_err(TransportError::Http)
}

/// Read the proxy URL from environment variables on every call.
///
/// Deliberately not cached: the process environment (or container proxy
/// rotation) may change between connections, and this function only runs at
/// connection-establishment time, so the per-call env read is negligible.
/// `NO_PROXY` matching for the target host happens in
/// [`resolve_env_proxy_url_for()`]; this helper only resolves the proxy itself.
pub(crate) fn resolve_env_proxy_url() -> Option<String> {
    std::env::var("https_proxy")
        .or_else(|_| std::env::var("HTTPS_PROXY"))
        .or_else(|_| std::env::var("http_proxy"))
        .or_else(|_| std::env::var("HTTP_PROXY"))
        .ok()
}

impl std::fmt::Debug for SubscriptionGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubscriptionGuard")
            .field("topic", &self.topic)
            .field("ready", &self.ready.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for ConnectionHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectionHandle")
            .field("ready", &self.ready.load(Ordering::Acquire))
            .field("pending", &self.pending.len())
            .field("subscriptions", &self.subs.len())
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("handle", &self.handle)
            .finish_non_exhaustive()
    }
}
