//! `Fetch` domain request interception.
//!
//! A navigation pauses inside the target actor and waits for a decision from
//! the CDP client. The WebSocket loop keeps reading commands while the actor
//! is paused, so `Fetch.continueRequest` / `fulfillRequest` / `failRequest`
//! can resolve the pending request.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use tokio::sync::{Mutex, mpsc, oneshot};

use crate::protocol::types::{CdpError, CdpEvent, CdpRequest, CdpResponse, to_json};

/// A client decision for one paused request.
#[derive(Debug, Clone)]
pub enum FetchDecision {
    /// Continue the request, optionally rewriting the URL/method.
    Continue {
        /// Replacement URL, when the client supplied `url`.
        url: Option<String>,
        /// Replacement method, when the client supplied `method`.
        method: Option<String>,
    },
    /// Answer the request without contacting the network.
    Fulfill {
        /// HTTP status.
        status: u16,
        /// Response headers.
        headers: Vec<(String, String)>,
        /// Response body.
        body: Vec<u8>,
    },
    /// Fail the request.
    Fail(String),
}

struct PendingRequest {
    respond: oneshot::Sender<FetchDecision>,
}

/// One `Fetch.enable` request pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FetchPattern {
    /// CDP `urlPattern`: `*` matches zero or more characters, `?` exactly one,
    /// and `\` escapes the next character. Omitted patterns equal `*`.
    url_pattern: String,
    /// Optional `resourceType` filter (case-insensitive CDP resource name).
    resource_type: Option<String>,
}

impl FetchPattern {
    fn match_all() -> Self {
        Self {
            url_pattern: "*".to_string(),
            resource_type: None,
        }
    }

    fn matches(&self, url: &str, resource_type: &str) -> bool {
        if let Some(expected) = &self.resource_type
            && !expected.eq_ignore_ascii_case(resource_type)
        {
            return false;
        }
        glob_match(&self.url_pattern, url)
    }
}

/// Shared interception state for one CDP connection.
pub struct FetchBroker {
    enabled: AtomicBool,
    patterns: Mutex<Vec<FetchPattern>>,
    pending: Mutex<HashMap<String, PendingRequest>>,
    next_id: AtomicU64,
    events: mpsc::UnboundedSender<CdpEvent>,
}

impl FetchBroker {
    /// Create a broker that publishes `Fetch.requestPaused` on `events`.
    pub fn new(events: mpsc::UnboundedSender<CdpEvent>) -> Self {
        Self {
            enabled: AtomicBool::new(false),
            patterns: Mutex::new(Vec::new()),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            events,
        }
    }

    async fn set_enabled(&self, enabled: bool, patterns: Vec<FetchPattern>) {
        self.enabled.store(enabled, Ordering::SeqCst);
        *self.patterns.lock().await = patterns;
    }

    /// Pause `url` if interception is enabled and a pattern matches.
    pub async fn pause(&self, url: &str, method: &str, resource_type: &str) -> FetchDecision {
        if !self.enabled.load(Ordering::SeqCst) {
            return FetchDecision::Continue {
                url: None,
                method: None,
            };
        }
        let patterns = self.patterns.lock().await;
        if !patterns
            .iter()
            .any(|pattern| pattern.matches(url, resource_type))
        {
            return FetchDecision::Continue {
                url: None,
                method: None,
            };
        }
        drop(patterns);

        let id = format!("fetch-{}", self.next_id.fetch_add(1, Ordering::SeqCst));
        let (respond, response) = oneshot::channel();
        self.pending
            .lock()
            .await
            .insert(id.clone(), PendingRequest { respond });
        let _ = self.events.send(CdpEvent::new(
            "Fetch.requestPaused",
            serde_json::json!({
                "requestId": id,
                "request": {
                    "url": url,
                    "method": method,
                    "headers": {},
                },
                "frameId": "frame-1",
                "resourceType": resource_type,
                "networkId": id,
            }),
        ));
        response.await.unwrap_or(FetchDecision::Continue {
            url: None,
            method: None,
        })
    }

    /// Resolve a paused request. Returns `false` for an unknown id.
    pub async fn resolve(&self, request_id: &str, decision: FetchDecision) -> bool {
        let Some(pending) = self.pending.lock().await.remove(request_id) else {
            return false;
        };
        pending.respond.send(decision).is_ok()
    }

    async fn disable(&self) {
        let drained = std::mem::take(&mut *self.pending.lock().await);
        for (_, pending) in drained {
            let _ = pending.respond.send(FetchDecision::Continue {
                url: None,
                method: None,
            });
        }
        self.enabled.store(false, Ordering::SeqCst);
    }

    /// Handle a `Fetch.*` CDP command.
    pub async fn handle_command(&self, req: &CdpRequest) -> (String, Vec<CdpEvent>) {
        let result: Result<serde_json::Value, String> = match req.method.as_str() {
            "Fetch.enable" => {
                let patterns = match parse_patterns(req.params.get("patterns")) {
                    Ok(patterns) => patterns,
                    Err(message) => {
                        return (to_json(&CdpError::internal(req.id, &message)), Vec::new());
                    }
                };
                self.set_enabled(true, patterns).await;
                Ok(serde_json::json!({}))
            }
            "Fetch.disable" => {
                self.disable().await;
                Ok(serde_json::json!({}))
            }
            "Fetch.continueRequest" => {
                let Some(request_id) = req.params.get("requestId").and_then(|value| value.as_str())
                else {
                    return (
                        to_json(&CdpError::internal(req.id, "missing requestId")),
                        Vec::new(),
                    );
                };
                let url = req
                    .params
                    .get("url")
                    .and_then(|value| value.as_str())
                    .map(ToString::to_string);
                let method = req
                    .params
                    .get("method")
                    .and_then(|value| value.as_str())
                    .map(ToString::to_string);
                if !self
                    .resolve(request_id, FetchDecision::Continue { url, method })
                    .await
                {
                    return (
                        to_json(&CdpError::internal(req.id, "unknown requestId")),
                        Vec::new(),
                    );
                }
                Ok(serde_json::json!({}))
            }
            "Fetch.fulfillRequest" => {
                let Some(request_id) = req.params.get("requestId").and_then(|value| value.as_str())
                else {
                    return (
                        to_json(&CdpError::internal(req.id, "missing requestId")),
                        Vec::new(),
                    );
                };
                let status = req
                    .params
                    .get("responseCode")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(200) as u16;
                let headers = req
                    .params
                    .get("responseHeaders")
                    .and_then(|value| value.as_array())
                    .map(|headers| {
                        headers
                            .iter()
                            .filter_map(|header| {
                                let name = header.get("name")?.as_str()?;
                                let value = header.get("value")?.as_str()?;
                                Some((name.to_string(), value.to_string()))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let body = req
                    .params
                    .get("body")
                    .and_then(|value| value.as_str())
                    .and_then(|body| base64_simd::STANDARD.decode_to_vec(body).ok())
                    .unwrap_or_default();
                if !self
                    .resolve(
                        request_id,
                        FetchDecision::Fulfill {
                            status,
                            headers,
                            body,
                        },
                    )
                    .await
                {
                    return (
                        to_json(&CdpError::internal(req.id, "unknown requestId")),
                        Vec::new(),
                    );
                }
                Ok(serde_json::json!({}))
            }
            "Fetch.failRequest" => {
                let Some(request_id) = req.params.get("requestId").and_then(|value| value.as_str())
                else {
                    return (
                        to_json(&CdpError::internal(req.id, "missing requestId")),
                        Vec::new(),
                    );
                };
                let reason = req
                    .params
                    .get("errorReason")
                    .and_then(|value| value.as_str())
                    .unwrap_or("Failed")
                    .to_string();
                if !self.resolve(request_id, FetchDecision::Fail(reason)).await {
                    return (
                        to_json(&CdpError::internal(req.id, "unknown requestId")),
                        Vec::new(),
                    );
                }
                Ok(serde_json::json!({}))
            }
            "Fetch.getResponseBody" => Ok(serde_json::json!({
                "body": "",
                "base64Encoded": false,
            })),
            _ => {
                return (
                    to_json(&CdpError::method_not_found(req.id, &req.method)),
                    Vec::new(),
                );
            }
        };

        match result {
            Ok(value) => (to_json(&CdpResponse::ok(req.id, value)), Vec::new()),
            Err(error) => (to_json(&CdpError::internal(req.id, &error)), Vec::new()),
        }
    }
}

/// Parse the `Fetch.enable` `patterns` parameter.
///
/// Omitting the parameter intercepts every request (CDP: "If not set, all
/// requests will be affected"), while an explicit empty array intercepts
/// nothing.
fn parse_patterns(value: Option<&serde_json::Value>) -> Result<Vec<FetchPattern>, String> {
    let Some(value) = value else {
        return Ok(vec![FetchPattern::match_all()]);
    };
    let Some(entries) = value.as_array() else {
        return Err("Fetch.enable: patterns must be an array".to_string());
    };

    let mut patterns = Vec::with_capacity(entries.len());
    for entry in entries {
        if let Some(url_pattern) = entry.as_str() {
            patterns.push(FetchPattern {
                url_pattern: url_pattern.to_string(),
                resource_type: None,
            });
            continue;
        }
        let Some(object) = entry.as_object() else {
            return Err("Fetch.enable: each pattern must be a string or object".to_string());
        };
        if let Some(stage) = object.get("requestStage").and_then(|value| value.as_str())
            && !stage.eq_ignore_ascii_case("Request")
        {
            return Err(format!(
                "Fetch.enable: requestStage {stage:?} is not supported"
            ));
        }
        patterns.push(FetchPattern {
            url_pattern: object
                .get("urlPattern")
                .and_then(|value| value.as_str())
                .unwrap_or("*")
                .to_string(),
            resource_type: object
                .get("resourceType")
                .and_then(|value| value.as_str())
                .map(str::to_string),
        });
    }
    Ok(patterns)
}

/// CDP `urlPattern` glob matching (`*`, `?`, `\` escape).
fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let mut pattern_index = 0;
    let mut text_index = 0;
    let mut star: Option<usize> = None;
    let mut star_text = 0;

    while text_index < text.len() {
        if pattern_index < pattern.len() {
            match pattern[pattern_index] {
                '\\' if pattern_index + 1 < pattern.len() => {
                    if pattern[pattern_index + 1] == text[text_index] {
                        pattern_index += 2;
                        text_index += 1;
                        continue;
                    }
                }
                '*' => {
                    star = Some(pattern_index);
                    star_text = text_index;
                    pattern_index += 1;
                    continue;
                }
                '?' => {
                    pattern_index += 1;
                    text_index += 1;
                    continue;
                }
                character if character == text[text_index] => {
                    pattern_index += 1;
                    text_index += 1;
                    continue;
                }
                _ => {}
            }
        }

        match star {
            Some(star_index) => {
                pattern_index = star_index + 1;
                star_text += 1;
                text_index = star_text;
            }
            None => return false,
        }
    }

    while pattern_index < pattern.len() && pattern[pattern_index] == '*' {
        pattern_index += 1;
    }
    pattern_index == pattern.len()
}

/// Shared broker handle for the CDP connection and its target actors.
pub type SharedFetchBroker = Arc<FetchBroker>;

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn request(id: u64, method: &str, params: serde_json::Value) -> CdpRequest {
        CdpRequest {
            id,
            method: method.to_string(),
            params,
            session_id: None,
        }
    }

    fn response_value(raw: &str) -> serde_json::Value {
        serde_json::from_str(raw).expect("json response")
    }

    #[test]
    fn glob_matching_supports_cdp_wildcards() {
        assert!(glob_match("*", "https://example.com/"));
        assert!(glob_match("**", "https://example.com/"));
        assert!(glob_match("*example*", "https://example.com/"));
        assert!(!glob_match("*api*", "https://example.com/users"));
        assert!(!glob_match("api", "https://example.com/users"));
        assert!(!glob_match("", "https://example.com/"));
        assert!(glob_match("", ""));

        // `*` works in the middle, `?` matches exactly one character.
        assert!(glob_match(
            "https://example.com/*/api",
            "https://example.com/v1/api"
        ));
        assert!(glob_match("a?c", "abc"));
        assert!(!glob_match("a?c", "ac"));

        // Backslash escapes the following wildcard.
        assert!(glob_match(r"a\*c", "a*c"));
        assert!(!glob_match(r"a\*c", "abc"));
    }

    #[test]
    fn enable_patterns_default_to_all_and_support_filters() {
        let all = parse_patterns(None).expect("omitted patterns");
        assert_eq!(all, vec![FetchPattern::match_all()]);
        assert!(parse_patterns(Some(&json!([]))).expect("empty").is_empty());

        let patterns = parse_patterns(Some(&json!([
            {"resourceType": "Script"},
            "*x*",
            {"urlPattern": "/api/*", "resourceType": "XHR", "requestStage": "Request"}
        ])))
        .expect("patterns");
        assert_eq!(patterns[0].url_pattern, "*");
        assert_eq!(patterns[0].resource_type.as_deref(), Some("Script"));
        assert_eq!(patterns[1].url_pattern, "*x*");
        assert_eq!(patterns[2].url_pattern, "/api/*");
        assert_eq!(patterns[2].resource_type.as_deref(), Some("XHR"));
    }

    #[tokio::test]
    async fn fetch_enable_without_patterns_pauses_every_request() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let broker = Arc::new(FetchBroker::new(tx));
        broker
            .handle_command(&request(1, "Fetch.enable", json!({})))
            .await;

        let pausing = {
            let broker = broker.clone();
            tokio::spawn(async move {
                broker
                    .pause("https://example.com/anything", "GET", "Document")
                    .await
            })
        };
        let event = rx.recv().await.expect("paused event");
        assert_eq!(event.method, "Fetch.requestPaused");
        let id = event.params["requestId"].as_str().expect("request id");
        assert!(
            broker
                .resolve(id, FetchDecision::Fail("stop".to_string()))
                .await
        );
        assert!(matches!(
            pausing.await.expect("pause task"),
            FetchDecision::Fail(ref reason) if reason == "stop"
        ));
    }

    #[tokio::test]
    async fn fetch_enable_filters_by_resource_type() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let broker = Arc::new(FetchBroker::new(tx));
        broker
            .handle_command(&request(
                1,
                "Fetch.enable",
                json!({"patterns": [{"urlPattern": "*", "resourceType": "Image"}]}),
            ))
            .await;

        assert!(matches!(
            broker
                .pause("https://example.com/", "GET", "Document")
                .await,
            FetchDecision::Continue { .. }
        ));

        let pausing = {
            let broker = broker.clone();
            tokio::spawn(async move {
                broker
                    .pause("https://example.com/a.png", "GET", "Image")
                    .await
            })
        };
        let event = rx.recv().await.expect("paused event");
        let id = event.params["requestId"].as_str().expect("request id");
        assert!(
            broker
                .resolve(
                    id,
                    FetchDecision::Continue {
                        url: None,
                        method: None
                    }
                )
                .await
        );
        assert!(matches!(
            pausing.await.expect("pause task"),
            FetchDecision::Continue { .. }
        ));
    }

    #[tokio::test]
    async fn fetch_enable_rejects_unsupported_response_stage() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let broker = FetchBroker::new(tx);
        let (response, _) = broker
            .handle_command(&request(
                1,
                "Fetch.enable",
                json!({"patterns": [{"urlPattern": "*", "requestStage": "Response"}]}),
            ))
            .await;
        let value = response_value(&response);
        assert!(
            value["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("not supported")),
            "{value}"
        );
        assert!(matches!(
            broker
                .pause("https://example.com/", "GET", "Document")
                .await,
            FetchDecision::Continue { .. }
        ));
    }

    #[tokio::test]
    async fn pause_continues_when_disabled_or_unmatched() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let broker = FetchBroker::new(tx);

        let decision = broker
            .pause("https://example.com/", "GET", "Document")
            .await;
        assert!(matches!(
            decision,
            FetchDecision::Continue {
                url: None,
                method: None
            }
        ));

        let (_, _) = broker
            .handle_command(&request(
                1,
                "Fetch.enable",
                json!({"patterns": [{"urlPattern": "*/api/*"}]}),
            ))
            .await;
        let decision = broker
            .pause("https://example.com/", "GET", "Document")
            .await;
        assert!(matches!(
            decision,
            FetchDecision::Continue {
                url: None,
                method: None
            }
        ));
    }

    #[tokio::test]
    async fn enable_pauses_and_continue_request_rewrites_the_request() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let broker = Arc::new(FetchBroker::new(tx));
        let (response, events) = broker
            .handle_command(&request(
                1,
                "Fetch.enable",
                json!({"patterns": ["*example*"]}),
            ))
            .await;
        assert!(events.is_empty());
        assert_eq!(response_value(&response)["id"], 1);

        let pausing = {
            let broker = broker.clone();
            tokio::spawn(async move { broker.pause("https://example.com/api", "GET", "XHR").await })
        };
        let event = rx.recv().await.expect("paused event");
        assert_eq!(event.method, "Fetch.requestPaused");
        assert_eq!(event.params["request"]["url"], "https://example.com/api");
        let id = event.params["requestId"]
            .as_str()
            .expect("request id")
            .to_string();

        let (response, _) = broker
            .handle_command(&request(
                2,
                "Fetch.continueRequest",
                json!({"requestId": id, "url": "https://example.com/rewritten", "method": "POST"}),
            ))
            .await;
        assert_eq!(response_value(&response)["id"], 2);
        match pausing.await.expect("pause task") {
            FetchDecision::Continue { url, method } => {
                assert_eq!(url.as_deref(), Some("https://example.com/rewritten"));
                assert_eq!(method.as_deref(), Some("POST"));
            }
            other => panic!("unexpected decision: {other:?}"),
        }
    }

    #[tokio::test]
    async fn fulfill_and_fail_commands_resolve_pending_requests() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let broker = Arc::new(FetchBroker::new(tx));
        broker
            .handle_command(&request(1, "Fetch.enable", json!({"patterns": ["*"]})))
            .await;

        let pausing = {
            let broker = broker.clone();
            tokio::spawn(async move {
                broker
                    .pause("https://example.com/fulfilled", "GET", "Fetch")
                    .await
            })
        };
        let event = rx.recv().await.expect("paused event");
        let id = event.params["requestId"]
            .as_str()
            .expect("request id")
            .to_string();
        broker
            .handle_command(&request(
                2,
                "Fetch.fulfillRequest",
                json!({
                    "requestId": id,
                    "responseCode": 201,
                    "responseHeaders": [
                        {"name": "content-type", "value": "text/plain"},
                        {"name": "x-missing-value"}
                    ],
                    "body": base64_simd::STANDARD.encode_to_string(b"hello"),
                }),
            ))
            .await;
        match pausing.await.expect("pause task") {
            FetchDecision::Fulfill {
                status,
                headers,
                body,
            } => {
                assert_eq!(status, 201);
                assert_eq!(
                    headers,
                    vec![("content-type".to_string(), "text/plain".to_string())]
                );
                assert_eq!(body, b"hello");
            }
            other => panic!("unexpected decision: {other:?}"),
        }

        let pausing = {
            let broker = broker.clone();
            tokio::spawn(async move {
                broker
                    .pause("https://example.com/failed", "GET", "Fetch")
                    .await
            })
        };
        let event = rx.recv().await.expect("paused event");
        let id = event.params["requestId"]
            .as_str()
            .expect("request id")
            .to_string();
        broker
            .handle_command(&request(3, "Fetch.failRequest", json!({"requestId": id})))
            .await;
        match pausing.await.expect("pause task") {
            FetchDecision::Fail(reason) => assert_eq!(reason, "Failed"),
            other => panic!("unexpected decision: {other:?}"),
        }
    }

    #[tokio::test]
    async fn disable_resumes_every_pending_request() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let broker = Arc::new(FetchBroker::new(tx));
        broker
            .handle_command(&request(1, "Fetch.enable", json!({"patterns": ["*"]})))
            .await;
        let pausing = {
            let broker = broker.clone();
            tokio::spawn(async move {
                broker
                    .pause("https://example.com/", "GET", "Document")
                    .await
            })
        };
        let _event = rx.recv().await.expect("paused event");
        broker
            .handle_command(&request(2, "Fetch.disable", json!({})))
            .await;
        assert!(matches!(
            pausing.await.expect("pause task"),
            FetchDecision::Continue {
                url: None,
                method: None
            }
        ));
    }

    #[tokio::test]
    async fn commands_validate_request_ids_and_methods() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let broker = FetchBroker::new(tx);

        for method in [
            "Fetch.continueRequest",
            "Fetch.fulfillRequest",
            "Fetch.failRequest",
        ] {
            let (response, _) = broker.handle_command(&request(1, method, json!({}))).await;
            let value = response_value(&response);
            assert_eq!(value["error"]["message"], "missing requestId", "{method}");

            let (response, _) = broker
                .handle_command(&request(2, method, json!({"requestId": "missing"})))
                .await;
            let value = response_value(&response);
            assert_eq!(value["error"]["message"], "unknown requestId", "{method}");
        }

        let (response, _) = broker
            .handle_command(&request(3, "Fetch.getResponseBody", json!({})))
            .await;
        let value = response_value(&response);
        assert_eq!(value["result"]["body"], "");
        assert_eq!(value["result"]["base64Encoded"], false);

        let (response, _) = broker
            .handle_command(&request(4, "Fetch.unknown", json!({})))
            .await;
        let value = response_value(&response);
        assert_eq!(value["error"]["code"], -32601);

        assert!(
            !broker
                .resolve("missing", FetchDecision::Fail("x".to_string()))
                .await
        );
    }
}
