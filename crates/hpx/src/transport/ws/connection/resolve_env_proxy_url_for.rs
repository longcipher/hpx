use super::{
    Arc, AtomicBool, AtomicU64, BackoffConfig, Bytes, ConnectionEpoch, ControlCommand, DataCommand,
    Duration, Event, IncomingMessage, Instant, Message, MessageKind, Ordering, PendingRequestStore,
    ProtocolHandler, Stream, StreamExt, SubscriptionStore, TransportError, TransportResult,
    WebSocketRead, WebSocketWrite, WsConfig, WsMessage, WsWriter, connect_websocket,
    message_to_text, mpsc, resolve_env_proxy_url, send_ws_message, sleep, timeout,
};

/// Resolve a proxy URL from environment variables, honouring `NO_PROXY` for the
/// given target URL's host.
///
/// If the target host matches any entry in `NO_PROXY` (case-insensitive suffix
/// match, mirroring curl's behaviour), this returns `None` — i.e. the WebSocket
/// should connect directly without a proxy.
pub(crate) fn resolve_env_proxy_url_for(target_url: &str) -> Option<String> {
    let target_host_raw = target_url
        .strip_prefix("wss://")
        .or_else(|| target_url.strip_prefix("https://"))
        .or_else(|| target_url.strip_prefix("ws://"))
        .or_else(|| target_url.strip_prefix("http://"))
        .unwrap_or(target_url)
        .split('/')
        .next()
        .unwrap_or("");
    let target_host = target_host_raw.to_ascii_lowercase();

    // Check NO_PROXY (case-insensitive). Supports comma-separated entries,
    // each matched on a label boundary (e.g. "rise.trade" matches
    // "ws.testnet.rise.trade" but not "notrise.trade").
    if let Ok(no_proxy) = std::env::var("NO_PROXY").or_else(|_| std::env::var("no_proxy")) {
        for entry in no_proxy.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let entry = entry.trim_start_matches('.').to_ascii_lowercase();
            if entry.is_empty() {
                continue;
            }
            if target_host == entry || target_host.ends_with(format!(".{entry}").as_str()) {
                tracing::info!(
                    target_host = %target_host,
                    no_proxy_entry = %entry,
                    "WS: target host matches NO_PROXY entry, bypassing proxy"
                );
                return None;
            }
        }
    }

    resolve_env_proxy_url()
}

pub(crate) async fn establish_connection<H>(
    config: &WsConfig,
    handler: &H,
    subs: &SubscriptionStore,
    pending: &PendingRequestStore,
    event_tx: &mpsc::Sender<Event>,
    epoch: &mut ConnectionEpoch,
    ready: &AtomicBool,
) -> TransportResult<(WebSocketRead, WebSocketWrite)>
where
    H: ProtocolHandler,
{
    let ws = connect_websocket(config).await?;

    tracing::info!(url = %config.url, "establish_connection: WebSocket connected, splitting into read/write");

    let (mut ws_write, mut ws_read) = ws.split();

    tracing::info!(url = %config.url, "establish_connection: split complete, sending on_connect messages");

    for msg in handler.on_connect() {
        send_ws_message(&mut ws_write, &msg).await?;
    }

    // Frames arriving while the auth handshake is in flight are buffered and
    // replayed after `ready` instead of being discarded: slow-auth venues
    // would otherwise lose their first snapshot/update batch. Buffered frames
    // may also carry request/response correlation, so they are resolved
    // against the pending-request store first (a response that arrived during
    // the handshake must not be lost), then published by topic.
    let mut auth_buffered: Vec<String> = Vec::new();
    if config.auth_on_connect
        && let Some(auth_msg) = handler.build_auth_message()
    {
        send_ws_message(&mut ws_write, &auth_msg).await?;

        let timeout_duration = config.request_timeout;
        let start = Instant::now();

        loop {
            if start.elapsed() >= timeout_duration {
                return Err(TransportError::auth("Authentication timed out"));
            }

            let remaining = timeout_duration.saturating_sub(start.elapsed());
            match timeout(remaining, ws_read.next()).await {
                Ok(Some(Ok(msg))) => {
                    if let Some(text) = message_to_text(handler, &msg) {
                        if handler.is_auth_success(&text) {
                            break;
                        }
                        if handler.is_auth_failure(&text) {
                            return Err(TransportError::auth("Authentication failed"));
                        }
                        auth_buffered.push(text);
                    }
                }
                Ok(Some(Err(err))) => {
                    return Err(TransportError::websocket(err.to_string()));
                }
                Ok(None) => {
                    return Err(TransportError::connection_closed(None));
                }
                Err(_) => {
                    return Err(TransportError::auth("Authentication timed out"));
                }
            }
        }
    }

    // Set ready BEFORE subscribing topics so that any concurrent
    // subscribe_many() call will send DataCommand::Subscribe.
    epoch.0 += 1;
    ready.store(true, Ordering::Release);
    let connected_epoch = *epoch;
    let _ = event_tx
        .send(Event::Connected {
            epoch: connected_epoch,
        })
        .await;

    let topics = subs.get_all_topics();
    if !topics.is_empty() {
        let request_id = handler.generate_request_id();
        for msg in handler.build_subscribe_messages(&topics, request_id) {
            send_ws_message(&mut ws_write, &msg).await?;
        }
    }

    for text in auth_buffered {
        // Resolve request/response correlation before topic routing: a
        // response carries no topic but carries the pending request id, and
        // dropping it here would hang the caller until its timeout.
        if let Some(request_id) = handler.extract_request_id(&text)
            && pending.resolve(&request_id, Ok(text.clone()))
        {
            continue;
        }
        if let Some(topic) = handler.extract_topic(&text) {
            subs.publish(&topic, WsMessage::text(text));
        } else {
            tracing::debug!("auth-window frame matched no pending request or topic; dropping");
        }
    }

    Ok((ws_read, ws_write))
}

/// Wait out a reconnect backoff delay while honoring control commands.
///
/// Returns `true` when the driver should retry the connection (the delay
/// elapsed, or an explicit `Reconnect` request arrived and the remaining
/// delay is skipped). Returns `false` when the driver must shut down: either
/// an explicit `Close` or the control handle was dropped (`None`).
///
/// A `Reconnect` command must NOT terminate the driver — previously any
/// `recv()` completion (including `Reconnect`) ended the retry loop and
/// silently killed the connection.
pub(crate) async fn wait_reconnect_backoff(
    ctrl_rx: &mut mpsc::Receiver<ControlCommand>,
    delay: Duration,
) -> bool {
    tokio::select! {
        ctrl = ctrl_rx.recv() => match ctrl {
            // Control handle dropped: no one can drive this connection anymore.
            None => false,
            // Explicit shutdown via ConnectionHandle::close().
            Some(ControlCommand::Close) => false,
            // Reconnect request during backoff: skip the remaining delay and
            // retry immediately instead of tearing down the driver.
            Some(ControlCommand::Reconnect { reason }) => {
                tracing::info!(%reason, "connection_driver: reconnect requested during backoff, retrying immediately");
                true
            }
        },
        () = sleep(delay) => true,
    }
}

#[expect(clippy::too_many_arguments)]
pub(crate) async fn connection_driver<H>(
    config: Arc<WsConfig>,
    handler: H,
    mut ctrl_rx: mpsc::Receiver<ControlCommand>,
    mut cmd_rx: mpsc::Receiver<DataCommand>,
    event_tx: mpsc::Sender<Event>,
    pending: Arc<PendingRequestStore>,
    subs: Arc<SubscriptionStore>,
    ready: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
) -> TransportResult<()>
where
    H: ProtocolHandler,
{
    let mut attempt: u32 = 0;
    let mut epoch = ConnectionEpoch(0);
    let backoff_config = BackoffConfig {
        initial_delay: config.reconnect_initial_delay,
        max_delay: config.reconnect_max_delay,
        factor: config.reconnect_backoff_factor,
        jitter: config.reconnect_jitter,
    };
    let mut backoff = backoff_config.build();

    loop {
        let connection = establish_connection(
            &config, &handler, &subs, &pending, &event_tx, &mut epoch, &ready,
        )
        .await;
        let (ws_read, ws_write) = match connection {
            Ok(parts) => {
                attempt = 0;
                backoff = backoff_config.build();
                parts
            }
            Err(err) => {
                tracing::warn!(url = %config.url, error = %err, "connection_driver: establish_connection failed");
                ready.store(false, Ordering::Release);
                let reason = err.to_string();
                let _ = event_tx
                    .send(Event::Disconnected {
                        epoch,
                        reason: reason.clone(),
                    })
                    .await;
                pending.clear_with_error(&reason);

                if let Some(max) = config.reconnect_max_attempts
                    && attempt >= max
                {
                    return Err(err);
                }

                let delay = backoff.next().unwrap_or(config.reconnect_max_delay);
                attempt = attempt.saturating_add(1);
                tracing::warn!(url = %config.url, attempt, delay = ?delay, "connection_driver: will retry after delay");
                if !wait_reconnect_backoff(&mut ctrl_rx, delay).await {
                    return Ok(());
                }
                continue;
            }
        };

        let ws_read =
            ws_read.map(|result| result.map_err(|err| TransportError::websocket(err.to_string())));

        tracing::info!(url = %config.url, "connection_driver: calling connection_task");
        match connection_task(
            &config,
            &handler,
            &mut ctrl_rx,
            &mut cmd_rx,
            &event_tx,
            &pending,
            &subs,
            &ready,
            &dropped,
            ws_read,
            ws_write,
        )
        .await
        {
            Ok(()) => {
                tracing::info!(url = %config.url, "connection_driver: connection_task returned Ok");
                return Ok(());
            }
            Err(err) => {
                tracing::warn!(url = %config.url, error = %err, "connection_driver: connection_task returned Err");
                ready.store(false, Ordering::Release);
                let reason = err.to_string();
                let _ = event_tx
                    .send(Event::Disconnected {
                        epoch,
                        reason: reason.clone(),
                    })
                    .await;
                pending.clear_with_error(&reason);

                if let Some(max) = config.reconnect_max_attempts
                    && attempt >= max
                {
                    return Err(err);
                }

                let delay = backoff.next().unwrap_or(config.reconnect_max_delay);
                attempt = attempt.saturating_add(1);
                if !wait_reconnect_backoff(&mut ctrl_rx, delay).await {
                    return Ok(());
                }
            }
        }
    }
}

#[expect(clippy::too_many_arguments)]
pub(crate) async fn connection_task<H, R, W>(
    config: &WsConfig,
    handler: &H,
    ctrl_rx: &mut mpsc::Receiver<ControlCommand>,
    cmd_rx: &mut mpsc::Receiver<DataCommand>,
    event_tx: &mpsc::Sender<Event>,
    pending: &PendingRequestStore,
    subs: &SubscriptionStore,
    ready: &AtomicBool,
    dropped: &Arc<AtomicU64>,
    mut ws_read: R,
    mut ws_write: W,
) -> TransportResult<()>
where
    H: ProtocolHandler,
    R: Stream<Item = TransportResult<Message>> + Unpin,
    W: WsWriter,
{
    let mut ping_interval = tokio::time::interval(config.ping_interval);
    let mut cleanup_interval = tokio::time::interval(config.pending_cleanup_interval);
    let mut last_activity = Instant::now();
    let mut awaiting_pong = false;
    let mut iter_count: u64 = 0;
    let url_tag: String = config.url.rsplit('/').next().unwrap_or("").to_string();

    loop {
        iter_count += 1;
        tracing::debug!(iter = iter_count, url = %url_tag, "connection_task: select! iteration start");
        tokio::select! {
            biased;
            ctrl = ctrl_rx.recv() => {
                tracing::debug!(iter = iter_count, url = %url_tag, ctrl = ?ctrl, "connection_task: selected ctrl branch");
                match ctrl {
                    Some(ControlCommand::Close) => {
                        // Graceful shutdown via ConnectionHandle::close() — the
                        // expected teardown path, not an anomaly.
                        tracing::debug!(iter = iter_count, url = %url_tag, "connection_task: closing due to ControlCommand::Close");
                        ready.store(false, Ordering::Release);
                        return Ok(());
                    }
                    Some(ControlCommand::Reconnect { reason }) => {
                        tracing::warn!(iter = iter_count, url = %url_tag, reason = %reason, "connection_task: reconnecting due to ControlCommand::Reconnect");
                        ready.store(false, Ordering::Release);
                        return Err(TransportError::websocket(reason));
                    }
                    None => {
                        tracing::info!(iter = iter_count, url = %url_tag, "connection_task: ctrl_rx closed (None)");
                        ready.store(false, Ordering::Release);
                        return Ok(());
                    }
                }
            }
            cmd = cmd_rx.recv() => {
                tracing::debug!(iter = iter_count, url = %url_tag, "connection_task: selected cmd branch");
                match cmd {
                    Some(DataCommand::Subscribe { topics }) => {
                        tracing::debug!(
                            topic_count = topics.len(),
                            topics = ?topics.iter().map(|t| t.as_str().to_string()).collect::<Vec<_>>(),
                            "connection_task: received DataCommand::Subscribe"
                        );
                        let request_id = handler.generate_request_id();
                        let messages = handler.build_subscribe_messages(&topics, request_id);
                        tracing::debug!(message_count = messages.len(), "connection_task: built subscribe messages");
                        for msg in messages {
                            if let Some(text) = msg.as_text() {
                                tracing::debug!(payload = %text, "connection_task: sending subscribe message to WS");
                            }
                            if let Err(err) = send_ws_message(&mut ws_write, &msg).await {
                                tracing::error!(error = %err, "connection_task: failed to send subscribe message");
                                ready.store(false, Ordering::Release);
                                return Err(TransportError::websocket(format!(
                                    "Failed to send subscribe command: {err}"
                                )));
                            }
                            tracing::debug!("connection_task: subscribe message sent successfully");
                        }
                    }
                    Some(DataCommand::Unsubscribe { topics }) => {
                        let request_id = handler.generate_request_id();
                        for msg in handler.build_unsubscribe_messages(&topics, request_id) {
                            if let Err(err) = send_ws_message(&mut ws_write, &msg).await {
                                ready.store(false, Ordering::Release);
                                return Err(TransportError::websocket(format!(
                                    "Failed to send unsubscribe command: {err}"
                                )));
                            }
                        }
                    }
                    Some(DataCommand::Send { message }) => {
                        if let Some(text) = message.as_text() {
                            tracing::debug!(payload = %text, "connection_task: sending DataCommand::Send");
                        }
                        if let Err(err) = send_ws_message(&mut ws_write, &message).await {
                            ready.store(false, Ordering::Release);
                            return Err(TransportError::websocket(format!(
                                "Failed to send message command: {err}"
                            )));
                        }
                    }
                    Some(DataCommand::Request { message, request_id }) => {
                        let message = handler.inject_request_id(message, &request_id);
                        if let Err(err) = send_ws_message(&mut ws_write, &message).await {
                            ready.store(false, Ordering::Release);
                            pending.resolve(&request_id, Err(TransportError::websocket(err.to_string())));
                            return Err(TransportError::websocket(format!(
                                "Failed to send request command: {err}"
                            )));
                        }
                    }
                    None => {
                        ready.store(false, Ordering::Release);
                        return Ok(());
                    }
                }
            }
            msg = ws_read.next() => {
                tracing::debug!(iter = iter_count, url = %url_tag, "connection_task: selected ws_read branch");
                match msg {
                    Some(Ok(msg)) => {
                        // Any received frame counts as activity for idle
                        // detection, but only a Pong clears a pending ping:
                        // data frames must not mask a broken send path
                        // (half-open connection).
                        last_activity = Instant::now();

                        // Enforce max_message_size.
                        let msg_size = match &msg {
                            Message::Text(t) => t.len(),
                            Message::Binary(b) => b.len(),
                            _ => 0,
                        };
                        if config.max_message_size > 0 && msg_size > config.max_message_size {
                            // An oversized frame corrupts stream state exactly like a
                            // lagged gap: count it through the shared drop counter
                            // so callers observe one resync signal. When desync
                            // handling is enabled, force a reconnect (fresh venue
                            // snapshots) instead of silently continuing with a hole
                            // in the feed.
                            dropped.fetch_add(1, Ordering::Relaxed);
                            #[cfg(feature = "transport-metrics")]
                            crate::transport::metrics::record_dropped_events(1);
                            if config.treat_lagged_as_stream_desync {
                                ready.store(false, Ordering::Release);
                                return Err(TransportError::websocket(format!(
                                    "oversized frame ({msg_size} bytes) dropped; resync required"
                                )));
                            }
                            tracing::warn!(
                                size = msg_size,
                                max = config.max_message_size,
                                dropped = dropped.load(Ordering::Relaxed),
                                "Dropping oversized WebSocket message"
                            );
                            continue;
                        }

                        match &msg {
                            Message::Pong(_) => {
                                awaiting_pong = false;
                                continue;
                            }
                            Message::Ping(data) => {
                                // Respond to the server's WebSocket-level ping. A
                                // failed/queued pong is what surfaces upstream as
                                // the venue's `ping check expired` (1003) close —
                                // log it (debug, not warn) so a pong stall is
                                // diagnosable instead of silently dropped.
                                if let Err(err) = ws_write.send_ws(Message::Pong(data.clone())).await
                                {
                                    tracing::debug!(
                                        iter = iter_count,
                                        url = %url_tag,
                                        error = %err,
                                        "connection_task: failed to send pong"
                                    );
                                }
                                continue;
                            }
                            Message::Close(reason) => {
                                tracing::warn!(
                                    iter = iter_count,
                                    url = %url_tag,
                                    reason = ?reason,
                                    "connection_task: received Close frame from server"
                                );
                                ready.store(false, Ordering::Release);
                                return Err(TransportError::connection_closed(None));
                            }
                            _ => {}
                        }

                        // Decode the frame payload into an owned `Bytes`
                        // handle. `Bytes::from` moves the underlying allocation
                        // (zero-copy): the hot Update publish and downstream
                        // consumers only bump the refcount, so no payload copy
                        // happens on the hot path.
                        let text: Bytes = match msg {
                            Message::Text(text) => Bytes::from(text),
                            Message::Binary(data) => match handler.decode_binary(&data) {
                                Ok(text) => Bytes::from(text),
                                Err(err) => {
                                    tracing::warn!(error = %err, "binary frame decode failed");
                                    continue;
                                }
                            },
                            _ => continue,
                        };

                        // Validated &str borrow of the payload for protocol
                        // classification — no allocation. Invalid UTF-8 is NOT
                        // coerced to `""`: that would misroute hostile bytes
                        // through `route_message("")` as a silent inert
                        // Unknown. Emit the raw bytes as Unknown with a warn
                        // plus drop count so callers see the gap and resync.
                        let text_str: &str = match std::str::from_utf8(&text) {
                            Ok(valid) => valid,
                            Err(err) => {
                                dropped.fetch_add(1, Ordering::Relaxed);
                                #[cfg(feature = "transport-metrics")]
                                crate::transport::metrics::record_dropped_events(1);
                                tracing::warn!(
                                    error = %err,
                                    len = text.len(),
                                    dropped = dropped.load(Ordering::Relaxed),
                                    "invalid UTF-8 in WebSocket frame; emitting raw bytes as Unknown"
                                );
                                let incoming = IncomingMessage {
                                    raw: WsMessage::Text(text.clone()),
                                    text: Some(String::from_utf8_lossy(&text).into_owned()),
                                    kind: MessageKind::Unknown,
                                    topic: None,
                                };
                                if let Err(send_err) = event_tx.try_send(Event::Message(incoming)) {
                                    dropped.fetch_add(1, Ordering::Relaxed);
                                    #[cfg(feature = "transport-metrics")]
                                    crate::transport::metrics::record_dropped_events(1);
                                    tracing::warn!(
                                        error = %send_err,
                                        dropped = dropped.load(Ordering::Relaxed),
                                        "Dropping event message due to backpressure; nonzero drops require a resync"
                                    );
                                }
                                continue;
                            }
                        };

                        tracing::debug!(
                            text_preview = %&text_str[..text_str.len().min(300)],
                            text_len = text.len(),
                            "connection_task: received WS message"
                        );

                        // One-pass protocol classification: handlers that can
                        // decode once (GenericJson) fill the route from a single
                        // parse instead of re-decoding per field.
                        let route = handler.route_message(text_str);

                        if route.is_server_ping {
                            tracing::debug!("connection_task: server ping received, sending pong");
                            if let Some(pong) = handler.build_pong(text_str.as_bytes()) {
                                let _ = send_ws_message(&mut ws_write, &pong).await;
                            }
                            continue;
                        }

                        if route.is_pong_response {
                            tracing::debug!("connection_task: pong response received");
                            // App-level pong answers our ping: clear the
                            // pending flag exactly like a WS-level Pong.
                            // Missing this killed every app-ping connection
                            // (~35s after its last data frame) even though
                            // the server answered every ping — the observed
                            // chronic "Pong timeout" storm on quiet private
                            // streams (Bitget text "ping"/"pong").
                            awaiting_pong = false;
                            continue;
                        }

                        if route.should_reconnect {
                            ready.store(false, Ordering::Release);
                            return Err(TransportError::websocket("Server requested reconnect"));
                        }

                        let kind = route.kind;
                        tracing::debug!(kind = ?kind, "connection_task: classified message");
                        match kind {
                            MessageKind::Response => {
                                if let Some(request_id) = route.request_id {
                                    // Response path is cold (request/response
                                    // frames are rare): materialize an owned
                                    // String for the pending-request store.
                                    let response = String::from_utf8_lossy(&text).into_owned();
                                    pending.resolve(&request_id, Ok(response));
                                }
                            }
                            MessageKind::Update => {
                                if let Some(topic) = route.topic {
                                    tracing::debug!(
                                        topic = %topic.as_str(),
                                        "connection_task: publishing Update to subscribers"
                                    );
                                    // Zero-copy move: subscribers clone the
                                    // Bytes handle, not the payload.
                                    subs.publish(&topic, WsMessage::Text(text));
                                } else {
                                    tracing::warn!("connection_task: Update has no topic, dropping");
                                }
                            }
                            MessageKind::System | MessageKind::Control | MessageKind::Unknown => {
                                let topic = route.topic;
                                // Rare non-data path: the clone below is a
                                // refcount bump on `Bytes`, not a payload copy.
                                let incoming = IncomingMessage {
                                    raw: WsMessage::Text(text.clone()),
                                    text: Some(String::from_utf8_lossy(&text).into_owned()),
                                    kind,
                                    topic,
                                };
                                if let Err(err) = event_tx.try_send(Event::Message(incoming)) {
                                    // The consumer is behind: count the drop through
                                    // the shared counter and warn with the running
                                    // total. Callers MUST treat a nonzero total as
                                    // a resync trigger, not as a best-effort hint.
                                    dropped.fetch_add(1, Ordering::Relaxed);
                                    #[cfg(feature = "transport-metrics")]
                                    crate::transport::metrics::record_dropped_events(1);
                                    tracing::warn!(
                                        error = %err,
                                        dropped = dropped.load(Ordering::Relaxed),
                                        "Dropping event message due to backpressure; nonzero drops require a resync"
                                    );
                                }
                            }
                        }
                    }
                    Some(Err(err)) => {
                        ready.store(false, Ordering::Release);
                        tracing::warn!(error = %err, "WebSocket read error");
                        return Err(err);
                    }
                    None => {
                        tracing::warn!(
                            iter = iter_count,
                            url = %url_tag,
                            "connection_task: ws_read stream ended (None) — server closed connection without Close frame"
                        );
                        ready.store(false, Ordering::Release);
                        return Err(TransportError::connection_closed(None));
                    }
                }
            }
            _ = ping_interval.tick() => {
                tracing::debug!(iter = iter_count, url = %url_tag, awaiting_pong, "connection_task: selected ping_interval branch");
                // Check pong timeout before sending next ping.
                // If we've been waiting for a pong since the last tick and the
                // elapsed time exceeds pong_timeout, the connection is dead.
                if awaiting_pong && last_activity.elapsed() > config.pong_timeout {
                    tracing::warn!(
                        url = %url_tag,
                        elapsed = ?last_activity.elapsed(),
                        timeout = ?config.pong_timeout,
                        "Pong timeout — no response from server"
                    );
                    ready.store(false, Ordering::Release);
                    return Err(TransportError::connection_closed(Some("Pong timeout".to_string())));
                }

                if config.use_websocket_ping {
                    tracing::debug!(iter = iter_count, url = %url_tag, "connection_task: sending WebSocket-level ping");
                    if let Err(err) = ws_write.send_ws(Message::Ping(Bytes::new())).await {
                        ready.store(false, Ordering::Release);
                        return Err(TransportError::connection_closed(Some(format!(
                            "ping send failed: {err}"
                        ))));
                    }
                    tracing::debug!(iter = iter_count, url = %url_tag, "connection_task: WebSocket-level ping sent");
                    awaiting_pong = true;
                } else if let Some(ping) = handler.build_ping() {
                    tracing::debug!(iter = iter_count, url = %url_tag, "connection_task: sending app-level ping");
                    if let Err(err) = send_ws_message(&mut ws_write, &ping).await {
                        ready.store(false, Ordering::Release);
                        return Err(TransportError::connection_closed(Some(format!(
                            "app ping send failed: {err}"
                        ))));
                    }
                    tracing::debug!(iter = iter_count, url = %url_tag, "connection_task: app-level ping sent");
                    awaiting_pong = true;
                }
            }
            _ = cleanup_interval.tick() => {
                tracing::debug!(iter = iter_count, url = %url_tag, "connection_task: selected cleanup_interval branch");
                pending.cleanup_stale_with_notify();
            }
        }
    }
}
