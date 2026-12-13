//! Protocol handler trait for exchange-agnostic WebSocket handling.
//!
//! The [`ProtocolHandler`] trait abstracts protocol-specific details like
//! message framing, authentication, and heartbeat handling.

use bytes::Bytes;

use super::types::{MessageKind, RequestId, Topic};
use crate::transport::error::TransportResult;

/// Message representation for WebSocket communication.
///
/// Payloads are stored as [`Bytes`]: an allocation-cheap handle (refcounted)
/// that the broadcast fan-out and downstream consumers can clone without
/// copying the payload. Text payloads are moved in from the transport
/// zero-copy.
#[derive(Clone, Debug)]
pub enum WsMessage {
    /// Text message.
    Text(Bytes),
    /// Binary message.
    Binary(Bytes),
}

impl WsMessage {
    /// Create a text message.
    pub fn text(s: impl Into<Bytes>) -> Self {
        Self::Text(s.into())
    }

    /// Create a binary message.
    pub fn binary(data: impl Into<Bytes>) -> Self {
        Self::Binary(data.into())
    }

    /// Get as text if this is a text message.
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(b) => std::str::from_utf8(b).ok(),
            Self::Binary(_) => None,
        }
    }

    /// Get as bytes regardless of message type.
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Text(b) => b,
            Self::Binary(b) => b,
        }
    }

    /// Check if this is a text message.
    pub fn is_text(&self) -> bool {
        matches!(self, Self::Text(_))
    }

    /// Check if this is a binary message.
    pub fn is_binary(&self) -> bool {
        matches!(self, Self::Binary(_))
    }
}

/// One-pass classification of an inbound frame.
///
/// Built by [`ProtocolHandler::route_message`] so the connection driver can
/// parse a payload once instead of re-decoding it for ping/pong, kind, topic,
/// and request-id extraction.
#[derive(Debug, Default)]
pub struct FrameRoute {
    /// True when the frame is an application-level server ping.
    pub is_server_ping: bool,
    /// True when the frame is an application-level pong response.
    pub is_pong_response: bool,
    /// True when the venue asks the client to reconnect.
    pub should_reconnect: bool,
    /// Message classification.
    pub kind: MessageKind,
    /// Extracted topic, when present.
    pub topic: Option<Topic>,
    /// Extracted request id, when present.
    pub request_id: Option<RequestId>,
}

/// Trait for handling exchange-specific WebSocket protocols.
///
/// Implement this trait to add support for a new exchange. The trait
/// abstracts all protocol-specific details:
///
/// - Message classification and routing
/// - Authentication flow
/// - Subscription/unsubscription message building
/// - Heartbeat handling (ping/pong)
///
/// # Example
///
/// ```rust,ignore
/// struct MyExchangeHandler {
///     api_key: String,
///     api_secret: String,
/// }
///
/// impl ProtocolHandler for MyExchangeHandler {
///     fn classify_message(&self, message: &str) -> MessageKind {
///         // Parse JSON and determine message type
///         MessageKind::Update
///     }
///     // ... other methods
/// }
/// ```
pub trait ProtocolHandler: Send + Sync + 'static {
    // ========================
    // Connection Lifecycle
    // ========================

    /// Messages to send immediately after connection is established.
    ///
    /// Override this to send initial handshake or identification messages.
    /// Default returns empty vec (no initial messages).
    fn on_connect(&self) -> Vec<WsMessage> {
        Vec::new()
    }

    /// Build authentication message if required.
    ///
    /// Return `Some(message)` if authentication should be sent after connect,
    /// or `None` if no authentication is needed.
    fn build_auth_message(&self) -> Option<WsMessage> {
        None
    }

    /// Check if the given message indicates successful authentication.
    fn is_auth_success(&self, message: &str) -> bool {
        let _ = message;
        true
    }

    /// Check if the given message indicates authentication failure.
    fn is_auth_failure(&self, message: &str) -> bool {
        let _ = message;
        false
    }

    // ========================
    // Message Classification
    // ========================

    /// Classify an incoming message by type.
    ///
    /// This is the primary routing mechanism. Based on the returned
    /// [`MessageKind`], the actor will:
    /// - `Response`: Route to pending request via `extract_request_id`
    /// - `Update`: Route to subscribers via `extract_topic`
    /// - `System`: Handle ping/pong internally
    /// - `Control`: Log and process (subscription confirmations, etc.)
    /// - `Unknown`: Log warning and ignore
    fn classify_message(&self, message: &str) -> MessageKind;

    /// Extract request ID from a response message.
    ///
    /// Called when `classify_message` returns `MessageKind::Response`.
    fn extract_request_id(&self, message: &str) -> Option<RequestId>;

    /// Extract topic from an update message.
    ///
    /// Called when `classify_message` returns `MessageKind::Update`.
    fn extract_topic(&self, message: &str) -> Option<Topic>;

    /// Classify a frame in one pass.
    ///
    /// The connection driver calls this once per inbound payload. The default
    /// implementation fans out to the individual methods (and may parse more
    /// than once). Handlers that can decode once — e.g. JSON — should override
    /// this and fill [`FrameRoute`] from a single parse.
    fn route_message(&self, message: &str) -> FrameRoute {
        FrameRoute {
            is_server_ping: self.is_server_ping(message),
            is_pong_response: self.is_pong_response(message),
            should_reconnect: self.should_reconnect(message),
            kind: self.classify_message(message),
            topic: self.extract_topic(message),
            request_id: self.extract_request_id(message),
        }
    }

    // ========================
    // Message Building
    // ========================

    /// Build a subscription message for the given topics.
    ///
    /// The `request_id` can be embedded in the message for tracking
    /// subscription confirmations.
    fn build_subscribe(&self, topics: &[Topic], request_id: RequestId) -> WsMessage;

    /// Build one or more subscription messages for the given topics.
    ///
    /// Protocols that can only encode one topic per frame should override
    /// this and return one message per topic. The default preserves the
    /// existing single-message behavior.
    fn build_subscribe_messages(&self, topics: &[Topic], request_id: RequestId) -> Vec<WsMessage> {
        vec![self.build_subscribe(topics, request_id)]
    }

    /// Build an unsubscription message for the given topics.
    fn build_unsubscribe(&self, topics: &[Topic], request_id: RequestId) -> WsMessage;

    /// Build one or more unsubscription messages for the given topics.
    ///
    /// Protocols that can only encode one topic per frame should override
    /// this and return one message per topic. The default preserves the
    /// existing single-message behavior.
    fn build_unsubscribe_messages(
        &self,
        topics: &[Topic],
        request_id: RequestId,
    ) -> Vec<WsMessage> {
        vec![self.build_unsubscribe(topics, request_id)]
    }

    /// Build an application-level ping message.
    ///
    /// Return `None` to use WebSocket protocol-level pings instead.
    /// Some exchanges require periodic application-level ping messages
    /// (e.g., `{"op": "ping"}`).
    fn build_ping(&self) -> Option<WsMessage> {
        None
    }

    /// Build a response to a server ping.
    ///
    /// Some exchanges send application-level pings that require a matching pong.
    fn build_pong(&self, ping_data: &[u8]) -> Option<WsMessage> {
        let _ = ping_data;
        None
    }

    // ========================
    // Message Processing
    // ========================

    /// Decode binary message to string.
    ///
    /// Override this for exchanges that use compression (gzip, deflate)
    /// or custom binary formats.
    fn decode_binary(&self, data: &[u8]) -> TransportResult<String> {
        std::str::from_utf8(data)
            .map(str::to_owned)
            .map_err(|err| crate::transport::error::TransportError::protocol_error(err.to_string()))
    }

    /// Check if the message is a server-initiated ping.
    fn is_server_ping(&self, message: &str) -> bool {
        let _ = message;
        false
    }

    /// Check if the message is a pong response.
    fn is_pong_response(&self, message: &str) -> bool {
        let _ = message;
        false
    }

    /// Check if the message indicates subscription success.
    fn is_subscription_success(&self, message: &str, topics: &[Topic]) -> bool {
        let _ = (message, topics);
        false
    }

    /// Check if the message indicates we should reconnect.
    ///
    /// Some exchanges send explicit "please reconnect" messages.
    fn should_reconnect(&self, message: &str) -> bool {
        let _ = message;
        false
    }

    // ========================
    // Request Building
    // ========================

    /// Generate a new request ID for outgoing requests.
    ///
    /// Default implementation uses ULID.
    fn generate_request_id(&self) -> RequestId {
        RequestId::new()
    }

    /// Inject or update request ID in a request message.
    ///
    /// Some protocols require embedding the request ID in the message payload.
    /// Return the modified message with the request ID embedded, or the original
    /// message if no modification is needed.
    fn inject_request_id(&self, message: WsMessage, request_id: &RequestId) -> WsMessage {
        let _ = request_id;
        message
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::error::TransportError;

    // ==================== Test handler ====================

    /// Implements only the five required trait methods, so every other method
    /// resolves to its `ProtocolHandler` default — which is exactly what these
    /// tests pin. Test frames use a `;`-separated `key=value` form so a single
    /// frame can carry a kind marker, a request id and a topic at once.
    struct MinimalHandler;

    impl ProtocolHandler for MinimalHandler {
        fn classify_message(&self, message: &str) -> MessageKind {
            match field(message, "kind=") {
                Some("response") => MessageKind::Response,
                Some("update") => MessageKind::Update,
                Some("system") => MessageKind::System,
                Some("control") => MessageKind::Control,
                _ => MessageKind::Unknown,
            }
        }

        fn extract_request_id(&self, message: &str) -> Option<RequestId> {
            field(message, "id=").map(RequestId::from)
        }

        fn extract_topic(&self, message: &str) -> Option<Topic> {
            field(message, "topic=").map(Topic::new)
        }

        fn build_subscribe(&self, topics: &[Topic], request_id: RequestId) -> WsMessage {
            WsMessage::text(format!("sub|{request_id}|{}", render(topics)))
        }

        fn build_unsubscribe(&self, topics: &[Topic], request_id: RequestId) -> WsMessage {
            WsMessage::text(format!("unsub|{request_id}|{}", render(topics)))
        }
    }

    /// Look up a `key=`-prefixed segment of a test frame.
    fn field<'a>(message: &'a str, key: &str) -> Option<&'a str> {
        message.split(';').find_map(|part| part.strip_prefix(key))
    }

    /// Render topics as a comma-separated list, so builder output is readable as
    /// a string and the empty-list case is unambiguous (trailing `|`).
    fn render(topics: &[Topic]) -> String {
        topics
            .iter()
            .map(|topic| topic.as_str())
            .collect::<Vec<_>>()
            .join(",")
    }

    // ==================== FrameRoute ====================

    /// `FrameRoute::default()` must be the inert route: the driver reads every
    /// field unconditionally, so a default-constructed route may never claim to
    /// be a ping, a pong or a reconnect demand.
    #[test]
    fn frame_route_default_is_inert() {
        let route = FrameRoute::default();
        assert!(!route.is_server_ping);
        assert!(!route.is_pong_response);
        assert!(!route.should_reconnect);
        assert_eq!(route.kind, MessageKind::Unknown);
        assert!(route.topic.is_none());
        assert!(route.request_id.is_none());
    }

    // ==================== Default route_message ====================

    /// The default `route_message` must fan out to every individual method and
    /// assemble one coherent route: kind, topic and request id all have to come
    /// from the same frame, because the driver no longer re-reads the payload.
    #[test]
    fn default_route_message_fans_out_to_every_method() {
        let handler = MinimalHandler;
        let route = handler.route_message("kind=update;id=42;topic=trades.BTC");

        assert_eq!(route.kind, MessageKind::Update);
        assert_eq!(route.request_id.as_ref().map(RequestId::as_str), Some("42"));
        assert_eq!(route.topic.as_ref().map(Topic::as_str), Some("trades.BTC"));
        assert!(!route.is_server_ping);
        assert!(!route.is_pong_response);
        assert!(!route.should_reconnect);
    }

    /// Every kind must round-trip through the default fan-out unchanged, and a
    /// frame with nothing recognisable must yield the inert route rather than a
    /// partially populated one.
    #[test]
    fn default_route_message_covers_every_kind_and_the_empty_frame() {
        let handler = MinimalHandler;

        for (marker, expected) in [
            ("kind=response", MessageKind::Response),
            ("kind=update", MessageKind::Update),
            ("kind=system", MessageKind::System),
            ("kind=control", MessageKind::Control),
            ("kind=other", MessageKind::Unknown),
            ("", MessageKind::Unknown),
        ] {
            let frame = format!("{marker};id=7;topic=t");
            let route = handler.route_message(&frame);
            assert_eq!(route.kind, expected, "frame: {frame}");
            // The id and topic are extracted regardless of kind: the driver
            // chooses what to do with them, so the route must not withhold them.
            assert_eq!(
                route.request_id.as_ref().map(RequestId::as_str),
                Some("7"),
                "frame: {frame}"
            );
            assert_eq!(
                route.topic.as_ref().map(Topic::as_str),
                Some("t"),
                "frame: {frame}"
            );
        }

        let route = handler.route_message("");
        assert!(route.topic.is_none());
        assert!(route.request_id.is_none());
    }

    /// HAZARD, PINNED: `classify_message` can return `System` while the default
    /// `is_pong_response` still returns `false`, because `is_pong_response` is a
    /// *separate* method with its own default. A handler that classifies
    /// heartbeats but forgets to override `is_pong_response` will never clear
    /// `awaiting_pong` (`connection.rs:1237`), so the connection dies on the pong
    /// deadline despite a healthy stream. Hence the `kind` and the flag must be
    /// asserted independently.
    #[test]
    fn default_route_message_does_not_flag_pong_even_for_system_frames() {
        let handler = MinimalHandler;
        let route = handler.route_message("kind=system");

        assert_eq!(route.kind, MessageKind::System);
        assert!(
            !route.is_pong_response,
            "the default pong flag is always false"
        );
        assert!(
            !route.is_server_ping,
            "the default ping flag is always false"
        );
    }

    /// The default `should_reconnect` must stay `false` even for frames that
    /// look like a reconnect demand. Tearing down a live socket on a text match
    /// would drop market data mid-session.
    #[test]
    fn default_route_message_never_demands_a_reconnect() {
        let handler = MinimalHandler;
        for frame in [
            "kind=control",
            "kind=system",
            "reconnect",
            "",
            "topic=reconnect",
        ] {
            assert!(
                !handler.route_message(frame).should_reconnect,
                "frame: {frame}"
            );
        }
    }

    // ==================== Default decode_binary ====================

    /// The default binary decoder is a plain UTF-8 passthrough — valid for
    /// venues that send JSON in a binary frame. It must allocate an owned
    /// `String` so the borrow of the receive buffer can be released.
    #[test]
    fn default_decode_binary_accepts_valid_utf8() {
        let handler = MinimalHandler;
        assert_eq!(
            handler
                .decode_binary(br#"{"topic":"trades.BTC"}"#)
                .expect("valid utf-8"),
            r#"{"topic":"trades.BTC"}"#
        );
        assert_eq!(
            handler.decode_binary(b"").expect("empty is valid utf-8"),
            ""
        );
        // Multi-byte UTF-8 must survive intact: instrument names and error
        // messages are echoed back to venues and hashed into audit records.
        assert_eq!(
            handler
                .decode_binary("\u{6f22}\u{5b57}".as_bytes())
                .expect("valid utf-8"),
            "\u{6f22}\u{5b57}"
        );
    }

    /// Invalid UTF-8 must surface as `TransportError::ProtocolError` — the same
    /// variant the driver matches on — not a panic and not a lossy replacement
    /// character. Substituting U+FFFD would turn a corrupted frame into
    /// syntactically valid-looking JSON and poison the order book downstream.
    #[test]
    fn default_decode_binary_rejects_invalid_utf8_with_protocol_error() {
        let handler = MinimalHandler;

        for payload in [
            vec![0xff_u8],
            vec![0xff, 0xfe],
            vec![b'{', 0x80],
            vec![0xed, 0xa0, 0x80],
        ] {
            let error = handler
                .decode_binary(&payload)
                .expect_err("invalid utf-8 must fail");
            assert!(
                matches!(error, TransportError::ProtocolError { .. }),
                "unexpected error variant: {error:?}"
            );
        }
    }

    // ==================== Default build_*_messages ====================

    /// The default `build_subscribe_messages` wraps the single-message builder in
    /// a one-element vector. Protocols that can only encode one topic per frame
    /// override this; the default must not silently split or merge.
    #[test]
    fn default_build_subscribe_messages_wraps_one_frame() {
        let handler = MinimalHandler;
        let topics = [Topic::new("orderbook.BTC"), Topic::new("trades.ETH")];
        let request_id = RequestId::from("r1");

        let messages = handler.build_subscribe_messages(&topics, request_id.clone());
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].as_text(),
            Some("sub|r1|orderbook.BTC,trades.ETH")
        );
        assert_eq!(
            messages[0].as_text(),
            handler.build_subscribe(&topics, request_id).as_text()
        );
    }

    /// An empty topic list still produces exactly one frame, with an empty topic
    /// list. The default does not filter empty batches, so a caller that passes
    /// an empty slice will put a subscription-with-no-topics on the wire — a
    /// protocol error for most venues. Pinned so the responsibility is visible.
    #[test]
    fn default_build_subscribe_messages_with_empty_topics() {
        let handler = MinimalHandler;
        let messages = handler.build_subscribe_messages(&[], RequestId::from("r1"));
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].as_text(), Some("sub|r1|"));
        assert_eq!(
            handler
                .build_subscribe(&[], RequestId::from("r1"))
                .as_text(),
            Some("sub|r1|")
        );
    }

    /// The same two cases for unsubscription, which must be distinguishable from
    /// subscription on the wire: replying "subscribe" to an unsubscribe request
    /// leaves the venue streaming an instrument the client believes it dropped.
    #[test]
    fn default_build_unsubscribe_messages_wraps_one_frame() {
        let handler = MinimalHandler;
        let topics = [Topic::new("orderbook.BTC"), Topic::new("trades.ETH")];
        let request_id = RequestId::from("r2");

        let messages = handler.build_unsubscribe_messages(&topics, request_id.clone());
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].as_text(),
            Some("unsub|r2|orderbook.BTC,trades.ETH")
        );
        assert_eq!(
            messages[0].as_text(),
            handler.build_unsubscribe(&topics, request_id).as_text()
        );

        let messages = handler.build_unsubscribe_messages(&[], RequestId::from("r2"));
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].as_text(), Some("unsub|r2|"));
    }

    // ==================== Default heartbeat / lifecycle ====================

    /// The defaults must stay silent: no initial handshake frames, no auth frame,
    /// and no application-level ping or pong. Fabricating an unsolicited ping on
    /// a venue that expects only WebSocket control frames earns a protocol error
    /// close; fabricating an auth frame on a public feed leaks credentials.
    #[test]
    fn default_lifecycle_and_heartbeat_methods_are_silent() {
        let handler = MinimalHandler;

        assert!(handler.on_connect().is_empty());
        assert!(handler.build_auth_message().is_none());
        assert!(handler.build_ping().is_none());
        assert!(handler.build_pong(b"any payload").is_none());
        assert!(handler.build_pong(&[]).is_none());
    }

    /// DANGEROUS DEFAULT, PINNED: `is_auth_success` returns `true` for *any*
    /// message, including a rejection. A handler that forgets to override it
    /// therefore marks authentication as successful on the very first frame,
    /// before the venue's auth response has even arrived — after which every
    /// private request fails with a confusing "unauthorized" instead of the real
    /// "not authenticated yet".
    #[test]
    fn default_is_auth_success_is_permissive_and_failure_is_conservative() {
        let handler = MinimalHandler;

        for frame in ["", "{}", r#"{"error":"invalid signature"}"#, "garbage"] {
            assert!(
                handler.is_auth_success(frame),
                "default treats every frame as success"
            );
            assert!(
                !handler.is_auth_failure(frame),
                "default never reports failure"
            );
            assert!(!handler.is_subscription_success(frame, &[Topic::new("a")]));
        }
    }

    /// The default `inject_request_id` is the identity. Protocols that do not
    /// correlate on the payload must not have an id silently spliced into their
    /// frames: an unexpected field can invalidate a signed body.
    #[test]
    fn default_inject_request_id_is_the_identity() {
        let handler = MinimalHandler;
        let request_id = RequestId::from("r1");

        let message = handler.inject_request_id(WsMessage::text(r#"{"op":"order"}"#), &request_id);
        assert_eq!(message.as_bytes(), br#"{"op":"order"}"#);

        let payload = vec![0x1f_u8, 0x8b, 0x08];
        let message = handler.inject_request_id(WsMessage::binary(payload.clone()), &request_id);
        assert!(message.is_binary());
        assert_eq!(message.as_bytes(), payload.as_slice());
    }

    // ==================== Default generate_request_id ====================

    /// Generated ids must never collide: two requests sharing an id would resolve
    /// each other's pending entries and hand an order-book response back for a
    /// balance query.
    #[test]
    fn default_generate_request_id_is_unique_over_many_calls() {
        let handler = MinimalHandler;
        let mut seen = std::collections::HashSet::new();

        for _ in 0..2048 {
            let id = handler.generate_request_id();
            assert!(!id.as_str().is_empty(), "request ids must never be empty");
            assert!(
                seen.insert(id.as_str().to_string()),
                "generate_request_id produced a duplicate: {id}"
            );
        }
    }

    /// `RequestId` documents itself as a *lexicographically sortable* ULID. The
    /// sortable prefix is what lets callers order requests by age without extra
    /// metadata, so the encoding is pinned: swapping in a random UUID would
    /// break every time-ordered dedup and retention decision downstream.
    #[test]
    fn default_generate_request_id_keeps_the_sortable_ulid_encoding() {
        let handler = MinimalHandler;
        let id = handler.generate_request_id();

        assert_eq!(id.as_str().len(), 26, "ULID text encoding is 26 characters");
        assert!(
            id.as_str().chars().all(|c| c.is_ascii_alphanumeric()),
            "ULID text encoding must stay ASCII alphanumeric: {id}"
        );
        assert_eq!(id.to_string(), id.as_str(), "Display must match the raw id");
    }

    // ==================== WsMessage accessors ====================

    /// A well-formed text frame exposes its bytes through all four accessors
    /// consistently. Downstream code branches on `is_text`/`is_binary` before
    /// reading, so the two must always agree with `as_text`.
    #[test]
    fn ws_message_text_accessors_agree() {
        let message = WsMessage::text(r#"{"topic":"trades.BTC"}"#);

        assert!(message.is_text());
        assert!(!message.is_binary());
        assert_eq!(message.as_text(), Some(r#"{"topic":"trades.BTC"}"#));
        assert_eq!(message.as_bytes(), br#"{"topic":"trades.BTC"}"#);
    }

    /// `as_text` returns `None` for a `Text` variant holding invalid UTF-8,
    /// while `as_bytes` still yields the raw bytes. This is the shape a hostile
    /// or corrupted venue frame takes, and it is why every `as_text()` call site
    /// in the driver is guarded — an `expect` here would panic the connection
    /// task on bytes the venue fully controls.
    #[test]
    fn ws_message_as_text_is_none_for_invalid_utf8_but_bytes_survive() {
        let payload: [u8; 4] = [0xff, 0xfe, 0x00, b'{'];
        let message = WsMessage::text(payload.to_vec());

        assert!(message.is_text(), "the variant is still Text");
        assert!(!message.is_binary());
        assert!(
            message.as_text().is_none(),
            "invalid UTF-8 must not become a &str"
        );
        assert_eq!(
            message.as_bytes(),
            payload.as_slice(),
            "raw bytes remain available"
        );
    }

    /// Binary frames never yield text, even when the bytes happen to be valid
    /// UTF-8 — otherwise a venue's compressed payload could be mistaken for a
    /// classified JSON frame by an unguarded caller.
    #[test]
    fn ws_message_binary_accessors_agree() {
        let payload = br#"{"topic":"trades.BTC"}"#;
        let message = WsMessage::binary(payload.to_vec());

        assert!(message.is_binary());
        assert!(!message.is_text());
        assert!(message.as_text().is_none());
        assert_eq!(message.as_bytes(), payload);
    }

    /// `WsMessage` is built around `Bytes`, so cloning must be a refcount bump
    /// and both clones must observe the same payload. The driver clones the frame
    /// once per event it fans out to (`connection.rs:1285`); a copy there would
    /// be a per-frame allocation on the hottest path in the feed.
    #[test]
    fn ws_message_clone_preserves_the_payload() {
        let original = WsMessage::text("shared payload");
        let clone = original.clone();

        assert_eq!(clone.as_text(), Some("shared payload"));
        assert_eq!(clone.as_bytes(), original.as_bytes());
        assert_eq!(
            clone.as_bytes().as_ptr(),
            original.as_bytes().as_ptr(),
            "clone must share the buffer"
        );
    }
}
