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

/// Shared interception state for one CDP connection.
pub struct FetchBroker {
    enabled: AtomicBool,
    patterns: Mutex<Vec<String>>,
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

    async fn set_enabled(&self, enabled: bool, patterns: Vec<String>) {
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
        if !patterns.iter().any(|pattern| pattern_matches(pattern, url)) {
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
                let patterns = req
                    .params
                    .get("patterns")
                    .and_then(|value| value.as_array())
                    .map(|patterns| {
                        patterns
                            .iter()
                            .filter_map(|pattern| {
                                pattern
                                    .get("urlPattern")
                                    .and_then(|value| value.as_str())
                                    .or_else(|| pattern.as_str())
                                    .map(ToString::to_string)
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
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

fn pattern_matches(pattern: &str, url: &str) -> bool {
    if pattern.is_empty() || pattern == "*" {
        return true;
    }
    let pattern = pattern.trim_matches('*');
    if pattern.is_empty() {
        return true;
    }
    url.contains(pattern)
}

/// Shared broker handle for the CDP connection and its target actors.
pub type SharedFetchBroker = Arc<FetchBroker>;
