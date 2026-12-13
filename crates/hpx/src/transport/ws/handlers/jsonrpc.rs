//! JSON-RPC 2.0 protocol handler.
//!
//! Implements the JSON-RPC 2.0 specification for WebSocket communication.
//! See: <https://www.jsonrpc.org/specification>

use serde_json::Value;

use crate::transport::ws::{
    protocol::{ProtocolHandler, WsMessage},
    types::{MessageKind, RequestId, Topic},
};

/// JSON-RPC 2.0 protocol handler.
///
/// Handles messages following the JSON-RPC 2.0 specification:
/// - Requests: `{"jsonrpc": "2.0", "method": "...", "params": ..., "id": ...}`
/// - Responses: `{"jsonrpc": "2.0", "result": ..., "id": ...}`
/// - Notifications: `{"jsonrpc": "2.0", "method": "...", "params": ...}` (no id)
///
/// # Example
///
/// ```rust,ignore
/// use hpx::transport::ws::handlers::JsonRpcHandler;
///
/// let handler = JsonRpcHandler::new()
///     .subscription_method("subscribe")
///     .unsubscription_method("unsubscribe");
/// ```
#[derive(Debug)]
pub struct JsonRpcHandler {
    /// Method name for subscriptions.
    subscribe_method: String,
    /// Method name for unsubscriptions.
    unsubscribe_method: String,
    /// Field in notifications that contains the topic/channel.
    topic_field: String,
}

impl JsonRpcHandler {
    /// Create a new JSON-RPC handler with default settings.
    pub fn new() -> Self {
        Self {
            subscribe_method: "subscribe".to_string(),
            unsubscribe_method: "unsubscribe".to_string(),
            topic_field: "subscription".to_string(),
        }
    }

    /// Set the subscription method name.
    pub fn subscription_method(mut self, method: impl Into<String>) -> Self {
        self.subscribe_method = method.into();
        self
    }

    /// Set the unsubscription method name.
    pub fn unsubscription_method(mut self, method: impl Into<String>) -> Self {
        self.unsubscribe_method = method.into();
        self
    }

    /// Set the topic field name in notifications.
    pub fn topic_field(mut self, field: impl Into<String>) -> Self {
        self.topic_field = field.into();
        self
    }

    /// Parse JSON message.
    fn parse_json(message: &str) -> Option<Value> {
        serde_json::from_str(message).ok()
    }

    /// Check if this is a valid JSON-RPC 2.0 message.
    fn is_jsonrpc(json: &Value) -> bool {
        json.get("jsonrpc").and_then(|v| v.as_str()) == Some("2.0")
    }
}

impl Default for JsonRpcHandler {
    fn default() -> Self {
        Self::new()
    }
}

impl ProtocolHandler for JsonRpcHandler {
    fn classify_message(&self, message: &str) -> MessageKind {
        let Some(json) = Self::parse_json(message) else {
            return MessageKind::Unknown;
        };

        if !Self::is_jsonrpc(&json) {
            return MessageKind::Unknown;
        }

        // Has "id" and ("result" or "error") -> Response
        if json.get("id").is_some() && (json.get("result").is_some() || json.get("error").is_some())
        {
            return MessageKind::Response;
        }

        // Has "method" but no "id" -> Notification (Update)
        if json.get("method").is_some() && json.get("id").is_none() {
            return MessageKind::Update;
        }

        MessageKind::Control
    }

    fn extract_request_id(&self, message: &str) -> Option<RequestId> {
        let json = Self::parse_json(message)?;
        let id = json.get("id")?;

        let id_str = match id {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            Value::Null => return None,
            _ => return None,
        };

        Some(RequestId::from(id_str))
    }

    fn extract_topic(&self, message: &str) -> Option<Topic> {
        let json = Self::parse_json(message)?;

        // Try params.subscription first
        if let Some(params) = json.get("params")
            && let Some(topic) = params.get(&self.topic_field).and_then(|v| v.as_str())
        {
            return Some(Topic::new(topic));
        }

        // Try method name as topic for notifications
        if let Some(method) = json.get("method").and_then(|v| v.as_str()) {
            return Some(Topic::new(method));
        }

        None
    }

    fn build_subscribe(&self, topics: &[Topic], request_id: RequestId) -> WsMessage {
        let params: Vec<&str> = topics.iter().map(|t| t.as_str()).collect();

        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "id": request_id.as_str(),
            "method": self.subscribe_method,
            "params": params,
        });

        WsMessage::text(msg.to_string())
    }

    fn build_unsubscribe(&self, topics: &[Topic], request_id: RequestId) -> WsMessage {
        let params: Vec<&str> = topics.iter().map(|t| t.as_str()).collect();

        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "id": request_id.as_str(),
            "method": self.unsubscribe_method,
            "params": params,
        });

        WsMessage::text(msg.to_string())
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
            map.insert("id".to_string(), Value::String(request_id.to_string()));
            // Ensure jsonrpc version is set
            map.entry("jsonrpc")
                .or_insert(Value::String("2.0".to_string()));
        }

        WsMessage::text(json.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parse a builder output back into JSON so wire payloads can be compared
    /// structurally. `serde_json::Map` is `BTreeMap`-backed in this crate (no
    /// `preserve_order` feature), so key order is not part of the contract; the
    /// contents are.
    fn json_of(message: &WsMessage) -> Value {
        let text = message
            .as_text()
            .expect("builder output must be a valid UTF-8 text frame");
        serde_json::from_str(text).expect("builder output must be valid JSON")
    }

    /// A JSON-RPC envelope is only considered when `jsonrpc` is the exact
    /// string `"2.0"`. Anything else is `Unknown`, which the driver surfaces as
    /// a raw event instead of consuming it. Missing the `"2.0"` check would let
    /// a venue's unrelated JSON control frame be answered as if it were a
    /// correlated response.
    #[test]
    fn classify_message_requires_the_exact_jsonrpc_2_0_marker() {
        let handler = JsonRpcHandler::new();

        // Version must match exactly: wrong string, wrong format, wrong type.
        assert_eq!(
            handler.classify_message(r#"{"jsonrpc":"1.0","id":"1","result":1}"#),
            MessageKind::Unknown
        );
        assert_eq!(
            handler.classify_message(r#"{"jsonrpc":"2.1","id":"1","result":1}"#),
            MessageKind::Unknown
        );
        assert_eq!(
            handler.classify_message(r#"{"jsonrpc":2.0,"id":"1","result":1}"#),
            MessageKind::Unknown
        );
        assert_eq!(
            handler.classify_message(r#"{"jsonrpc":null,"id":"1","result":1}"#),
            MessageKind::Unknown
        );

        // Well-formed JSON that is simply not JSON-RPC.
        assert_eq!(
            handler.classify_message(r#"{"id":"1","result":1}"#),
            MessageKind::Unknown
        );
        assert_eq!(
            handler.classify_message(r#"{"method":"orderbook","params":{}}"#),
            MessageKind::Unknown
        );

        // Valid JSON-RPC documents of the wrong shape still reach the version gate.
        assert_eq!(handler.classify_message("[1,2,3]"), MessageKind::Unknown);
        assert_eq!(handler.classify_message("null"), MessageKind::Unknown);
        assert_eq!(handler.classify_message("42"), MessageKind::Unknown);
    }

    /// Malformed and non-UTF-8-substituted payloads must classify as `Unknown`
    /// without panicking, and must not yield a phantom id or topic. The driver
    /// calls these on every inbound frame, so they have to be total on hostile
    /// input. The lone-surrogate escape is rejected by `serde_json` outright,
    /// which is the realistic shape of a corrupted venue frame.
    #[test]
    fn classify_message_malformed_json_never_panics() {
        let handler = JsonRpcHandler::new();
        let frames = [
            "",
            "   ",
            "{",
            r#"{"jsonrpc":"2.0","#,
            "[1,2",
            r#"{"a":"\uD800"}"#,
            "hello",
            r#"{"a":"#,
            r#"{"jsonrpc":"2.0","id":"1","result":1"#,
            r#""\uD83D"#,
            "{\"a\":\"\\x41\"}",
        ];
        for frame in frames {
            assert_eq!(
                handler.classify_message(frame),
                MessageKind::Unknown,
                "frame: {frame:?}"
            );
            assert!(
                handler.extract_request_id(frame).is_none(),
                "frame: {frame:?}"
            );
            assert!(handler.extract_topic(frame).is_none(), "frame: {frame:?}");
        }
    }

    /// Valid JSON that is not an object must also be inert. `Value::get` with a
    /// string index on a non-object yields `None`, so none of the field lookups
    /// can match and nothing is routed.
    #[test]
    fn classify_message_non_object_json_is_unknown() {
        let handler = JsonRpcHandler::new();
        for frame in ["[1,2,3]", "null", "true", "42", r#""hello""#, r#"{"a":1}"#] {
            assert_eq!(
                handler.classify_message(frame),
                MessageKind::Unknown,
                "frame: {frame}"
            );
            assert!(
                handler.extract_request_id(frame).is_none(),
                "frame: {frame}"
            );
            assert!(handler.extract_topic(frame).is_none(), "frame: {frame}");
        }
    }

    /// `"result": null` is a *present* result, so a response carrying a null
    /// payload must still be routed to the pending request. Confusing "present
    /// but null" with "absent" would make every venue reply to a cancellation or
    /// a null-valued query hang until it times out.
    #[test]
    fn classify_message_null_result_is_still_a_response() {
        let handler = JsonRpcHandler::new();
        assert_eq!(
            handler.classify_message(r#"{"jsonrpc":"2.0","id":"1","result":null}"#),
            MessageKind::Response
        );
        assert_eq!(
            handler.classify_message(r#"{"jsonrpc":"2.0","id":"1","error":null}"#),
            MessageKind::Response
        );
    }

    /// SURPRISE, PINNED: a JSON-RPC *request* (method **and** id) is classified
    /// `Control`, not `Response` — `jsonrpc.rs:100` only treats `method` without
    /// `id` as an update. `Control` means "log and process", so a server-issued
    /// request (which the spec requires us to answer or reject with
    /// MethodNotFound) is silently dropped and the venue may close the socket.
    /// Our own echoed subscribe requests land here too, which is harmless.
    #[test]
    fn classify_message_request_with_id_is_control_not_response() {
        let handler = JsonRpcHandler::new();

        let request =
            r#"{"jsonrpc":"2.0","method":"subscribe","params":{"subscription":"a"},"id":"1"}"#;
        assert_eq!(handler.classify_message(request), MessageKind::Control);

        // A notification is the same frame without the id: that *is* an Update.
        let notification =
            r#"{"jsonrpc":"2.0","method":"subscribe","params":{"subscription":"a"}}"#;
        assert_eq!(handler.classify_message(notification), MessageKind::Update);
    }

    /// A JSON-RPC frame that is neither response, notification nor request is
    /// `Control` — the catch-all for malformed-but-parseable envelopes. That is
    /// the safe bucket: the driver logs and surfaces it instead of resolving a
    /// pending request from it. Note `id: null` lands here too, because
    /// `jsonrpc.rs:100` requires `id` to be *absent* to count as a notification.
    #[test]
    fn classify_message_bare_envelope_is_control() {
        let handler = JsonRpcHandler::new();

        assert_eq!(
            handler.classify_message(r#"{"jsonrpc":"2.0"}"#),
            MessageKind::Control
        );
        assert_eq!(
            handler.classify_message(r#"{"jsonrpc":"2.0","id":"1"}"#),
            MessageKind::Control
        );
        assert_eq!(
            handler.classify_message(r#"{"jsonrpc":"2.0","id":null}"#),
            MessageKind::Control
        );
        assert_eq!(
            handler.classify_message(r#"{"jsonrpc":"2.0","result":1}"#),
            MessageKind::Control
        );

        // A method with no id IS a notification by spec, so it is an `Update`
        // and must reach subscribers rather than being logged as control.
        assert_eq!(
            handler.classify_message(r#"{"jsonrpc":"2.0","method":"ping"}"#),
            MessageKind::Update
        );
    }

    /// Only string and numeric ids are usable for correlation. `null`, bools,
    /// arrays and objects must yield `None` instead of a fabricated id, which
    /// would resolve an unrelated pending request with the wrong payload.
    #[test]
    fn extract_request_id_accepts_only_scalars() {
        let handler = JsonRpcHandler::new();

        assert_eq!(
            handler
                .extract_request_id(r#"{"jsonrpc":"2.0","id":"req123","result":{}}"#)
                .as_ref()
                .map(RequestId::as_str),
            Some("req123")
        );
        assert_eq!(
            handler
                .extract_request_id(r#"{"jsonrpc":"2.0","id":42}"#)
                .as_ref()
                .map(RequestId::as_str),
            Some("42")
        );
        assert_eq!(
            handler
                .extract_request_id(r#"{"jsonrpc":"2.0","id":-1}"#)
                .as_ref()
                .map(RequestId::as_str),
            Some("-1")
        );
        assert_eq!(
            handler
                .extract_request_id(r#"{"jsonrpc":"2.0","id":1.5}"#)
                .as_ref()
                .map(RequestId::as_str),
            Some("1.5")
        );

        assert!(
            handler
                .extract_request_id(r#"{"jsonrpc":"2.0","id":null,"result":1}"#)
                .is_none()
        );
        assert!(
            handler
                .extract_request_id(r#"{"jsonrpc":"2.0","id":true}"#)
                .is_none()
        );
        assert!(
            handler
                .extract_request_id(r#"{"jsonrpc":"2.0","id":false}"#)
                .is_none()
        );
        assert!(
            handler
                .extract_request_id(r#"{"jsonrpc":"2.0","id":[1,2]}"#)
                .is_none()
        );
        assert!(
            handler
                .extract_request_id(r#"{"jsonrpc":"2.0","id":{"n":1}}"#)
                .is_none()
        );

        // Field absent, wrong field name, malformed, and non-object documents.
        assert!(
            handler
                .extract_request_id(r#"{"jsonrpc":"2.0","result":1}"#)
                .is_none()
        );
        assert!(handler.extract_request_id(r#"{"req_id":"x"}"#).is_none());
        assert!(handler.extract_request_id("[1,2,3]").is_none());
        assert!(handler.extract_request_id("null").is_none());
    }

    /// The `params.{topic_field}` branch is the only one that can distinguish two
    /// instruments updated by the same method. Getting it wrong collapses every
    /// symbol into a single channel key and cross-contaminates order books.
    #[test]
    fn extract_topic_prefers_the_params_subscription_field() {
        let handler = JsonRpcHandler::new();

        assert_eq!(
            handler
                .extract_topic(r#"{"jsonrpc":"2.0","method":"subscription","params":{"subscription":"trades.BTC"}}"#)
                .as_ref()
                .map(Topic::as_str),
            Some("trades.BTC")
        );

        // The topic field wins over the method name even when the method is a
        // better-looking value.
        assert_eq!(
            handler
                .extract_topic(
                    r#"{"jsonrpc":"2.0","method":"update","params":{"subscription":"depth.ETH"}}"#
                )
                .as_ref()
                .map(Topic::as_str),
            Some("depth.ETH")
        );

        // A configured topic field is honoured.
        let custom = JsonRpcHandler::new().topic_field("channel");
        assert_eq!(
            custom
                .extract_topic(
                    r#"{"jsonrpc":"2.0","method":"update","params":{"channel":"btc@depth"}}"#
                )
                .as_ref()
                .map(Topic::as_str),
            Some("btc@depth")
        );
        assert_eq!(
            custom
                .extract_topic(
                    r#"{"jsonrpc":"2.0","method":"update","params":{"subscription":"a"}}"#
                )
                .as_ref()
                .map(Topic::as_str),
            Some("update"),
            "a field the config does not name must fall back to the method"
        );
    }

    /// Non-string `params.{topic_field}` values fall through to the method-name
    /// fallback instead of producing a bogus topic. Pinning this documents that a
    /// numeric subscription id is silently re-routed by method name.
    #[test]
    fn extract_topic_falls_back_to_method_for_non_string_params() {
        let handler = JsonRpcHandler::new();

        // Present but wrong type.
        assert_eq!(
            handler
                .extract_topic(r#"{"jsonrpc":"2.0","method":"update","params":{"subscription":7}}"#)
                .as_ref()
                .map(Topic::as_str),
            Some("update")
        );
        // `params` of the wrong shape entirely.
        assert_eq!(
            handler
                .extract_topic(r#"{"jsonrpc":"2.0","method":"update","params":["a","b"]}"#)
                .as_ref()
                .map(Topic::as_str),
            Some("update")
        );
        assert_eq!(
            handler
                .extract_topic(r#"{"jsonrpc":"2.0","method":"update","params":null}"#)
                .as_ref()
                .map(Topic::as_str),
            Some("update")
        );
        // `params` missing entirely.
        assert_eq!(
            handler
                .extract_topic(r#"{"jsonrpc":"2.0","method":"orderbook.update"}"#)
                .as_ref()
                .map(Topic::as_str),
            Some("orderbook.update")
        );
        // A non-string method cannot yield a topic either.
        assert_eq!(
            handler
                .extract_topic(r#"{"jsonrpc":"2.0","method":42,"params":{}}"#)
                .as_ref()
                .map(Topic::as_str),
            None
        );
    }

    /// HAZARD, PINNED: the method-name fallback means *every* notification that
    /// lacks `params.{topic_field}` collapses onto one topic per method. Two
    /// instruments pushed as `{"method":"orderbook.update"}` are indistinguishable,
    /// so subscribers would receive interleaved books with no way to tell them
    /// apart. Handlers for such venues must override `extract_topic`.
    #[test]
    fn extract_topic_method_fallback_collapses_venueless_notifications() {
        let handler = JsonRpcHandler::new();

        let btc = handler.extract_topic(r#"{"jsonrpc":"2.0","method":"orderbook.update"}"#);
        let eth = handler.extract_topic(r#"{"jsonrpc":"2.0","method":"orderbook.update","seq":2}"#);
        assert_eq!(btc, eth, "both frames collapse onto the same topic");

        // And a response carries no topic at all.
        assert!(
            handler
                .extract_topic(r#"{"jsonrpc":"2.0","id":"1","result":{"depth":[]}}"#)
                .is_none()
        );
    }

    /// A subscribe frame must carry the JSON-RPC envelope, the configured method,
    /// the request id and every topic. Silently dropping one topic narrows the
    /// stream while leaving it looking healthy.
    #[test]
    fn build_subscribe_emits_full_envelope_with_all_topics() {
        let handler = JsonRpcHandler::new();
        let message = handler.build_subscribe(
            &[Topic::new("trades.BTC"), Topic::new("trades.ETH")],
            RequestId::from("r1"),
        );
        assert!(message.is_text(), "subscribe must go out as a text frame");
        assert_eq!(
            json_of(&message),
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": "r1",
                "method": "subscribe",
                "params": ["trades.BTC", "trades.ETH"],
            })
        );
    }

    /// Unsubscribe mirrors subscribe, and an empty topic list still produces one
    /// frame with an empty `params` array. Some venues reject that outright, so
    /// the caller owns filtering empty batches.
    #[test]
    fn build_unsubscribe_and_empty_topic_lists() {
        let handler = JsonRpcHandler::new();

        let message = handler.build_unsubscribe(&[Topic::new("trades.BTC")], RequestId::from("r2"));
        assert_eq!(
            json_of(&message),
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": "r2",
                "method": "unsubscribe",
                "params": ["trades.BTC"],
            })
        );

        let message = handler.build_subscribe(&[], RequestId::from("r2"));
        assert_eq!(
            json_of(&message),
            serde_json::json!({"jsonrpc": "2.0", "id": "r2", "method": "subscribe", "params": []})
        );
    }

    /// Custom method names must reach the wire, otherwise the venue ignores the
    /// subscription and the feed stays empty with no error to notice.
    #[test]
    fn build_subscribe_honours_custom_method_names() {
        let handler = JsonRpcHandler::new()
            .subscription_method("subscribe")
            .unsubscription_method("unsubscribe");

        assert_eq!(
            json_of(&handler.build_subscribe(&[Topic::new("a")], RequestId::from("1")))["method"],
            serde_json::json!("subscribe")
        );
        assert_eq!(
            json_of(&handler.build_unsubscribe(&[Topic::new("a")], RequestId::from("1")))["method"],
            serde_json::json!("unsubscribe")
        );
    }

    /// ASYMMETRY, PINNED: `build_subscribe` emits `params` as an **array**, but
    /// `extract_topic`'s primary branch reads `params.{topic_field}`, i.e. an
    /// **object**. A venue echoing our own subscribe request therefore yields the
    /// method name as the topic, so the confirmation is routed to a channel
    /// literally named `"subscribe"` rather than to the stream being confirmed.
    #[test]
    fn build_subscribe_output_is_not_readable_as_a_params_object() {
        let handler = JsonRpcHandler::new();
        let message = handler.build_subscribe(&[Topic::new("trades.BTC")], RequestId::from("r1"));

        let text = message.as_text().expect("text frame").to_string();
        assert!(
            serde_json::from_str::<Value>(&text).expect("valid JSON")["params"].is_array(),
            "params is emitted as an array"
        );
        assert_eq!(
            handler.extract_topic(&text).as_ref().map(Topic::as_str),
            Some("subscribe"),
            "the echoed request is routed by method name"
        );
    }

    /// Injecting an id must also backfill `"jsonrpc": "2.0"`. A frame we send
    /// without the version marker is not valid JSON-RPC and venues reject it, so
    /// the `or_insert` backfill is load-bearing.
    #[test]
    fn inject_request_id_backfills_the_jsonrpc_version() {
        let handler = JsonRpcHandler::new();
        let message = handler.inject_request_id(
            WsMessage::text(r#"{"method":"getOrderBook","params":{"symbol":"BTCUSDT"}}"#),
            &RequestId::from("r1"),
        );
        assert_eq!(
            json_of(&message),
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": "r1",
                "method": "getOrderBook",
                "params": {"symbol": "BTCUSDT"},
            })
        );
    }

    /// An existing `jsonrpc` value is preserved, not overwritten: `or_insert`
    /// only fills a gap. Injecting into a `"1.0"` envelope therefore leaves a
    /// frame the venue will reject, and the id we added makes it look like a
    /// legitimate attempt — pinned so the behaviour is a conscious choice.
    #[test]
    fn inject_request_id_preserves_an_existing_wrong_version() {
        let handler = JsonRpcHandler::new();
        let message = handler.inject_request_id(
            WsMessage::text(r#"{"jsonrpc":"1.0","method":"getOrderBook"}"#),
            &RequestId::from("r1"),
        );
        assert_eq!(
            json_of(&message),
            serde_json::json!({"jsonrpc": "1.0", "id": "r1", "method": "getOrderBook"})
        );
    }

    /// An existing id is replaced, and it is always injected as a JSON **string**
    /// even when the outgoing frame used a number. Two ids in one frame would let
    /// the venue echo the stale one and strand the pending request.
    #[test]
    fn inject_request_id_overwrites_and_normalises_to_a_string() {
        let handler = JsonRpcHandler::new();
        let message = handler.inject_request_id(
            WsMessage::text(r#"{"jsonrpc":"2.0","id":7,"method":"m"}"#),
            &RequestId::from("r9"),
        );
        let json = json_of(&message);
        assert_eq!(json["id"], serde_json::json!("r9"));
        assert!(json["id"].is_string());
        assert_eq!(json.as_object().expect("object").len(), 3);
    }

    /// Non-object JSON is re-serialized rather than rejected, which normalises
    /// whitespace but never panics. Pinned because `inject_request_id` is *not*
    /// byte-preserving for valid non-object JSON.
    #[test]
    fn inject_request_id_passes_non_object_json_through() {
        let handler = JsonRpcHandler::new();
        let id = RequestId::from("r1");

        let message = handler.inject_request_id(WsMessage::text("[1,   2,3]"), &id);
        assert_eq!(message.as_text(), Some("[1,2,3]"));

        let message = handler.inject_request_id(WsMessage::text("42"), &id);
        assert_eq!(message.as_text(), Some("42"));

        let message = handler.inject_request_id(WsMessage::text("null"), &id);
        assert_eq!(message.as_text(), Some("null"));
    }

    /// Unparseable text, non-UTF-8 bytes and binary frames are returned
    /// untouched. Rewriting an opaque payload would corrupt a signature computed
    /// over the original bytes.
    #[test]
    fn inject_request_id_never_rewrites_non_object_payloads() {
        let handler = JsonRpcHandler::new();
        let id = RequestId::from("r1");

        let message = handler.inject_request_id(WsMessage::text("not json at all"), &id);
        assert_eq!(message.as_bytes(), b"not json at all");
        assert!(
            handler
                .extract_request_id(message.as_text().expect("valid utf-8"))
                .is_none()
        );

        let message = handler.inject_request_id(WsMessage::text("{oops"), &id);
        assert_eq!(message.as_bytes(), b"{oops");

        let raw = vec![0xff_u8, 0xfe, 0x00, b'{'];
        let message = handler.inject_request_id(WsMessage::text(raw.clone()), &id);
        assert_eq!(
            message.as_bytes(),
            raw.as_slice(),
            "invalid UTF-8 must not be rewritten"
        );

        let payload = vec![0x1f_u8, 0x8b, 0x08, 0x00];
        let message = handler.inject_request_id(WsMessage::binary(payload.clone()), &id);
        assert!(message.is_binary());
        assert_eq!(message.as_bytes(), payload.as_slice());
    }

    /// `JsonRpcHandler` declares no application-level heartbeat, so the driver
    /// falls back to WebSocket control-frame pings. That is safe because
    /// `connection.rs:1163` clears `awaiting_pong` on a `Message::Pong` too — but
    /// it does mean a venue that answers our *application* ping with a text frame
    /// would never satisfy the deadline. Pinned so nobody "fixes" one side only.
    #[test]
    fn jsonrpc_handler_declares_no_application_level_heartbeat() {
        let handler = JsonRpcHandler::new();

        assert!(handler.build_ping().is_none());
        assert!(handler.build_pong(b"anything").is_none());
        assert!(!handler.is_server_ping(r#"{"jsonrpc":"2.0","method":"ping","id":"1"}"#));
        assert!(!handler.is_pong_response(r#"{"jsonrpc":"2.0","result":"pong","id":"1"}"#));
        assert!(!handler.should_reconnect(r#"{"jsonrpc":"2.0","method":"reconnect"}"#));
        assert!(!handler.is_auth_failure(r#"{"jsonrpc":"2.0","error":{"code":-32000}}"#));
    }

    #[test]
    fn test_classify_response() {
        let handler = JsonRpcHandler::new();
        let msg = r#"{"jsonrpc": "2.0", "id": "1", "result": {"status": "ok"}}"#;
        assert_eq!(handler.classify_message(msg), MessageKind::Response);
    }

    #[test]
    fn test_classify_error_response() {
        let handler = JsonRpcHandler::new();
        let msg = r#"{"jsonrpc": "2.0", "id": "1", "error": {"code": -1, "message": "Error"}}"#;
        assert_eq!(handler.classify_message(msg), MessageKind::Response);
    }

    #[test]
    fn test_classify_notification() {
        let handler = JsonRpcHandler::new();
        let msg = r#"{"jsonrpc": "2.0", "method": "subscription.update", "params": {}}"#;
        assert_eq!(handler.classify_message(msg), MessageKind::Update);
    }

    #[test]
    fn test_extract_request_id() {
        let handler = JsonRpcHandler::new();
        let msg = r#"{"jsonrpc": "2.0", "id": "req123", "result": {}}"#;
        let id = handler.extract_request_id(msg);
        assert_eq!(id.as_ref().map(|i| i.as_str()), Some("req123"));
    }

    #[test]
    fn test_extract_topic_from_method() {
        let handler = JsonRpcHandler::new();
        let msg = r#"{"jsonrpc": "2.0", "method": "orderbook.update", "params": {}}"#;
        let topic = handler.extract_topic(msg);
        assert_eq!(topic.as_ref().map(|t| t.as_str()), Some("orderbook.update"));
    }

    #[test]
    fn test_build_subscribe() {
        let handler = JsonRpcHandler::new();
        let msg = handler.build_subscribe(&[Topic::new("channel1")], RequestId::from("1"));
        let text = msg.as_text();
        assert!(text.is_some());
        let text = text.map_or_default(|t| t.to_string());
        assert!(text.contains("jsonrpc"));
        assert!(text.contains("2.0"));
        assert!(text.contains("subscribe"));
    }
}
