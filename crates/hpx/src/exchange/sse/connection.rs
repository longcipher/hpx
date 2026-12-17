//! SSE connection driver implementation.
//!
//! Provides [`SseConnection`], [`SseHandle`], and [`SseStream`] for managing
//! SSE connections with auto-reconnection, protocol handler classification, and
//! optional authentication.

use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use futures_util::{Stream, StreamExt};
use tokio::{sync::mpsc, task::JoinHandle};

// Channel endpoints: hotpath wrappers when profiling, plain tokio otherwise,
// so `SseHandle`/`SseStream` keep their public API either way.
#[cfg(feature = "hotpath")]
type InstrumentedTx<T> = hotpath::wrap::tokio::sync::mpsc::Sender<T>;
#[cfg(not(feature = "hotpath"))]
type InstrumentedTx<T> = mpsc::Sender<T>;
#[cfg(feature = "hotpath")]
type InstrumentedRx<T> = hotpath::wrap::tokio::sync::mpsc::Receiver<T>;
#[cfg(not(feature = "hotpath"))]
type InstrumentedRx<T> = mpsc::Receiver<T>;

use super::{config::SseConfig, protocol::SseProtocolHandler, types::SseEvent};
use crate::{
    exchange::auth::{Authentication, SigningContext},
    transport::error::{TransportError, TransportResult},
};

// ---------------------------------------------------------------------------
// Connection state
// ---------------------------------------------------------------------------

/// SSE connection state machine states.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SseConnectionState {
    /// Not connected.
    Disconnected,
    /// Attempting to establish a connection.
    Connecting,
    /// Actively receiving events.
    Connected,
    /// Reconnecting after a disconnect.
    Reconnecting {
        /// Current reconnection attempt number.
        attempt: u32,
    },
    /// Fully closed — will not reconnect.
    Closed,
}

impl SseConnectionState {
    /// Returns `true` if the connection is actively streaming.
    pub fn is_connected(&self) -> bool {
        matches!(self, Self::Connected)
    }

    /// Returns `true` if the connection is in a terminal state.
    pub fn is_closed(&self) -> bool {
        matches!(self, Self::Closed)
    }
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// Control commands sent from [`SseHandle`] to the background task.
#[derive(Debug)]
pub enum SseCommand {
    /// Gracefully close the connection.
    Close,
    /// Request a reconnection with an explanatory reason.
    Reconnect {
        /// Human-readable reason for the reconnection request.
        reason: String,
    },
}

// ---------------------------------------------------------------------------
// Public API: SseConnection
// ---------------------------------------------------------------------------

/// Entry point for SSE connections.
///
/// Call [`connect()`](SseConnection::connect) to establish a connection and
/// then [`split()`](SseConnection::split) to obtain a [`SseHandle`]
/// (for control) and [`SseStream`] (for events).
#[derive(Debug)]
pub struct SseConnection {
    handle: SseHandle,
    stream: SseStream,
}

impl SseConnection {
    /// Establish an SSE connection with the given configuration and handler.
    ///
    /// Spawns a background task that manages the HTTP connection, parses events
    /// via the inlined SSE parser, and forwards them to the [`SseStream`].
    ///
    /// # Errors
    ///
    /// Returns an error if configuration validation fails.
    #[expect(
        clippy::unused_async_trait_impl,
        reason = "public async constructor: callers await the result, so the signature stays async"
    )]
    pub async fn connect<H: SseProtocolHandler>(
        config: SseConfig,
        handler: H,
    ) -> TransportResult<Self> {
        Self::connect_inner(config, handler, None)
    }

    /// Establish an SSE connection with authentication.
    ///
    /// Same as [`connect()`](SseConnection::connect), but signs every HTTP
    /// request (including reconnections) using the given [`Authentication`]
    /// implementation.
    ///
    /// # Errors
    ///
    /// Returns an error if configuration validation fails.
    #[expect(
        clippy::unused_async_trait_impl,
        reason = "public async constructor: callers await the result, so the signature stays async"
    )]
    pub async fn connect_with_auth<H: SseProtocolHandler>(
        config: SseConfig,
        handler: H,
        auth: Box<dyn Authentication>,
    ) -> TransportResult<Self> {
        Self::connect_inner(config, handler, Some(auth))
    }

    /// Internal constructor shared between `connect` and `connect_with_auth`.
    fn connect_inner<H: SseProtocolHandler>(
        config: SseConfig,
        handler: H,
        auth: Option<Box<dyn Authentication>>,
    ) -> TransportResult<Self> {
        config.validate()?;

        let config = Arc::new(config);
        #[cfg(feature = "hotpath")]
        let (cmd_tx, cmd_rx) = hotpath::channel!(
            mpsc::channel(config.command_channel_capacity),
            label = concat!("sse-", "command")
        );
        #[cfg(not(feature = "hotpath"))]
        let (cmd_tx, cmd_rx) = mpsc::channel(config.command_channel_capacity);
        #[cfg(feature = "hotpath")]
        let (event_tx, event_rx) = hotpath::channel!(
            mpsc::channel(config.event_channel_capacity),
            label = concat!("sse-", "event")
        );
        #[cfg(not(feature = "hotpath"))]
        let (event_tx, event_rx) = mpsc::channel(config.event_channel_capacity);

        let driver_task = tokio::spawn(sse_connection_driver(
            Arc::clone(&config),
            handler,
            auth,
            cmd_rx,
            event_tx,
        ));

        let handle = SseHandle {
            cmd_tx,
            task: Arc::new(driver_task),
        };
        let stream = SseStream { rx: event_rx };

        Ok(Self { handle, stream })
    }

    /// Split the connection into a control handle and event stream.
    pub fn split(self) -> (SseHandle, SseStream) {
        (self.handle, self.stream)
    }

    /// Get a reference to the control handle.
    pub fn handle(&self) -> &SseHandle {
        &self.handle
    }
}

impl Stream for SseConnection {
    type Item = SseEvent;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        Pin::new(&mut this.stream).poll_next(cx)
    }
}

// ---------------------------------------------------------------------------
// SseHandle
// ---------------------------------------------------------------------------

/// Clone-able handle for controlling a running SSE connection.
///
/// Holds the background driver task so [`SseHandle::close`] can abort it
/// directly instead of relying on the driver observing the close command —
/// the same pattern as `WsClient::close`. Aborting a completed task is a
/// no-op, so `close()` stays idempotent and safe to call from any clone.
#[derive(Clone, Debug)]
pub struct SseHandle {
    cmd_tx: InstrumentedTx<SseCommand>,
    task: Arc<JoinHandle<()>>,
}

impl SseHandle {
    /// Request a graceful close.
    ///
    /// Sends `Close` to the background task and aborts the driver task, so
    /// `close()` does not hang when the driver is stuck in a reconnect
    /// backoff. Idempotent: safe to call multiple times and from any clone.
    ///
    /// # Errors
    ///
    /// Returns an error if the background task has already shut down.
    pub async fn close(&self) -> TransportResult<()> {
        let result = self.cmd_tx.send(SseCommand::Close).await.map_err(|_| {
            TransportError::connection_closed(Some("SSE background task shut down".to_string()))
        });
        self.task.abort();
        result
    }

    /// Request a reconnection.
    ///
    /// # Errors
    ///
    /// Returns an error if the background task has already shut down.
    pub async fn reconnect(&self, reason: &str) -> TransportResult<()> {
        self.cmd_tx
            .send(SseCommand::Reconnect {
                reason: reason.to_string(),
            })
            .await
            .map_err(|_| {
                TransportError::connection_closed(Some("SSE background task shut down".to_string()))
            })
    }

    /// Check whether the background task is still running.
    pub fn is_connected(&self) -> bool {
        !self.cmd_tx.is_closed()
    }
}

// ---------------------------------------------------------------------------
// SseStream
// ---------------------------------------------------------------------------

/// Stream of [`SseEvent`]s from an SSE connection.
///
/// Implements [`Stream`] for use with `StreamExt` combinators.
#[derive(Debug)]
pub struct SseStream {
    rx: InstrumentedRx<SseEvent>,
}

impl SseStream {
    /// Receive the next SSE event, blocking until one is available.
    pub async fn next_event(&mut self) -> Option<SseEvent> {
        self.rx.recv().await
    }
}

impl Stream for SseStream {
    type Item = SseEvent;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        Pin::new(&mut this.rx).poll_recv(cx)
    }
}

// ---------------------------------------------------------------------------
// Internal: build an hpx EventSource from SseConfig
// ---------------------------------------------------------------------------

/// Build a `hpx::sse::EventSource` from `SseConfig`, with optional
/// authentication pre-applied to the HTTP request.
///
/// Authentication is applied once when building the `EventSource`; the
/// same request (including auth headers/query params) is reused for all
/// automatic reconnections performed by hpx.
async fn build_event_source(
    config: &SseConfig,
    auth: Option<&dyn Authentication>,
) -> TransportResult<crate::sse::EventSource> {
    use crate::sse::RequestBuilderSseExt;

    let mut request_url = config.url.clone();
    // Reuse the caller's hardened client when provided; otherwise build a
    // minimal one with the same keepalive profile. This keeps SSE and REST on
    // one connection policy when `SseConfig::client` is set.
    let client = match &config.client {
        Some(client) => client.clone(),
        None => crate::Client::builder()
            .connect_timeout(config.connect_timeout)
            .tcp_keepalive(std::time::Duration::from_secs(5))
            .tcp_keepalive_interval(std::time::Duration::from_secs(5))
            .tcp_keepalive_retries(3u32)
            .build()
            .map_err(|e| TransportError::config(format!("Failed to build HTTP client: {e}")))?,
    };

    let mut headers = config.headers.clone();
    headers.insert(
        http::header::ACCEPT,
        http::HeaderValue::from_static("text/event-stream"),
    );
    headers.insert(
        http::header::CACHE_CONTROL,
        http::HeaderValue::from_static("no-cache"),
    );

    // Apply authentication if configured.
    if config.auth_on_connect
        && let Some(a) = auth
    {
        let path = url_path(&config.url);
        let body = config.body.as_deref();
        let mut signing_context =
            SigningContext::rest_request(&config.method, &path, &mut headers, body);
        if let Some(qs) = a.sign_with_context(&mut signing_context).await?.query {
            append_query_string(&mut request_url, &qs);
            tracing::debug!(query_string = %qs, "Applied auth query string to SSE URL");
        }
    }

    // Build request.
    let mut req = match config.method {
        http::Method::POST => client.post(&request_url),
        _ => client.get(&request_url),
    };
    req = req.headers(headers);

    if let Some(body) = &config.body {
        req = req.body(body.clone());
    }

    // Convert SseConfig reconnect settings to hpx SseRetryConfig.
    // `crate::sse::SseRetryConfig::max_retries` is a plain `u32` (no `Option`),
    // so `None` (infinite — the WS driver only caps when
    // `reconnect_max_attempts` is `Some`) maps to `u32::MAX`.
    let retry_cfg = crate::sse::SseRetryConfig {
        max_retries: config.reconnect_max_attempts.unwrap_or(u32::MAX),
        max_backoff_ms: config.reconnect_max_delay.as_millis() as u32,
        min_sleep_ms: config.reconnect_initial_delay.as_millis() as u32,
        backoff_multiplier: config.reconnect_backoff_factor as f32,
        jitter: config.reconnect_jitter > 0.0,
    };

    let builder = req.into_event_source_builder().retry_config(retry_cfg);

    Ok(builder.build())
}

/// Extract the signer-visible path+query from a URL string.
///
/// Kept local because `RestClient::append_raw_query` /
/// `build_absolute_url_and_signing_path` (`exchange.rs:330-432`) are private
/// to `exchange.rs`; this mirrors their absolute-URL behavior for the
/// sign-only path extraction used here.
///
/// Unlike naive `://`-splitting, a host-only URL with a query
/// (`http://host?query`) keeps its query (`/?query`) instead of collapsing
/// to `/`, which silently dropped the query from the signed path.
fn url_path(url: &str) -> String {
    let after_scheme = match url.find("://") {
        Some(i) => &url[i + 3..],
        None => url,
    };
    match after_scheme.find('/') {
        Some(idx) => strip_fragment(&after_scheme[idx..]).to_string(),
        None => match after_scheme.find('?') {
            Some(q) => format!("/{}", strip_fragment(&after_scheme[q..])),
            None => "/".to_string(),
        },
    }
}

/// Strip a trailing `#fragment`, which is never sent on the wire and must
/// not enter the signed path.
fn strip_fragment(s: &str) -> &str {
    match s.find('#') {
        Some(end) => &s[..end],
        None => s,
    }
}

/// Append an already-encoded query string with a raw `?`/`&` join.
///
/// Byte-identical to `RestClient::append_raw_query` (`exchange.rs:330-341`);
/// duplicated here only because that helper is private to `exchange.rs` —
/// keep the two in sync.
fn append_query_string(url: &mut String, query: &str) {
    let query = query.trim_start_matches('?');
    if query.is_empty() {
        return;
    }

    if url.contains('?') {
        url.push('&');
    } else {
        url.push('?');
    }
    url.push_str(query);
}

// ---------------------------------------------------------------------------
// Internal: background driver
// ---------------------------------------------------------------------------

/// The long-lived background task that drives the SSE connection.
///
/// Creates a `hpx::sse::EventSource` (which handles automatic reconnection
/// internally via `SseRetryConfig`), then enters a `tokio::select!` loop
/// to forward events through the mpsc channel and react to commands from
/// the `SseHandle`.
async fn sse_connection_driver<H: SseProtocolHandler>(
    config: Arc<SseConfig>,
    handler: H,
    auth: Option<Box<dyn Authentication>>,
    mut cmd_rx: InstrumentedRx<SseCommand>,
    event_tx: InstrumentedTx<SseEvent>,
) {
    tracing::info!(url = %config.url, "SSE connecting via EventSource");
    let mut event_source = match build_event_source(&config, auth.as_deref()).await {
        Ok(es) => {
            tracing::info!(url = %config.url, "SSE EventSource built");
            es
        }
        Err(err) => {
            tracing::error!(url = %config.url, error = %err, "SSE EventSource build failed");
            return;
        }
    };

    let mut is_open = false;
    let mut dropped_events: u64 = 0;

    loop {
        tokio::select! {
            biased;

            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(SseCommand::Close) | None => {
                        tracing::info!("SSE connection closing (requested)");
                        event_source.close();
                        if is_open {
                            handler.on_disconnect();
                        }
                        return;
                    }
                    Some(SseCommand::Reconnect { reason }) => {
                        tracing::warn!(reason = %reason, "SSE force reconnect requested");
                        if is_open {
                            handler.on_disconnect();
                            is_open = false;
                        }
                        event_source.force_reconnect();
                        tracing::info!("SSE EventSource force_reconnect called");
                    }
                }
            }

            item = event_source.next() => {
                match item {
                    Some(Ok(crate::sse::SseEvent::Open)) => {
                        tracing::info!("SSE EventSource connection opened");
                        handler.on_connect();
                        is_open = true;
                    }
                    Some(Ok(crate::sse::SseEvent::Message(msg))) => {
                        let kind = handler.classify_event(&msg);
                        tracing::debug!(
                            event_type = %msg.event,
                            kind = %kind,
                            "SSE event received",
                        );

                        let sse_event = SseEvent::new(msg, kind);
                        match event_tx.try_send(sse_event) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                // Slow consumer: drop the newest event instead
                                // of blocking the driver (which would stall
                                // Close/Reconnect handling). Same policy as
                                // the WS driver
                                // (`websocket/connection.rs:1223-1225`).
                                dropped_events = dropped_events.saturating_add(1);
                                tracing::warn!(
                                    dropped = dropped_events,
                                    "SSE event channel full; dropping event due to backpressure"
                                );
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                // Consumer dropped — shut down.
                                tracing::info!("SSE consumer dropped, shutting down");
                                if is_open {
                                    handler.on_disconnect();
                                }
                                event_source.close();
                                return;
                            }
                        }
                    }
                    Some(Ok(crate::sse::SseEvent::Error(err))) => {
                        tracing::warn!(error = %err, "SSE EventSource transient error (will auto-reconnect)");
                        if is_open {
                            handler.on_disconnect();
                            is_open = false;
                        }

                        // Check if handler wants to stop retrying.
                        let transport_err = match &err {
                            crate::sse::SseErrorEvent::Eof => TransportError::sse_stream_ended(),
                            _ => TransportError::sse_parse(err.to_string()),
                        };
                        if !handler.should_retry(&transport_err) {
                            tracing::warn!("Handler says no retry after error — closing");
                            event_source.close();
                            return;
                        }
                        // EventSource handles retry/reconnect automatically.
                    }
                    Some(Err(fatal_err)) => {
                        tracing::error!(error = %fatal_err, "SSE EventSource fatal error");
                        if is_open {
                            handler.on_disconnect();
                        }
                        return;
                    }
                    None => {
                        // EventSource closed (via close()).
                        tracing::info!("SSE EventSource closed");
                        if is_open {
                            handler.on_disconnect();
                        }
                        return;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------
    // url_path
    // -----------------------------------------------------------------

    /// Signers (HMAC over the canonical path, exchange IP allowlists, Cloudflare
    /// rules, ...) all key off a path that *starts with* `/`. A bare authority
    /// (`https://host`, the empty string) must therefore normalise to `/`, not
    /// to `""` or to the full URL.
    #[test]
    fn test_url_path_without_path_is_root() {
        assert_eq!(url_path("https://host"), "/");
        assert_eq!(url_path("https://host/"), "/");
        // A scheme with an empty authority still has to yield a rooted path.
        assert_eq!(url_path("https://"), "/");
        // Absolute URL with no path component at all.
        assert_eq!(url_path(""), "/");
    }

    /// A URL that already carries no scheme is still expected to yield a rooted
    /// path: `SseConfig` only requires a parseable URL, and hosts are sometimes
    /// configured without one.
    #[test]
    fn test_url_path_handles_scheme_less_input() {
        assert_eq!(url_path("host/path"), "/path");
        assert_eq!(url_path("host:8080/path"), "/path");
        // No scheme and no slash: there is nothing after the authority.
        assert_eq!(url_path("host"), "/");
    }

    /// Ordinary absolute URLs: everything from the first `/` after the
    /// authority is the signer-visible path (minus any fragment).
    #[test]
    fn test_url_path_with_scheme_and_path() {
        assert_eq!(url_path("https://host/path"), "/path");
        assert_eq!(url_path("https://host/stream/v1/depth"), "/stream/v1/depth");
        assert_eq!(url_path("http://host:8080/p"), "/p");
        assert_eq!(url_path("https://host/path?key=value"), "/path?key=value");
        // Scheme casing and host casing are irrelevant to path extraction.
        assert_eq!(url_path("HTTPS://HOST/P"), "/P");
    }

    /// Regression test for the original bug: `url_path("http://host?query")`
    /// used to collapse to `"/"`, silently dropping the query from the signed
    /// path while the request still carried it — a signature mismatch on every
    /// request against a query-only SSE endpoint. The `/?query` shape must
    /// survive.
    #[test]
    fn test_url_path_host_only_url_with_query_keeps_the_query() {
        assert_eq!(url_path("http://host?a=1"), "/?a=1");
        assert_eq!(
            url_path("http://host?symbol=BTCUSDT&interval=1m"),
            "/?symbol=BTCUSDT&interval=1m"
        );
        // Same shape without a scheme.
        assert_eq!(url_path("host?a=1"), "/?a=1");
        // A query-only reference (no host) also keeps exactly one `?`.
        assert_eq!(url_path("?a=1"), "/?a=1");
    }

    /// A `?` before the first `/` wins the `find('/')` search, so a malformed
    /// URL whose query contains a slash loses the query entirely. Documented
    /// current behaviour: the result is still rooted, but the signature will not
    /// match a real request to such a URL. Such URLs are rejected upstream by
    /// the HTTP client, so this only pins that the helper degrades quietly.
    #[test]
    fn test_url_path_query_before_path_drops_the_query() {
        assert_eq!(url_path("http://host?a=1/x"), "/x");
        assert_eq!(url_path("host?a=1/x"), "/x");
    }

    /// Fragments are never sent on the wire, so they must never reach the
    /// signer — otherwise HMAC and the server disagree.
    #[test]
    fn test_url_path_strips_fragments() {
        assert_eq!(url_path("https://host/p#frag"), "/p");
        assert_eq!(url_path("https://host/p#frag#more"), "/p");
        // Fragment in the query-only position is stripped too.
        assert_eq!(url_path("http://host?a=1#frag"), "/?a=1");
        // A URL that is only a fragment has no path at all.
        assert_eq!(url_path("#frag"), "/");
    }

    /// `url_path` is applied to already-extracted paths in some signing flows,
    /// so running it on its own output must be a no-op. Without this, the
    /// `"//"` case (`https://host//p`) or a `?`-prefixed path would drift.
    #[test]
    fn test_url_path_is_idempotent() {
        for input in [
            "host/path",
            "https://host/path",
            "https://host",
            "http://host?a=1",
            "http://host?a=1/x",
            "https://host/p#frag",
            "http://host?a=1#frag",
            "http://host:8080/p",
            "",
            "/",
            "//",
            "/p",
            "/?a=1",
            "#frag",
            "?a=1",
        ] {
            let once = url_path(input);
            let twice = url_path(&once);
            assert_eq!(once, twice, "url_path is not idempotent for {input:?}");
        }
    }

    /// The single invariant every caller depends on: the signed path always
    /// begins with `/`.
    #[test]
    fn test_url_path_always_starts_with_slash() {
        for input in [
            "",
            "/",
            "//",
            "?a=1",
            "#frag",
            "host",
            "host/",
            "host/path",
            "host?a=1",
            "https://",
            "https://host",
            "https://host/",
            "https://host:8080/p",
            "http://host?a=1",
            "http://host?a=1/x",
            "http://host?a=1#frag",
            "https://host/p#frag",
            "not a url at all",
            "mailto:someone@example.com",
        ] {
            let path = url_path(input);
            assert!(
                path.starts_with('/'),
                "url_path({input:?}) = {path:?} is not rooted"
            );
        }
    }

    // -----------------------------------------------------------------
    // strip_fragment
    // -----------------------------------------------------------------

    /// A fragment is client-side only: it is never transmitted, so it must never
    /// reach the signer. Everything from the first `#` onwards is dropped, and
    /// the prefix is returned byte-for-byte (no trimming, no re-encoding).
    #[test]
    fn test_strip_fragment() {
        assert_eq!(strip_fragment("/a#b"), "/a");
        assert_eq!(strip_fragment("/a"), "/a");
        assert_eq!(strip_fragment("/"), "/");
        assert_eq!(strip_fragment(""), "");
        // A leading fragment leaves nothing behind; the caller still prepends `/`.
        assert_eq!(strip_fragment("#x"), "");
        // Only the *first* `#` terminates the string.
        assert_eq!(strip_fragment("/a#b#c"), "/a");
        // The fragment content is preserved verbatim, `#` and all.
        assert_eq!(strip_fragment("/a#b#c#"), "/a");
        // Not every `#` starts a fragment (e.g. a percent-decoded `%23`).
        assert_eq!(strip_fragment("/a%23b"), "/a%23b");
    }

    // -----------------------------------------------------------------
    // append_query_string
    // -----------------------------------------------------------------

    /// NOTE: this helper is documented as byte-identical to
    /// `RestClient::append_raw_query` (`exchange.rs`). That function is private
    /// to its module, so it cannot be called from here — a change to either
    /// copy MUST be mirrored in the other or signed SSE requests will break.
    /// Keep the two in sync.
    #[test]
    fn test_append_query_string_appends_with_question_mark_when_absent() {
        let mut url = String::from("https://host/stream");
        append_query_string(&mut url, "symbol=BTCUSDT");
        assert_eq!(url, "https://host/stream?symbol=BTCUSDT");

        // An empty base URL still gets a rooted-looking `?`.
        let mut empty = String::new();
        append_query_string(&mut empty, "a=1");
        assert_eq!(empty, "?a=1");
    }

    /// A second append must join with `&`, never with a second `?`.
    #[test]
    fn test_append_query_string_appends_with_ampersand_when_present() {
        let mut url = String::from("https://host/stream?symbol=BTCUSDT");
        append_query_string(&mut url, "interval=1m");
        assert_eq!(url, "https://host/stream?symbol=BTCUSDT&interval=1m");
    }

    /// Signers hand back the query with or without a leading `?`. Only one `?`
    /// may ever end up in the URL, no matter how many the signer prefixes.
    #[test]
    fn test_append_query_string_strips_all_leading_question_marks() {
        let mut one = String::from("https://host/stream");
        append_query_string(&mut one, "?a=1");
        assert_eq!(one, "https://host/stream?a=1");

        let mut many = String::from("https://host/stream");
        append_query_string(&mut many, "??a=1");
        assert_eq!(many, "https://host/stream?a=1");

        let mut absurd = String::from("https://host/stream");
        append_query_string(&mut absurd, "??????a=1");
        assert_eq!(absurd, "https://host/stream?a=1");

        let mut with_existing = String::from("https://host/stream?x=0");
        append_query_string(&mut with_existing, "??a=1");
        assert_eq!(with_existing, "https://host/stream?x=0&a=1");
    }

    /// A signer that produced an empty query (no auth material) must leave the
    /// URL byte-for-byte unchanged — no dangling `?` or `&`.
    #[test]
    fn test_append_query_string_is_a_no_op_for_empty_query() {
        for query in ["", "?", "??"] {
            let mut base = String::from("https://host/stream");
            let before = base.clone();
            append_query_string(&mut base, query);
            assert_eq!(base, before, "query {query:?} must not modify the URL");

            // Same when the URL already carries a query.
            let mut with_query = String::from("https://host/stream?x=0");
            let before = with_query.clone();
            append_query_string(&mut with_query, query);
            assert_eq!(
                with_query, before,
                "query {query:?} must not modify a query URL"
            );
        }
    }

    /// Structural invariants of the join, asserted over a matrix of shapes.
    ///
    /// Known limitation (not fixed here): the helper does not strip an existing
    /// `#fragment`, so appending to `https://host/p#f` yields
    /// `https://host/p#f?a=1` — the new query lands *inside* the fragment and
    /// is dropped on the wire. `url_path` strips fragments, but
    /// `append_query_string` operates on the request URL, not the signing path.
    /// Callers must therefore never pass a fragment-bearing URL.
    #[test]
    fn test_append_query_string_never_produces_malformed_joins() {
        let bases = ["https://host/stream", "https://host/stream?x=0", ""];
        let queries = [
            "a=1",
            "?a=1",
            "??a=1",
            "a=1&b=2",
            "?a=1&b=2",
            "signature=abc%3D",
        ];
        for base in bases {
            for query in queries {
                let mut url = String::from(base);
                append_query_string(&mut url, query);
                assert!(!url.contains("??"), "{base:?} + {query:?} produced {url:?}");
                assert!(!url.ends_with('?'), "{base:?} + {query:?} produced {url:?}");
                assert!(!url.ends_with('&'), "{base:?} + {query:?} produced {url:?}");
                // Whatever happened, the payload must survive verbatim.
                assert!(
                    url.contains(query.trim_start_matches('?')),
                    "{base:?} + {query:?} lost the payload: {url:?}"
                );
            }
        }
    }

    /// Documented limitation: fragments are not stripped, so an appended query
    /// is swallowed by the fragment. Pinned so a future fix is a deliberate,
    /// visible change rather than an accident.
    #[test]
    fn test_append_query_string_appends_after_an_existing_fragment() {
        let mut url = String::from("https://host/stream#f");
        append_query_string(&mut url, "a=1");
        assert_eq!(url, "https://host/stream#f?a=1");

        let mut with_query = String::from("https://host/stream?x=0#f");
        append_query_string(&mut with_query, "a=1");
        assert_eq!(with_query, "https://host/stream?x=0#f&a=1");
    }
}
