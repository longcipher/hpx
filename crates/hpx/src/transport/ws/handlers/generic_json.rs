//! Generic JSON protocol handler with configurable field names.
//!
//! This handler works with many JSON-based WebSocket APIs by allowing
//! configuration of the field names used for request IDs, topics, etc.

use serde_json::Value;

use crate::transport::ws::{
    protocol::{FrameRoute, ProtocolHandler, WsMessage},
    types::{MessageKind, RequestId, Topic},
};

/// Configuration for the generic JSON handler.
#[derive(Clone, Debug)]
pub struct GenericJsonConfig {
    /// Field name for request ID (e.g., "id", "req_id", "request_id").
    pub request_id_field: String,
    /// Field name for topic/channel (e.g., "topic", "channel", "stream").
    pub topic_field: String,
    /// Operation field name (e.g., "op", "method", "action").
    pub operation_field: String,
    /// Subscribe operation value (e.g., "subscribe", "sub").
    pub subscribe_op: String,
    /// Unsubscribe operation value (e.g., "unsubscribe", "unsub").
    pub unsubscribe_op: String,
    /// Ping operation value (None uses WebSocket-level ping).
    pub ping_op: Option<String>,
    /// Pong operation value.
    pub pong_op: Option<String>,
    /// Field that indicates response type (e.g., "type", "op").
    pub type_field: Option<String>,
    /// Value that indicates a response message.
    pub response_type: Option<String>,
    /// Value that indicates an update message.
    pub update_type: Option<String>,
}

impl Default for GenericJsonConfig {
    fn default() -> Self {
        Self {
            request_id_field: "req_id".to_string(),
            topic_field: "topic".to_string(),
            operation_field: "op".to_string(),
            subscribe_op: "subscribe".to_string(),
            unsubscribe_op: "unsubscribe".to_string(),
            ping_op: Some("ping".to_string()),
            pong_op: Some("pong".to_string()),
            type_field: None,
            response_type: None,
            update_type: None,
        }
    }
}

impl GenericJsonConfig {
    /// Create a new configuration with default values.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the request ID field name.
    pub fn request_id_field(mut self, field: impl Into<String>) -> Self {
        self.request_id_field = field.into();
        self
    }

    /// Set the topic field name.
    pub fn topic_field(mut self, field: impl Into<String>) -> Self {
        self.topic_field = field.into();
        self
    }

    /// Set the operation field name.
    pub fn operation_field(mut self, field: impl Into<String>) -> Self {
        self.operation_field = field.into();
        self
    }

    /// Set the subscribe operation value.
    pub fn subscribe_op(mut self, op: impl Into<String>) -> Self {
        self.subscribe_op = op.into();
        self
    }

    /// Set the unsubscribe operation value.
    pub fn unsubscribe_op(mut self, op: impl Into<String>) -> Self {
        self.unsubscribe_op = op.into();
        self
    }

    /// Set the ping operation (None to use WebSocket-level ping).
    pub fn ping_op(mut self, op: Option<String>) -> Self {
        self.ping_op = op;
        self
    }
}

/// Generic JSON protocol handler.
///
/// This handler works with common JSON-based WebSocket protocols where
/// messages contain fields for request IDs, topics, and operations.
///
/// # Example
///
/// ```rust,ignore
/// use hpx::transport::ws::handlers::GenericJsonHandler;
///
/// let handler = GenericJsonHandler::new()
///     .with_config(|c| c.request_id_field("id").topic_field("channel"));
/// ```
#[derive(Debug)]
pub struct GenericJsonHandler {
    config: GenericJsonConfig,
}

impl GenericJsonHandler {
    /// Create a new handler with default configuration.
    pub fn new() -> Self {
        Self {
            config: GenericJsonConfig::default(),
        }
    }

    /// Create a handler with custom configuration.
    pub fn with_config(mut self, f: impl FnOnce(GenericJsonConfig) -> GenericJsonConfig) -> Self {
        self.config = f(self.config);
        self
    }

    /// Parse a JSON message, returning None on parse failure.
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    fn parse_json(message: &str) -> Option<Value> {
        serde_json::from_str(message).ok()
    }

    /// Get a string field from a JSON value.
    fn get_string_field<'a>(json: &'a Value, field: &str) -> Option<&'a str> {
        json.get(field).and_then(|v| v.as_str())
    }
}

impl Default for GenericJsonHandler {
    fn default() -> Self {
        Self::new()
    }
}

impl ProtocolHandler for GenericJsonHandler {
    /// Single-pass route: parse the JSON DOM once and classify/extract from it.
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    fn route_message(&self, message: &str) -> FrameRoute {
        let Some(json) = Self::parse_json(message) else {
            return FrameRoute::default();
        };

        let op = Self::get_string_field(&json, &self.config.operation_field);
        let is_server_ping = self
            .config
            .ping_op
            .as_deref()
            .is_some_and(|ping| op == Some(ping));
        let is_pong_response = self
            .config
            .pong_op
            .as_deref()
            .is_some_and(|pong| op == Some(pong));

        // Explicit type field wins over presence heuristics.
        let mut kind = MessageKind::Unknown;
        if let Some(type_field) = &self.config.type_field
            && let Some(type_value) = Self::get_string_field(&json, type_field)
        {
            if self.config.response_type.as_deref() == Some(type_value) {
                kind = MessageKind::Response;
            } else if self.config.update_type.as_deref() == Some(type_value) {
                kind = MessageKind::Update;
            }
        }
        if kind == MessageKind::Unknown {
            if is_server_ping || is_pong_response {
                kind = MessageKind::System;
            } else if json.get(&self.config.request_id_field).is_some() {
                kind = MessageKind::Response;
            } else if json.get(&self.config.topic_field).is_some() {
                kind = MessageKind::Update;
            }
        }

        let request_id = json
            .get(&self.config.request_id_field)
            .and_then(|id| match id {
                Value::String(s) => Some(RequestId::from(s.clone())),
                Value::Number(n) => Some(RequestId::from(n.to_string())),
                _ => None,
            });
        let topic = Self::get_string_field(&json, &self.config.topic_field).map(Topic::new);

        FrameRoute {
            is_server_ping,
            is_pong_response,
            should_reconnect: false,
            kind,
            topic,
            request_id,
        }
    }

    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    fn classify_message(&self, message: &str) -> MessageKind {
        let Some(json) = Self::parse_json(message) else {
            return MessageKind::Unknown;
        };

        // Check for explicit type field
        if let Some(type_field) = &self.config.type_field
            && let Some(type_value) = Self::get_string_field(&json, type_field)
        {
            if let Some(response_type) = &self.config.response_type
                && type_value == response_type
            {
                return MessageKind::Response;
            }
            if let Some(update_type) = &self.config.update_type
                && type_value == update_type
            {
                return MessageKind::Update;
            }
        }

        // Check for operation field
        if let Some(op) = Self::get_string_field(&json, &self.config.operation_field) {
            if let Some(ping_op) = &self.config.ping_op
                && op == ping_op
            {
                return MessageKind::System;
            }
            if let Some(pong_op) = &self.config.pong_op
                && op == pong_op
            {
                return MessageKind::System;
            }
        }

        // Has request_id -> Response
        if json.get(&self.config.request_id_field).is_some() {
            return MessageKind::Response;
        }

        // Has topic -> Update
        if json.get(&self.config.topic_field).is_some() {
            return MessageKind::Update;
        }

        MessageKind::Unknown
    }

    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    fn extract_request_id(&self, message: &str) -> Option<RequestId> {
        let json = Self::parse_json(message)?;
        let id = json.get(&self.config.request_id_field)?;

        // Handle both string and number IDs
        let id_str = match id {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => return None,
        };

        Some(RequestId::from(id_str))
    }

    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    fn extract_topic(&self, message: &str) -> Option<Topic> {
        let json = Self::parse_json(message)?;
        let topic = Self::get_string_field(&json, &self.config.topic_field)?;
        Some(Topic::new(topic))
    }

    fn build_subscribe(&self, topics: &[Topic], request_id: RequestId) -> WsMessage {
        let args: Vec<&str> = topics.iter().map(|t| t.as_str()).collect();

        let msg = serde_json::json!({
            self.config.operation_field.clone(): self.config.subscribe_op,
            self.config.request_id_field.clone(): request_id.as_str(),
            "args": args,
        });

        WsMessage::text(msg.to_string())
    }

    fn build_unsubscribe(&self, topics: &[Topic], request_id: RequestId) -> WsMessage {
        let args: Vec<&str> = topics.iter().map(|t| t.as_str()).collect();

        let msg = serde_json::json!({
            self.config.operation_field.clone(): self.config.unsubscribe_op,
            self.config.request_id_field.clone(): request_id.as_str(),
            "args": args,
        });

        WsMessage::text(msg.to_string())
    }

    fn build_ping(&self) -> Option<WsMessage> {
        self.config.ping_op.as_ref().map(|op| {
            let msg = serde_json::json!({
                self.config.operation_field.clone(): op,
            });
            WsMessage::text(msg.to_string())
        })
    }

    fn build_pong(&self, _ping_data: &[u8]) -> Option<WsMessage> {
        self.config.pong_op.as_ref().map(|op| {
            let msg = serde_json::json!({
                self.config.operation_field.clone(): op,
            });
            WsMessage::text(msg.to_string())
        })
    }

    fn is_server_ping(&self, message: &str) -> bool {
        let Some(json) = Self::parse_json(message) else {
            return false;
        };
        let Some(ping_op) = &self.config.ping_op else {
            return false;
        };
        Self::get_string_field(&json, &self.config.operation_field) == Some(ping_op)
    }

    fn is_pong_response(&self, message: &str) -> bool {
        let Some(json) = Self::parse_json(message) else {
            return false;
        };
        let Some(pong_op) = &self.config.pong_op else {
            return false;
        };
        Self::get_string_field(&json, &self.config.operation_field) == Some(pong_op)
    }

    fn inject_request_id(&self, message: WsMessage, request_id: &RequestId) -> WsMessage {
        let WsMessage::Text(text) = message else {
            return message;
        };
        let text_str = std::str::from_utf8(&text).unwrap_or("");

        let Ok(mut json): Result<Value, _> = serde_json::from_str(text_str) else {
            return WsMessage::text(text);
        };

        if let Value::Object(ref mut map) = json {
            map.insert(
                self.config.request_id_field.clone(),
                Value::String(request_id.to_string()),
            );
        }

        WsMessage::text(json.to_string())
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn test_classify_response() {
        let handler = GenericJsonHandler::new();
        let msg = r#"{"req_id": "123", "result": "ok"}"#;
        assert_eq!(handler.classify_message(msg), MessageKind::Response);
    }

    #[test]
    fn test_classify_update() {
        let handler = GenericJsonHandler::new();
        let msg = r#"{"topic": "orderbook.BTC", "data": []}"#;
        assert_eq!(handler.classify_message(msg), MessageKind::Update);
    }

    #[test]
    fn test_extract_request_id() {
        let handler = GenericJsonHandler::new();
        let msg = r#"{"req_id": "abc123", "result": "ok"}"#;
        let id = handler.extract_request_id(msg);
        assert!(id.is_some());
        assert_eq!(id.as_ref().map(|i| i.as_str()), Some("abc123"));
    }

    #[test]
    fn test_extract_topic() {
        let handler = GenericJsonHandler::new();
        let msg = r#"{"topic": "trades.ETH", "data": []}"#;
        let topic = handler.extract_topic(msg);
        assert!(topic.is_some());
        assert_eq!(topic.as_ref().map(|t| t.as_str()), Some("trades.ETH"));
    }

    #[test]
    fn test_build_subscribe() {
        let handler = GenericJsonHandler::new();
        let msg = handler.build_subscribe(
            &[Topic::new("orderbook.BTC"), Topic::new("trades.ETH")],
            RequestId::from("req1"),
        );
        let text = msg.as_text();
        assert!(text.is_some());
        assert!(text.is_some_and(|t| t.contains("subscribe")));
    }

    #[test]
    fn test_custom_config() {
        let handler = GenericJsonHandler::new()
            .with_config(|c| c.request_id_field("id").topic_field("channel"));

        let msg = r#"{"id": "req1", "result": "ok"}"#;
        assert_eq!(handler.classify_message(msg), MessageKind::Response);

        let msg = r#"{"channel": "btc_orderbook", "data": {}}"#;
        assert_eq!(handler.classify_message(msg), MessageKind::Update);
    }

    // ===================================================================
    // Shared helpers for the `route_message` / builder suites below.
    // ===================================================================

    /// Config literal for the arms that have **no** builder setter: `pong_op`,
    /// `type_field`, `response_type` and `update_type`. Every field is `pub`,
    /// so the struct is constructible from this module; that is the only way to
    /// exercise venues that tag frames with an explicit `type` discriminator
    /// or that have no application-level pong.
    ///
    /// `pong_op` is deliberately `None` here so the "no app-level pong" arm is
    /// covered at the same time.
    fn typed_config() -> GenericJsonConfig {
        GenericJsonConfig {
            request_id_field: "id".to_string(),
            topic_field: "channel".to_string(),
            operation_field: "op".to_string(),
            subscribe_op: "subscribe".to_string(),
            unsubscribe_op: "unsubscribe".to_string(),
            ping_op: Some("ping".to_string()),
            pong_op: None,
            type_field: Some("type".to_string()),
            response_type: Some("response".to_string()),
            update_type: Some("update".to_string()),
        }
    }

    /// The contract for any frame the handler cannot turn into a route:
    /// `FrameRoute::default()`. The driver must be able to treat it as inert —
    /// never as a ping (which would suppress a frame), never as a response
    /// (which would be silently dropped at `connection.rs:1258`), and never as
    /// an update (which would publish unparsed garbage to subscribers).
    fn assert_inert_route(route: &FrameRoute) {
        assert!(
            !route.is_server_ping,
            "unparseable frame must not be a ping"
        );
        assert!(
            !route.is_pong_response,
            "unparseable frame must not be a pong"
        );
        assert!(
            !route.should_reconnect,
            "unparseable frame must not force a reconnect"
        );
        assert_eq!(
            route.kind,
            MessageKind::Unknown,
            "unparseable frame must not be routed"
        );
        assert!(
            route.topic.is_none(),
            "unparseable frame must not publish to a topic"
        );
        assert!(
            route.request_id.is_none(),
            "unparseable frame must not resolve a pending request"
        );
    }

    /// Parse a builder output back into JSON so wire payloads can be compared
    /// structurally. `serde_json::Map` is `BTreeMap`-backed here (the crate does
    /// not enable the `preserve_order` feature), so key order in the emitted
    /// string is not part of the contract; the contents are.
    fn json_of(message: &WsMessage) -> Value {
        let text = message
            .as_text()
            .expect("builder output must be a valid UTF-8 text frame");
        serde_json::from_str(text).expect("builder output must be valid JSON")
    }

    // ===================================================================
    // route_message — configuration arms
    // ===================================================================

    /// Nothing recognisable in the frame: the handler must return an empty
    /// route rather than guess. `Unknown` is the only kind that surfaces the
    /// frame to the application instead of silently consuming it.
    #[test]
    fn route_message_default_config_with_unmatched_frame_is_empty() {
        let handler = GenericJsonHandler::new();
        let route = handler.route_message(r#"{"result":"ok"}"#);
        assert_inert_route(&route);
    }

    /// An application-level server ping must be flagged *and* classified as
    /// `System`. Both halves matter: the flag makes the driver answer with a
    /// pong (generic_json.rs:154), and the `System` kind stops the frame from
    /// being mistaken for a market-data update once the pong is sent.
    #[test]
    fn route_message_default_config_flags_server_ping() {
        let handler = GenericJsonHandler::new();
        let route = handler.route_message(r#"{"op":"ping"}"#);
        assert!(route.is_server_ping);
        assert!(!route.is_pong_response);
        assert_eq!(route.kind, MessageKind::System);
        assert!(route.topic.is_none());
        assert!(route.request_id.is_none());
    }

    /// Symmetrically for pong. Getting this wrong kills the connection: the
    /// driver only clears `awaiting_pong` on `is_pong_response`
    /// (`connection.rs:1237`), so a missed pong means a "Pong timeout" reconnect
    /// storm on an otherwise healthy quiet stream.
    #[test]
    fn route_message_default_config_flags_pong() {
        let handler = GenericJsonHandler::new();
        let route = handler.route_message(r#"{"op":"pong"}"#);
        assert!(route.is_pong_response);
        assert!(!route.is_server_ping);
        assert_eq!(route.kind, MessageKind::System);
        assert!(route.topic.is_none());
        assert!(route.request_id.is_none());
    }

    /// A ping frame that *also* carries a correlation id must still be `System`.
    /// If the request-id heuristic won, the frame would be consumed as a pending
    /// response and the heartbeat would never be answered, so the venue would
    /// drop a perfectly good market-data stream.
    #[test]
    fn route_message_ping_wins_over_request_id_heuristic() {
        let handler = GenericJsonHandler::new();
        let route = handler.route_message(r#"{"op":"ping","req_id":"7"}"#);
        assert!(route.is_server_ping);
        assert_eq!(route.kind, MessageKind::System);
        // The id is still surfaced for logging; `kind` is what drives routing.
        assert_eq!(route.request_id.as_ref().map(RequestId::as_str), Some("7"));
    }

    /// A response frame: string id is carried through verbatim so the driver can
    /// resolve the pending request the id was issued for.
    #[test]
    fn route_message_default_config_string_request_id_is_response() {
        let handler = GenericJsonHandler::new();
        let route = handler.route_message(r#"{"req_id":"abc123","result":"ok"}"#);
        assert_eq!(route.kind, MessageKind::Response);
        assert_eq!(
            route.request_id.as_ref().map(RequestId::as_str),
            Some("abc123")
        );
        assert!(route.topic.is_none());
        assert!(!route.is_server_ping);
        assert!(!route.is_pong_response);
    }

    /// A numeric id must be normalised to its decimal text form so a venue that
    /// numbers its requests still correlates. `n.to_string()` is what
    /// `generic_json.rs:180` produces; `1.5` keeps its fraction, which is
    /// pinned here because a silent change to integer formatting would break
    /// correlation for every JSON venue.
    #[test]
    fn route_message_numeric_request_id_is_stringified() {
        let handler = GenericJsonHandler::new();

        let route = handler.route_message(r#"{"req_id":42,"result":null}"#);
        assert_eq!(route.request_id.as_ref().map(RequestId::as_str), Some("42"));

        let route = handler.route_message(r#"{"req_id":-7,"result":null}"#);
        assert_eq!(route.request_id.as_ref().map(RequestId::as_str), Some("-7"));

        let route = handler.route_message(r#"{"req_id":1.5,"result":null}"#);
        assert_eq!(
            route.request_id.as_ref().map(RequestId::as_str),
            Some("1.5")
        );
    }

    /// An update frame: the topic must survive the single-pass route so the
    /// driver can publish it without re-decoding the payload.
    #[test]
    fn route_message_default_config_topic_is_update() {
        let handler = GenericJsonHandler::new();
        let route = handler.route_message(r#"{"topic":"trades.BTC","data":[]}"#);
        assert_eq!(route.kind, MessageKind::Update);
        assert_eq!(route.topic.as_ref().map(Topic::as_str), Some("trades.BTC"));
        assert!(route.request_id.is_none());
        assert!(!route.is_server_ping);
        assert!(!route.is_pong_response);
    }

    /// DANGEROUS ORDERING, PINNED DELIBERATELY: `generic_json.rs:171-175`
    /// evaluates the request-id heuristic *before* the topic heuristic, so a
    /// venue that echoes the subscription request id on every update frame makes
    /// every market-data update classify as `Response`. The driver then resolves
    /// it against the pending-request store instead of publishing it
    /// (`connection.rs:1258-1266`), i.e. total, silent loss of the stream. The
    /// precedence is load-bearing, so it is locked in here; `type_field` is the
    /// documented escape hatch (see the next two tests).
    #[test]
    fn route_message_request_id_heuristic_wins_over_topic() {
        let handler = GenericJsonHandler::new();
        let route = handler.route_message(r#"{"req_id":"1","topic":"trades.BTC","data":[]}"#);
        assert_eq!(route.kind, MessageKind::Response);
        assert_eq!(route.topic.as_ref().map(Topic::as_str), Some("trades.BTC"));
        assert_eq!(route.request_id.as_ref().map(RequestId::as_str), Some("1"));
    }

    /// `type_field` + `response_type` arm: an explicit `"type":"response"` tag
    /// classifies as `Response` regardless of what other fields are present.
    #[test]
    fn route_message_type_field_marks_response() {
        let handler = GenericJsonHandler::new().with_config(|_| typed_config());
        let route = handler.route_message(r#"{"type":"response","id":"42","result":"ok"}"#);
        assert_eq!(route.kind, MessageKind::Response);
        assert_eq!(route.request_id.as_ref().map(RequestId::as_str), Some("42"));
        assert!(route.topic.is_none());
    }

    /// `type_field` + `update_type` arm, and the important corollary: the
    /// explicit tag *overrides* the request-id heuristic that would otherwise
    /// swallow the frame (`generic_json.rs:157-167`). This is exactly the
    /// configuration that protects a venue's market data from being mistaken for
    /// a response.
    #[test]
    fn route_message_type_field_beats_request_id_heuristic() {
        let handler = GenericJsonHandler::new().with_config(|_| typed_config());
        let route = handler.route_message(r#"{"type":"update","id":"42","channel":"trades.BTC"}"#);
        assert_eq!(route.kind, MessageKind::Update);
        assert_eq!(route.topic.as_ref().map(Topic::as_str), Some("trades.BTC"));
        assert_eq!(route.request_id.as_ref().map(RequestId::as_str), Some("42"));
    }

    /// A `type` value that matches neither `response_type` nor `update_type`
    /// must fall through to the presence heuristics instead of short-circuiting.
    /// A venue that introduces a new envelope type (e.g. `"heartbeat"`) then
    /// keeps working with the generic heuristics rather than having every frame
    /// misrouted.
    #[test]
    fn route_message_unknown_type_value_falls_back_to_heuristics() {
        let handler = GenericJsonHandler::new().with_config(|_| typed_config());

        let route = handler.route_message(r#"{"type":"heartbeat"}"#);
        assert_inert_route(&route);

        // Same unknown type, but with a response id: the heuristic still fires.
        let route = handler.route_message(r#"{"type":"heartbeat","id":"9"}"#);
        assert_eq!(route.kind, MessageKind::Response);
        assert_eq!(route.request_id.as_ref().map(RequestId::as_str), Some("9"));
    }

    /// A non-string `type` value cannot be matched against a string config, so
    /// the explicit-tag arm is skipped and the heuristics apply. Pinning this
    /// documents that a venue sending `{"type": 5}` is not treated as a response
    /// or an update by the tag path.
    #[test]
    fn route_message_non_string_type_field_is_ignored() {
        let handler = GenericJsonHandler::new().with_config(|_| typed_config());
        let route = handler.route_message(r#"{"type":5,"channel":"trades.BTC"}"#);
        assert_eq!(route.kind, MessageKind::Update);
        assert_eq!(route.topic.as_ref().map(Topic::as_str), Some("trades.BTC"));
    }

    /// `ping_op = None` (the "use WebSocket-level ping" configuration) must make
    /// both the flag and `build_ping`/`build_pong` opt out. Sending an
    /// application-level `{"op":"ping"}` to a venue that never asked for one is
    /// an unsolicited frame that some venues answer with a protocol error and
    /// disconnect.
    #[test]
    fn route_message_without_ping_op_never_flags_a_ping() {
        let handler = GenericJsonHandler::new().with_config(|c| c.ping_op(None));

        let route = handler.route_message(r#"{"op":"ping"}"#);
        assert!(!route.is_server_ping);
        assert!(!route.is_pong_response);
        assert_inert_route(&route);

        assert!(handler.build_ping().is_none());
    }

    /// `pong_op = None` (no builder exists; set through the struct literal) must
    /// suppress the pong flag. Reporting a pong we never sent would clear
    /// `awaiting_pong` on an unrelated frame and silently disable the liveness
    /// deadline for the rest of the connection.
    #[test]
    fn route_message_without_pong_op_never_flags_a_pong() {
        let handler = GenericJsonHandler::new().with_config(|_| typed_config());

        let route = handler.route_message(r#"{"op":"pong"}"#);
        assert!(!route.is_pong_response);
        assert!(!route.is_server_ping);
        assert_eq!(route.kind, MessageKind::Unknown);
        assert!(handler.build_pong(b"any").is_none());
    }

    /// Custom field names must be honoured on both the request-id and topic
    /// axes simultaneously, since venues rarely agree on either name.
    #[test]
    fn route_message_honours_custom_field_names() {
        let handler = GenericJsonHandler::new().with_config(|c| {
            c.request_id_field("id")
                .topic_field("channel")
                .operation_field("event")
        });

        let route = handler.route_message(r#"{"id":7,"channel":"btc@depth","data":{}}"#);
        assert_eq!(route.kind, MessageKind::Response);
        assert_eq!(route.request_id.as_ref().map(RequestId::as_str), Some("7"));
        assert_eq!(route.topic.as_ref().map(Topic::as_str), Some("btc@depth"));

        let route = handler.route_message(r#"{"event":"ping"}"#);
        assert!(route.is_server_ping);
        assert_eq!(route.kind, MessageKind::System);
    }

    // ===================================================================
    // route_message — hostile / malformed input
    // ===================================================================

    /// Venues and proxies send truncated and hostile payloads; the driver calls
    /// `route_message` on every inbound frame, so it must be total. None of
    /// these may panic, and each must degrade to the inert default route.
    #[test]
    fn route_message_malformed_input_never_panics() {
        let handler = GenericJsonHandler::new();

        // Empty / whitespace-only: `serde_json` rejects both.
        assert_inert_route(&handler.route_message(""));
        assert_inert_route(&handler.route_message("   \n\t "));

        // Truncated object and array.
        assert_inert_route(&handler.route_message("{"));
        assert_inert_route(&handler.route_message(r#"{"req_id":"1""#));
        assert_inert_route(&handler.route_message("[1,2"));

        // Valid JSON that is not an object: `Value::get` on a non-object with a
        // string index yields `None`, so no field heuristic can fire.
        assert_inert_route(&handler.route_message("[1,2,3]"));
        assert_inert_route(&handler.route_message("null"));
        assert_inert_route(&handler.route_message("true"));
        assert_inert_route(&handler.route_message("42"));
        assert_inert_route(&handler.route_message(r#""hello""#));
        assert_inert_route(&handler.route_message("hello"));

        // Escape sequences: a lone surrogate and an unknown escape are both
        // rejected by `serde_json`, so they land on the inert route. A valid
        // surrogate pair parses, but as a bare JSON string with no routing
        // fields, which is equally inert.
        assert_inert_route(&handler.route_message(r#"{"topic":"\uD800"}"#));
        assert_inert_route(&handler.route_message(r#"{"topic":"\x41"}"#));
        assert_inert_route(&handler.route_message(r#""\uD83D\uDE00""#));
    }

    /// A routing field that holds a *container* rather than a scalar must not
    /// crash the extractor, but it must not be mistaken for a usable route value
    /// either. `{"req_id":{"nested":"1"}}` is well-formed JSON, so the
    /// request-id presence heuristic still classifies it as a `Response` — with
    /// no usable id, which the driver drops silently. Pinned here because it is
    /// the boundary between "unparseable" (inert) and "parseable but unusable".
    #[test]
    fn route_message_container_valued_routing_fields_do_not_panic() {
        let handler = GenericJsonHandler::new();

        let route = handler.route_message(r#"{"req_id":{"nested":"1"}}"#);
        assert_eq!(route.kind, MessageKind::Response);
        assert!(route.request_id.is_none());
        assert!(route.topic.is_none());

        let route = handler.route_message(r#"{"req_id":[1,2]}"#);
        assert_eq!(route.kind, MessageKind::Response);
        assert!(route.request_id.is_none());

        let route = handler.route_message(r#"{"topic":["a","b"]}"#);
        assert_eq!(route.kind, MessageKind::Update);
        assert!(route.topic.is_none(), "a non-string topic is not extracted");

        // A container-valued `op` can never match the ping/pong verbs.
        let route = handler.route_message(r#"{"op":["ping"]}"#);
        assert!(!route.is_server_ping);
        assert!(!route.is_pong_response);
        assert_inert_route(&route);
    }

    /// Hostile bytes that are not UTF-8 never reach `route_message` as `&str`
    /// (`connection.rs:1216` substitutes `""`), so `""` is the realistic
    /// worst-case input and it must be inert.
    #[test]
    fn route_message_treats_invalid_utf8_substitution_as_inert() {
        let handler = GenericJsonHandler::new();
        assert_inert_route(&handler.route_message(""));
    }

    // ===================================================================
    // route_message / classify_message consistency
    // ===================================================================

    /// `route_message` is the single-pass replacement for `classify_message` +
    /// the extractors. If the two ever disagree about `kind`, the driver stops
    /// asking for a kind it no longer trusts — a `Response` published as an
    /// update (garbage on the book) or an `Update` consumed as a response
    /// (dropped market data). This pins the agreement per configuration arm.
    #[test]
    fn route_message_kind_agrees_with_classify_message() {
        let default_handler = GenericJsonHandler::new();
        let typed_handler = GenericJsonHandler::new().with_config(|_| typed_config());

        let frames = [
            "",
            "{",
            "[1,2,3]",
            "null",
            r#"{"op":"ping"}"#,
            r#"{"op":"pong"}"#,
            r#"{"op":"ping","req_id":"7"}"#,
            r#"{"req_id":"abc","result":"ok"}"#,
            r#"{"req_id":42,"result":null}"#,
            r#"{"req_id":null}"#,
            r#"{"req_id":[1,2]}"#,
            r#"{"topic":"trades.BTC","data":[]}"#,
            r#"{"req_id":"1","topic":"trades.BTC"}"#,
            r#"{"type":"response","id":"42","result":1}"#,
            r#"{"type":"update","id":"42","channel":"trades.BTC"}"#,
            r#"{"type":"heartbeat"}"#,
        ];

        for frame in frames {
            assert_eq!(
                default_handler.route_message(frame).kind,
                default_handler.classify_message(frame),
                "default config disagreed on {frame}"
            );
            assert_eq!(
                typed_handler.route_message(frame).kind,
                typed_handler.classify_message(frame),
                "typed config disagreed on {frame}"
            );
        }
    }

    // ===================================================================
    // extract_request_id / extract_topic
    // ===================================================================

    /// Only string and numeric ids are usable for correlation. `null`, bools,
    /// arrays and objects must yield `None` rather than a bogus id: an invented
    /// id would resolve an unrelated pending request with the wrong payload.
    #[test]
    fn extract_request_id_rejects_non_scalar_ids() {
        let handler = GenericJsonHandler::new();

        assert_eq!(
            handler
                .extract_request_id(r#"{"req_id":"abc123","result":"ok"}"#)
                .as_ref()
                .map(RequestId::as_str),
            Some("abc123")
        );
        assert_eq!(
            handler
                .extract_request_id(r#"{"req_id":7}"#)
                .as_ref()
                .map(RequestId::as_str),
            Some("7")
        );
        assert!(handler.extract_request_id(r#"{"req_id":null}"#).is_none());
        assert!(handler.extract_request_id(r#"{"req_id":true}"#).is_none());
        assert!(handler.extract_request_id(r#"{"req_id":false}"#).is_none());
        assert!(handler.extract_request_id(r#"{"req_id":[1,2]}"#).is_none());
        assert!(
            handler
                .extract_request_id(r#"{"req_id":{"a":1}}"#)
                .is_none()
        );

        // Field absent, wrong field name, malformed, and non-object documents.
        assert!(handler.extract_request_id(r#"{"result":"ok"}"#).is_none());
        assert!(handler.extract_request_id(r#"{"id":"abc"}"#).is_none());
        assert!(handler.extract_request_id("{").is_none());
        assert!(handler.extract_request_id("").is_none());
        assert!(handler.extract_request_id("[1,2,3]").is_none());
        assert!(handler.extract_request_id("null").is_none());
    }

    /// Empty-string ids are still ids. If a venue ever sends `{"req_id":""}`
    /// we must surface it rather than dropping the frame, so the discrepancy is
    /// visible instead of silent.
    #[test]
    fn extract_request_id_keeps_empty_string_id() {
        let handler = GenericJsonHandler::new();
        assert_eq!(
            handler
                .extract_request_id(r#"{"req_id":""}"#)
                .as_ref()
                .map(RequestId::as_str),
            Some("")
        );
    }

    /// A frame is classified `Response` whenever the id field merely *exists*,
    /// but only string/number ids survive extraction. When the driver receives
    /// `Response` with `request_id == None` it takes the `if let Some` miss at
    /// `connection.rs:1259` and drops the frame with no warning at all, so this
    /// shape is a silent-loss hazard worth pinning.
    #[test]
    fn route_message_classifies_scalarless_id_as_response_with_no_id() {
        let handler = GenericJsonHandler::new();

        for frame in [
            r#"{"req_id":null,"error":{"code":-1}}"#,
            r#"{"req_id":true}"#,
            r#"{"req_id":[1]}"#,
        ] {
            let route = handler.route_message(frame);
            assert_eq!(route.kind, MessageKind::Response, "frame: {frame}");
            assert!(route.request_id.is_none(), "frame: {frame}");
            assert_eq!(
                handler.classify_message(frame),
                MessageKind::Response,
                "frame: {frame}"
            );
        }
    }

    /// Topics are only taken from string fields, so a non-string topic value
    /// yields `None`. That is the safe direction: a `None` topic on an `Update`
    /// is logged and dropped (`connection.rs:1277`) rather than published under a
    /// bogus channel key.
    #[test]
    fn extract_topic_requires_a_string_field() {
        let handler = GenericJsonHandler::new();

        assert_eq!(
            handler
                .extract_topic(r#"{"topic":"trades.ETH","data":[]}"#)
                .as_ref()
                .map(Topic::as_str),
            Some("trades.ETH")
        );
        assert!(handler.extract_topic(r#"{"topic":123}"#).is_none());
        assert!(handler.extract_topic(r#"{"topic":["a"]}"#).is_none());
        assert!(handler.extract_topic(r#"{"topic":null}"#).is_none());
        assert!(handler.extract_topic(r#"{"topic":{"name":"a"}}"#).is_none());
        assert!(handler.extract_topic(r#"{"channel":"btc"}"#).is_none());
        assert!(handler.extract_topic("{").is_none());
        assert!(handler.extract_topic("").is_none());
        assert!(handler.extract_topic("[1,2,3]").is_none());
        assert!(handler.extract_topic("null").is_none());
    }

    // ===================================================================
    // is_server_ping / is_pong_response
    // ===================================================================

    /// The three states of `ping_op`: unset (never a ping), matching (a ping),
    /// and set-but-different (not a ping). Getting the third state wrong would
    /// answer every unrelated frame with a pong.
    #[test]
    fn is_server_ping_covers_all_three_ping_op_states() {
        let unset = GenericJsonHandler::new().with_config(|c| c.ping_op(None));
        assert!(!unset.is_server_ping(r#"{"op":"ping"}"#));

        let handler = GenericJsonHandler::new();
        assert!(handler.is_server_ping(r#"{"op":"ping"}"#));
        assert!(!handler.is_server_ping(r#"{"op":"pong"}"#));
        assert!(!handler.is_server_ping(r#"{"op":"subscribe"}"#));
        assert!(!handler.is_server_ping(r#"{"req_id":"ping"}"#));
        assert!(!handler.is_server_ping(r#"{"op":"PING"}"#));
        assert!(!handler.is_server_ping("{"));
        assert!(!handler.is_server_ping(""));
        assert!(!handler.is_server_ping("[1,2,3]"));

        // A venue-specific ping verb, set through the builder.
        let custom =
            GenericJsonHandler::new().with_config(|c| c.ping_op(Some("heartbeat".to_string())));
        assert!(custom.is_server_ping(r#"{"op":"heartbeat"}"#));
        assert!(!custom.is_server_ping(r#"{"op":"ping"}"#));
    }

    /// Same three states for `pong_op`. A non-string `op` can never match, so a
    /// venue sending `{"op": 1}` must not clear our liveness flag.
    #[test]
    fn is_pong_response_covers_all_three_pong_op_states() {
        let unset = GenericJsonHandler::new().with_config(|_| typed_config());
        assert!(!unset.is_pong_response(r#"{"op":"pong"}"#));

        let handler = GenericJsonHandler::new();
        assert!(handler.is_pong_response(r#"{"op":"pong"}"#));
        assert!(!handler.is_pong_response(r#"{"op":"ping"}"#));
        assert!(!handler.is_pong_response(r#"{"op":"PONG"}"#));
        assert!(!handler.is_pong_response(r#"{"result":"pong"}"#));
        assert!(!handler.is_pong_response(r#"{"op":null}"#));
        assert!(!handler.is_pong_response("{"));
        assert!(!handler.is_pong_response(""));
        assert!(!handler.is_pong_response("[1,2,3]"));
    }

    // ===================================================================
    // Message builders
    // ===================================================================

    /// A non-empty subscribe frame must carry the operation verb, the request id
    /// and every topic verbatim: dropping a topic silently narrows the stream
    /// (an order book subscription without the symbol) and produces a live feed
    /// that looks healthy but is missing an instrument.
    #[test]
    fn build_subscribe_emits_op_id_and_all_topics() {
        let handler = GenericJsonHandler::new();
        let message = handler.build_subscribe(
            &[Topic::new("orderbook.BTC"), Topic::new("trades.ETH")],
            RequestId::from("req1"),
        );
        assert!(message.is_text(), "subscribe must go out as a text frame");
        assert_eq!(
            json_of(&message),
            serde_json::json!({
                "op": "subscribe",
                "req_id": "req1",
                "args": ["orderbook.BTC", "trades.ETH"],
            })
        );
    }

    /// An empty topic list still produces one frame with an empty `args` array.
    /// Pinned because it is a venue-visible protocol error in practice: the
    /// caller is responsible for filtering empty batches *before* calling in.
    #[test]
    fn build_subscribe_with_empty_topics_still_emits_one_frame() {
        let handler = GenericJsonHandler::new();
        let message = handler.build_subscribe(&[], RequestId::from("req1"));
        assert_eq!(
            json_of(&message),
            serde_json::json!({"op": "subscribe", "req_id": "req1", "args": []})
        );
    }

    /// Unsubscribe mirrors subscribe but with the unsubscribe verb, and an empty
    /// list behaves the same way. Duplicate topics are passed through unchanged —
    /// the handler does not de-duplicate, so the caller owns that.
    #[test]
    fn build_unsubscribe_emits_op_id_and_all_topics() {
        let handler = GenericJsonHandler::new();
        let message = handler.build_unsubscribe(
            &[Topic::new("orderbook.BTC"), Topic::new("orderbook.BTC")],
            RequestId::from("req9"),
        );
        assert_eq!(
            json_of(&message),
            serde_json::json!({
                "op": "unsubscribe",
                "req_id": "req9",
                "args": ["orderbook.BTC", "orderbook.BTC"],
            })
        );

        let message = handler.build_unsubscribe(&[], RequestId::from("req9"));
        assert_eq!(
            json_of(&message),
            serde_json::json!({"op": "unsubscribe", "req_id": "req9", "args": []})
        );
    }

    /// LIMITATION, PINNED: the builders always write the topic list into a
    /// hardcoded `"args"` key (`generic_json.rs:270`) while `extract_topic`
    /// reads `config.topic_field`. So a venue configured with
    /// `topic_field("channel")` cannot round-trip a subscribe frame, and
    /// re-reading our own outgoing frame yields `None`. Worth locking down so a
    /// future "fix" has to consciously deal with the wire compatibility impact.
    #[test]
    fn build_subscribe_ignores_configured_topic_field() {
        let handler = GenericJsonHandler::new().with_config(|c| c.topic_field("channel"));
        let message = handler.build_subscribe(&[Topic::new("btc@depth")], RequestId::from("r1"));
        let json = json_of(&message);
        assert_eq!(json["args"], serde_json::json!(["btc@depth"]));
        assert!(
            json.get("channel").is_none(),
            "builder writes to the hardcoded `args` key"
        );
        assert!(
            handler
                .extract_topic(message.as_text().expect("text frame"))
                .is_none(),
            "outgoing subscribe frame is not re-readable through `extract_topic`"
        );
    }

    /// Renaming `operation_field`, `subscribe_op` or `request_id_field` must be
    /// reflected in the emitted frame, otherwise the venue silently ignores our
    /// subscriptions and the stream stays empty.
    #[test]
    fn build_subscribe_honours_custom_field_names() {
        let handler = GenericJsonHandler::new().with_config(|c| {
            c.operation_field("action")
                .subscribe_op("sub")
                .request_id_field("cid")
        });
        let message = handler.build_subscribe(&[Topic::new("a")], RequestId::from("7"));
        assert_eq!(
            json_of(&message),
            serde_json::json!({"action": "sub", "cid": "7", "args": ["a"]})
        );

        let message = handler.build_unsubscribe(&[Topic::new("a")], RequestId::from("7"));
        assert_eq!(
            json_of(&message),
            serde_json::json!({"action": "unsubscribe", "args": ["a"], "cid": "7"})
        );
    }

    /// `build_ping` emits the bare verb and nothing else, and returns `None`
    /// when `ping_op` is unset. The `None` arm is what makes the driver fall
    /// back to WebSocket-level control-frame pings.
    #[test]
    fn build_ping_emits_bare_op_and_opts_out_when_unset() {
        let handler = GenericJsonHandler::new();
        let ping = handler.build_ping().expect("default config has a ping op");
        assert!(ping.is_text());
        // Single-key frame, so the exact wire text is asserted: venues match on the
        // literal verb.
        assert_eq!(ping.as_text(), Some(r#"{"op":"ping"}"#));

        let unset = GenericJsonHandler::new().with_config(|c| c.ping_op(None));
        assert!(unset.build_ping().is_none());
    }

    /// `build_pong` is the exact inverse of `build_ping` for the `pong_op` verb.
    /// The payload is deliberately ignored (`generic_json.rs:299`) — pinned here
    /// because venues that put a nonce/timestamp in their ping and expect it
    /// echoed will see it dropped.
    #[test]
    fn build_pong_ignores_ping_payload() {
        let handler = GenericJsonHandler::new();
        let pong = handler
            .build_pong(b"ts=1700000000&nonce=abc")
            .expect("default config has a pong op");
        assert_eq!(pong.as_text(), Some(r#"{"op":"pong"}"#));

        // Empty and arbitrary binary payloads produce the same frame.
        assert_eq!(
            handler.build_pong(&[]).expect("pong op set").as_text(),
            Some(r#"{"op":"pong"}"#)
        );
        assert_eq!(
            handler
                .build_pong(&[0xff, 0x00])
                .expect("pong op set")
                .as_text(),
            Some(r#"{"op":"pong"}"#)
        );
    }

    /// The ping/pong verbs must be emitted under the configured operation field,
    /// otherwise the venue cannot match them to its own heartbeat.
    #[test]
    fn build_ping_and_pong_honour_custom_operation_field() {
        let handler = GenericJsonHandler::new().with_config(|c| c.operation_field("event"));
        assert_eq!(
            handler.build_ping().expect("ping op set").as_text(),
            Some(r#"{"event":"ping"}"#)
        );
        assert_eq!(
            handler.build_pong(b"x").expect("pong op set").as_text(),
            Some(r#"{"event":"pong"}"#)
        );
    }

    // ===================================================================
    // inject_request_id
    // ===================================================================

    /// Injecting into a JSON object sets the configured id field and leaves the
    /// rest of the payload untouched, including nested structures.
    #[test]
    fn inject_request_id_sets_configured_field_and_preserves_payload() {
        let handler = GenericJsonHandler::new();
        let message = handler.inject_request_id(
            WsMessage::text(r#"{"op":"order","params":{"symbol":"BTCUSDT","qty":"1"},"nonce":7}"#),
            &RequestId::from("rid-1"),
        );
        assert_eq!(
            json_of(&message),
            serde_json::json!({
                "op": "order",
                "params": {"symbol": "BTCUSDT", "qty": "1"},
                "nonce": 7,
                "req_id": "rid-1",
            })
        );
    }

    /// An existing id is overwritten, not appended: two ids in one frame would
    /// let the venue echo back the stale one and leave our pending request
    /// hanging until it times out.
    #[test]
    fn inject_request_id_overwrites_existing_id() {
        let handler = GenericJsonHandler::new();
        let message = handler.inject_request_id(
            WsMessage::text(r#"{"op":"order","req_id":"stale"}"#),
            &RequestId::from("fresh"),
        );
        let json = json_of(&message);
        assert_eq!(json["req_id"], serde_json::json!("fresh"));
        assert_eq!(json.as_object().expect("object").len(), 2);
    }

    /// Non-object JSON documents are re-serialized rather than rejected, which
    /// normalises whitespace. Harmless here, but pinned because it means
    /// `inject_request_id` is not byte-preserving for valid non-object JSON.
    #[test]
    fn inject_request_id_passes_non_object_json_through() {
        let handler = GenericJsonHandler::new();
        let id = RequestId::from("rid-1");

        let message = handler.inject_request_id(WsMessage::text("[1,   2,3]"), &id);
        assert_eq!(message.as_text(), Some("[1,2,3]"));

        let message = handler.inject_request_id(WsMessage::text("42"), &id);
        assert_eq!(message.as_text(), Some("42"));

        let message = handler.inject_request_id(WsMessage::text("null"), &id);
        assert_eq!(message.as_text(), Some("null"));
    }

    /// Unparseable text and non-UTF-8 bytes must be returned byte-for-byte.
    /// Any rewriting here would corrupt a signed request body — an HMAC over the
    /// original bytes would no longer verify.
    #[test]
    fn inject_request_id_preserves_unparseable_payloads_byte_for_byte() {
        let handler = GenericJsonHandler::new();
        let id = RequestId::from("rid-1");

        let message = handler.inject_request_id(WsMessage::text("not json at all"), &id);
        assert_eq!(message.as_text(), Some("not json at all"));
        assert_eq!(message.as_bytes(), b"not json at all");

        let message = handler.inject_request_id(WsMessage::text("{oops"), &id);
        assert_eq!(message.as_bytes(), b"{oops");

        let raw = vec![0xff_u8, 0xfe, 0x00, b'{'];
        let message = handler.inject_request_id(WsMessage::text(raw.clone()), &id);
        assert_eq!(
            message.as_bytes(),
            raw.as_slice(),
            "invalid UTF-8 payload must not be rewritten"
        );
        assert!(message.as_text().is_none());
    }

    /// A binary frame is returned untouched: injecting a JSON id into a
    /// compressed or protobuf body would corrupt it.
    #[test]
    fn inject_request_id_returns_binary_frames_untouched() {
        let handler = GenericJsonHandler::new();
        let payload = vec![0x1f_u8, 0x8b, 0x08, 0x00];
        let message =
            handler.inject_request_id(WsMessage::binary(payload.clone()), &RequestId::from("r"));
        assert!(message.is_binary());
        assert_eq!(message.as_bytes(), payload.as_slice());
    }

    // ===================================================================
    // Properties: `route_message` is total on hostile input
    // ===================================================================

    /// Field names that actually drive `GenericJsonHandler` routing, plus decoys
    /// for the customised-config arms.
    fn arb_field_name() -> impl Strategy<Value = String> {
        prop_oneof![
            Just("op".to_string()),
            Just("req_id".to_string()),
            Just("id".to_string()),
            Just("topic".to_string()),
            Just("channel".to_string()),
            Just("type".to_string()),
            Just("result".to_string()),
            Just("error".to_string()),
            Just("data".to_string()),
        ]
    }

    /// JSON source text for one field value, covering every shape the extractors
    /// have to reject as well as the ones they accept.
    fn arb_field_value() -> impl Strategy<Value = String> {
        prop_oneof![
            Just("\"ping\"".to_string()),
            Just("\"pong\"".to_string()),
            Just("\"subscribe\"".to_string()),
            Just("\"response\"".to_string()),
            Just("\"update\"".to_string()),
            Just("\"\"".to_string()),
            Just("1".to_string()),
            Just("-7".to_string()),
            Just("1.5".to_string()),
            Just("null".to_string()),
            Just("true".to_string()),
            Just("false".to_string()),
            Just("[]".to_string()),
            Just("[1,2]".to_string()),
            Just("{}".to_string()),
            Just(r#"{"a":1}"#.to_string()),
            any::<String>().prop_map(|s| Value::String(s).to_string()),
        ]
    }

    /// Well-formed JSON object text built from routing-relevant field names.
    fn arb_json_object_text() -> impl Strategy<Value = String> {
        prop::collection::vec((arb_field_name(), arb_field_value()), 0..6).prop_map(|fields| {
            let mut map: serde_json::Map<String, Value> = serde_json::Map::new();
            for (name, raw) in fields {
                let value: Value = serde_json::from_str(&raw)
                    .expect("generator only emits valid JSON field values");
                map.insert(name, value);
            }
            Value::Object(map).to_string()
        })
    }

    proptest! {
        /// `route_message` runs on every inbound frame from every venue, on text
        /// this process does not control. It must be total: no input may panic,
        /// and anything `serde_json` rejects must land on the inert default route
        /// rather than a half-populated one.
        #[test]
        fn prop_route_message_is_total_on_arbitrary_text(raw in ".{0,200}") {
            let handler = GenericJsonHandler::new();
            let route = handler.route_message(&raw);

            if serde_json::from_str::<Value>(&raw).is_err() {
                assert_inert_route(&route);
            }
            prop_assert_eq!(&route.kind, &handler.classify_message(&raw));
        }

        /// Same totality requirement under the customised configuration, where
        /// the explicit-type arm and the `pong_op: None` arm add branches that
        /// must also stay total.
        #[test]
        fn prop_route_message_is_total_with_custom_config(
            raw in ".{0,200}",
            id_field in prop_oneof![Just("req_id"), Just("id"), Just("corr")],
            topic_field in prop_oneof![Just("topic"), Just("channel"), Just("stream")],
            op_field in prop_oneof![Just("op"), Just("action"), Just("event")],
        ) {
            let handler = GenericJsonHandler::new().with_config(|c| {
                c.request_id_field(id_field).topic_field(topic_field).operation_field(op_field)
            });
            let route = handler.route_message(&raw);

            if serde_json::from_str::<Value>(&raw).is_err() {
                assert_inert_route(&route);
            }
            prop_assert_eq!(&route.kind, &handler.classify_message(&raw));
        }

        /// The single-pass route and the individual extractors must produce the
        /// same ids and topics. `FrameRoute` replaced repeated decoding in the
        /// driver; if the two paths drifted, a pending request would be resolved
        /// under a different id than the one extracted on the slow path.
        #[test]
        fn prop_route_extractors_match_the_slow_path(
            raw in ".{0,200}",
            id_field in prop_oneof![Just("req_id"), Just("id")],
            topic_field in prop_oneof![Just("topic"), Just("channel")],
        ) {
            let handler =
                GenericJsonHandler::new().with_config(|c| c.request_id_field(id_field).topic_field(topic_field));
            let route = handler.route_message(&raw);
            prop_assert_eq!(&route.request_id, &handler.extract_request_id(&raw));
            prop_assert_eq!(&route.topic, &handler.extract_topic(&raw));
        }

        /// Well-formed venue frames must never panic, and the invariants the driver
        /// depends on must hold: a frame is a ping or a pong at most, the two are
        /// mutually exclusive, `should_reconnect` is never set, and the
        /// single-pass route always agrees with `classify_message`.
        ///
        /// The last invariant is the one that matters most: `route_message`
        /// replaced re-decoding the payload per accessor, so the driver now
        /// trusts its `kind` exclusively. If the two paths ever disagreed, a
        /// market-data update would be published as an order-book response or
        /// vice versa.
        #[test]
        fn prop_route_message_invariants_hold_for_well_formed_objects(
            raw in arb_json_object_text(),
            type_field in prop_oneof![Just("type"), Just("kind")],
            response_type in prop_oneof![Just("response"), Just("result"), Just("ack")],
            update_type in prop_oneof![Just("update"), Just("data"), Just("book")],
        ) {
            let config = GenericJsonConfig {
                request_id_field: "req_id".to_string(),
                topic_field: "topic".to_string(),
                operation_field: "op".to_string(),
                subscribe_op: "subscribe".to_string(),
                unsubscribe_op: "unsubscribe".to_string(),
                ping_op: Some("ping".to_string()),
                pong_op: Some("pong".to_string()),
                type_field: Some(type_field.to_string()),
                response_type: Some(response_type.to_string()),
                update_type: Some(update_type.to_string()),
            };
            let handler = GenericJsonHandler::new().with_config(move |_| config);

            let route = handler.route_message(&raw);
            prop_assert!(!(route.is_server_ping && route.is_pong_response));
            prop_assert!(!route.should_reconnect);
            prop_assert_eq!(&route.kind, &handler.classify_message(&raw));

            // Silent-drop hazard: a frame classified `Response` whose id is not
            // a string or number is unresolvable, and `connection.rs:1259`
            // discards it without a warning. Whenever the id field holds a
            // non-scalar, the route must therefore report no id at all rather
            // than a fabricated one.
            if serde_json::from_str::<Value>(&raw)
                .ok()
                .and_then(|json| json.get("req_id").cloned())
                .is_some_and(|id| !matches!(id, Value::String(_) | Value::Number(_)))
            {
                prop_assert!(route.request_id.is_none());
            }
        }

        /// Builders must never emit a frame the venue cannot parse, and the topic
        /// list must survive verbatim including the empty-list case.
        #[test]
        fn prop_build_subscribe_round_trips_topics(topics in prop::collection::vec(any::<String>(), 0..8)) {
            let handler = GenericJsonHandler::new();
            let topics: Vec<Topic> = topics.into_iter().map(Topic::new).collect();
            let request_id = RequestId::from("rid");

            let subscribe = json_of(&handler.build_subscribe(&topics, request_id.clone()));
            let unsubscribe = json_of(&handler.build_unsubscribe(&topics, request_id));

            let expected =
                Value::Array(topics.iter().map(|topic| Value::from(topic.as_str())).collect());
            prop_assert_eq!(&subscribe["args"], &expected);
            prop_assert_eq!(&unsubscribe["args"], &expected);
            prop_assert_eq!(&subscribe["op"], &Value::from("subscribe"));
            prop_assert_eq!(&unsubscribe["op"], &Value::from("unsubscribe"));
            prop_assert_eq!(&subscribe["req_id"], &Value::from("rid"));
            prop_assert_eq!(&unsubscribe["req_id"], &Value::from("rid"));
        }

        /// Injecting an id into any JSON object must be idempotent for the id
        /// value and must not remove pre-existing keys: an order payload that
        /// lost a field during signing/injection would be rejected by the venue.
        #[test]
        fn prop_inject_request_id_never_drops_keys(raw in arb_json_object_text(), id in "[a-z0-9]{1,24}") {
            let handler = GenericJsonHandler::new();
            let before: Value = serde_json::from_str(&raw).expect("generator emits valid JSON");
            let request_id = RequestId::from(id.as_str());

            let message = handler.inject_request_id(WsMessage::text(raw), &request_id);
            let after = json_of(&message);

            for (key, value) in before.as_object().expect("generator emits objects") {
                if key == "req_id" {
                    continue;
                }
                prop_assert_eq!(after.get(key), Some(value));
            }
            prop_assert_eq!(&after["req_id"], &Value::from(request_id.as_str()));

            // Re-injecting with the same id is a no-op on the payload contents.
            let twice = json_of(&handler.inject_request_id(message, &request_id));
            prop_assert_eq!(&twice, &after);
        }
    }
}
