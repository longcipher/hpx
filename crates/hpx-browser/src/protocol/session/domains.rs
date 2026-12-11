//! Per-domain CDP command handlers.
//!
//! [`CdpSession::handle_request`] only dispatches on the method's domain and
//! formats the final response; the individual commands live here so adding a
//! command does not grow one giant match.

use super::{CdpSession, HandlerOutcome, MAX_DOM_NODES, cookie_to_json};
use crate::{
    page::Page,
    protocol::types::{CdpError, CdpEvent, CdpRequest, CdpResponse, to_json},
};

impl CdpSession {
    /// Handle the `Target` domain.
    pub(super) fn handle_target_domain(page: &Page, req: &CdpRequest) -> Option<HandlerOutcome> {
        Some(
            match req.method.as_str() {
                // --- Target domain ---
                "Target.getTargets" => Ok(serde_json::json!({
                    "targetInfos": [{
                        "targetId": "page-1",
                        "type": "page",
                        "title": page.title(),
                        "url": page.url(),
                        "attached": true,
                    }]
                })),
                _ => return None,
            }
            .into(),
        )
    }

    /// Handle the `Page` domain.
    pub(super) async fn handle_page_domain(
        &mut self,
        page: &mut Page,
        req: &CdpRequest,
        events: &mut Vec<CdpEvent>,
    ) -> Option<HandlerOutcome> {
        Some(
            match req.method.as_str() {
                // --- Page domain ---
                "Page.enable" => {
                    self.enable_domain("Page");
                    Ok(serde_json::json!({}))
                }
                "Page.navigate" => self.handle_page_navigate(page, req, events).await,
                "Page.getFrameTree" => {
                    let loader_id = self
                        .current_loader_id
                        .clone()
                        .unwrap_or_else(|| format!("loader-{}", self.loader_counter));
                    let child_frames = crate::iframe::find_iframes(page.dom())
                        .into_iter()
                        .enumerate()
                        .map(|(index, iframe)| {
                            let frame_id = format!("{}-frame-{}", self.frame_id, index + 1);
                            let url = iframe
                                .src
                                .clone()
                                .or_else(|| {
                                    iframe.srcdoc.as_ref().map(|_| "about:srcdoc".to_string())
                                })
                                .unwrap_or_else(|| "about:blank".to_string());
                            serde_json::json!({
                                "frame": {
                                    "id": frame_id,
                                    "parentId": self.frame_id,
                                    "loaderId": format!("{frame_id}-loader"),
                                    "url": url,
                                    "securityOrigin": url,
                                    "mimeType": "text/html",
                                },
                                "childFrames": []
                            })
                        })
                        .collect::<Vec<_>>();
                    Ok(serde_json::json!({
                        "frameTree": {
                            "frame": {
                                "id": self.frame_id,
                                "loaderId": loader_id,
                                "url": page.url(),
                                "securityOrigin": page.url(),
                                "mimeType": page.mime_type(),
                            },
                            "childFrames": child_frames
                        }
                    }))
                }
                "Page.addScriptToEvaluateOnNewDocument" => {
                    let source = req
                        .params
                        .get("source")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    self.scripts_on_new_document.push(source.to_string());
                    page.add_init_script(source.to_string());
                    Ok(serde_json::json!({
                        "identifier": format!("script-{}", self.scripts_on_new_document.len())
                    }))
                }
                "Page.setLifecycleEventsEnabled" => {
                    self.lifecycle_events_enabled = req
                        .params
                        .get("enabled")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false);
                    Ok(serde_json::json!({}))
                }
                "Page.reload" => {
                    // Chrome's `Page.reload` returns an empty result but emits the
                    // same network/page events as a navigation. Reusing the
                    // navigate path keeps loaders, lifecycle events and
                    // `Network.getResponseBody` in sync.
                    let url = page.url().to_string();
                    let navigate = CdpRequest {
                        id: req.id,
                        method: "Page.navigate".to_string(),
                        params: serde_json::json!({ "url": url }),
                        session_id: req.session_id.clone(),
                    };
                    match self.handle_page_navigate(page, &navigate, events).await {
                        Ok(_) => Ok(serde_json::json!({})),
                        Err(error) => Err(error),
                    }
                }
                "Page.getNavigationHistory" => {
                    let entries = page.history();
                    let current_index = entries
                        .iter()
                        .position(|(_, current)| *current)
                        .unwrap_or(0);
                    Ok(serde_json::json!({
                        "currentIndex": current_index,
                        "entries": entries.iter().enumerate().map(|(index, (url, _))| {
                            serde_json::json!({
                                "id": index,
                                "url": url,
                                "userTypedURL": url,
                                "title": page.title(),
                                "transitionType": "typed",
                            })
                        }).collect::<Vec<_>>(),
                    }))
                }
                "Page.navigateToHistoryEntry" => {
                    let index = req
                        .params
                        .get("entryId")
                        .and_then(|value| value.as_u64())
                        .unwrap_or(0) as usize;
                    match page.navigate_history_index(index).await {
                        Ok(_) => {
                            self.emit_history_navigation(page, events);
                            Ok(serde_json::json!({}))
                        }
                        Err(error) => Err(error.to_string()),
                    }
                }
                "Page.goBack" | "Page.goForward" => {
                    let result = if req.method == "Page.goBack" {
                        page.go_back().await
                    } else {
                        page.go_forward().await
                    };
                    match result {
                        Ok(_) => {
                            self.emit_history_navigation(page, events);
                            Ok(serde_json::json!({}))
                        }
                        Err(error) => Err(error.to_string()),
                    }
                }
                "Page.createIsolatedWorld" => Ok(serde_json::json!({ "executionContextId": 2 })),
                "Page.captureScreenshot" => Self::handle_capture_screenshot(page, req),
                "Page.printToPDF" => Self::handle_print_to_pdf(page, req),
                "Page.getLayoutMetrics" => {
                    let size = page.content_size();
                    Ok(serde_json::json!({
                        "layoutViewport": {
                            "pageX": 0,
                            "pageY": 0,
                            "clientWidth": size.0,
                            "clientHeight": size.1,
                        },
                        "contentSize": {
                            "x": 0,
                            "y": 0,
                            "width": size.0,
                            "height": size.1,
                        },
                        "cssLayoutViewport": {
                            "pageX": 0,
                            "pageY": 0,
                            "clientWidth": size.0,
                            "clientHeight": size.1,
                        },
                        "cssContentSize": {
                            "x": 0,
                            "y": 0,
                            "width": size.0,
                            "height": size.1,
                        },
                    }))
                }
                _ => return None,
            }
            .into(),
        )
    }

    /// Handle the `Runtime` domain (except the `evaluate` fast path).
    pub(super) async fn handle_runtime_domain(
        &mut self,
        page: &mut Page,
        req: &CdpRequest,
        events: &mut Vec<CdpEvent>,
    ) -> Option<HandlerOutcome> {
        Some(
            match req.method.as_str() {
            // --- Runtime domain ---
            "Runtime.enable" => {
                self.enable_domain("Runtime");
                events.push(CdpEvent::new(
                    "Runtime.executionContextCreated",
                    serde_json::json!({
                        "context": {
                            "id": 1,
                            "origin": page.url(),
                            "name": "",
                            "auxData": { "isDefault": true, "type": "default", "frameId": self.frame_id }
                        }
                    }),
                ));
                for index in 0..page.frame_count() {
                    events.push(CdpEvent::new(
                        "Runtime.executionContextCreated",
                        serde_json::json!({
                            "context": {
                                "id": index + 2,
                                "origin": page.url(),
                                "name": format!("frame-{}", index + 1),
                                "auxData": {
                                    "isDefault": true,
                                    "type": "default",
                                    "frameId": format!("{}-frame-{}", self.frame_id, index + 1)
                                }
                            }
                        }),
                    ));
                }
                Ok(serde_json::json!({}))
            }
            "Runtime.callFunctionOn" => {
                let (response, call_events) =
                    self.handle_runtime_call_function_on(page, req).await;
                return Some(HandlerOutcome::Final(response, call_events));
            }
            "Runtime.disable" => Ok(serde_json::json!({})),
            "Runtime.releaseObject" => {
                if let Some(id) = req
                    .params
                    .get("objectId")
                    .and_then(|value| value.as_str())
                    .and_then(|value| value.strip_prefix("obj-"))
                    .and_then(|raw| raw.parse::<u64>().ok())
                {
                    page.release_object(id);
                }
                Ok(serde_json::json!({}))
            }
            "Runtime.releaseObjectGroup" => Ok(serde_json::json!({})),
            "Runtime.getProperties" => {
                let Some(object_id) = req.params.get("objectId").and_then(|value| value.as_str())
                else {
                    return Some(HandlerOutcome::Final(
                        to_json(&CdpError::internal(
                            req.id,
                            "Runtime.getProperties: missing objectId",
                        )),
                        std::mem::take(events),
                    ));
                };
                let target = match self.call_argument_from_id(object_id) {
                    Ok(target) => target,
                    Err(message) => {
                        return Some(HandlerOutcome::Final(
                            to_json(&CdpError::internal(req.id, &message)),
                            std::mem::take(events),
                        ));
                    }
                };
                let own_only = req
                    .params
                    .get("ownProperties")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false);
                match page.get_properties(target, own_only) {
                    Ok(properties) => {
                        let descriptors: Vec<_> = properties
                            .into_iter()
                            .map(|property| {
                                let mut value = property.value.to_remote_object(true);
                                if let Some(id) = property.object_id
                                    && let Some(object) = value.as_object_mut()
                                {
                                    object.insert(
                                        "objectId".into(),
                                        serde_json::Value::String(format!("obj-{id}")),
                                    );
                                }
                                serde_json::json!({
                                    "name": property.name,
                                    "value": value,
                                    "writable": property.writable,
                                    "enumerable": property.enumerable,
                                    "configurable": property.configurable,
                                    "isOwn": property.is_own,
                                })
                            })
                            .collect();
                        Ok(serde_json::json!({
                            "result": descriptors,
                            "internalProperties": [],
                        }))
                    }
                    Err(error) => Err(error.to_string()),
                }
            }
            "Runtime.runIfWaitingForDebugger" => Ok(serde_json::json!({})),
                _ => return None,
            }
            .into(),
        )
    }

    /// Handle the `DOM` domain.
    pub(super) fn handle_dom_domain(
        &mut self,
        page: &mut Page,
        req: &CdpRequest,
        events: &mut Vec<CdpEvent>,
    ) -> Option<HandlerOutcome> {
        Some(
            match req.method.as_str() {
                // --- DOM domain ---
                "DOM.enable" => {
                    self.enable_domain("DOM");
                    Ok(serde_json::json!({}))
                }
                "DOM.getDocument" => {
                    let depth = req
                        .params
                        .get("depth")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(1);
                    // Hand out the id of the real document root instead of a
                    // fabricated constant, so follow-up commands that reference
                    // the node address the actual DOM node.
                    let root_id = page.dom().document();
                    let mut budget = MAX_DOM_NODES;
                    let mut root = self.node_json(page.dom(), root_id, depth, &mut budget);
                    root["documentURL"] = serde_json::json!(page.url());
                    root["baseURL"] = serde_json::json!(page.url());
                    Ok(serde_json::json!({ "root": root }))
                }
                "DOM.querySelector" => {
                    let selector = req
                        .params
                        .get("selector")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let root = self
                        .resolve_request_node(req)
                        .unwrap_or_else(|| page.dom().document());
                    // Resolve the selector against the live DOM and register the
                    // matched node; `0` is the CDP "no match" sentinel.
                    let node_id = match page.dom().query_selector(root, selector) {
                        Ok(Some(node)) => self.register_node(node),
                        _ => 0,
                    };
                    Ok(serde_json::json!({ "nodeId": node_id }))
                }
                "DOM.querySelectorAll" => {
                    let selector = req
                        .params
                        .get("selector")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let root = self
                        .resolve_request_node(req)
                        .unwrap_or_else(|| page.dom().document());
                    let node_ids: Vec<u32> = page
                        .dom()
                        .query_selector_all(root, selector)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|node| self.register_node(node))
                        .collect();
                    Ok(serde_json::json!({ "nodeIds": node_ids }))
                }
                "DOM.describeNode" => {
                    let root = self
                        .resolve_request_node(req)
                        .unwrap_or_else(|| page.dom().document());
                    let mut budget = MAX_DOM_NODES;
                    let node = self.node_json(page.dom(), root, 0, &mut budget);
                    Ok(serde_json::json!({ "node": node }))
                }
                "DOM.resolveNode" => {
                    let node_id_param = req
                        .params
                        .get("nodeId")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let node = self.resolve_node(node_id_param as u32);
                    if node.is_none() {
                        return Some(HandlerOutcome::Final(
                            to_json(&CdpError::internal(req.id, "unknown node id")),
                            std::mem::take(events),
                        ));
                    }
                    Ok(serde_json::json!({
                        "object": {
                            "type": "object",
                            "subtype": "node",
                            "className": "Node",
                            "description": "Node",
                            "objectId": format!("node-{}", node_id_param),
                            "nodeId": node_id_param,
                            "backendNodeId": node_id_param,
                        }
                    }))
                }
                "DOM.getOuterHTML" => {
                    let node = self
                        .resolve_request_node(req)
                        .unwrap_or_else(|| page.dom().document());
                    let result = page.dom().serialize_html(node);
                    Ok(serde_json::json!({ "outerHTML": result }))
                }
                "DOM.getBoxModel" => {
                    let node = self
                        .resolve_request_node(req)
                        .unwrap_or_else(|| page.dom().document());
                    let quad = page.node_quad(node);
                    Ok(serde_json::json!({ "model": {
                        "content": quad,
                        "padding": quad,
                        "border": quad,
                        "margin": quad,
                        "width": page.node_rect(node).width,
                        "height": page.node_rect(node).height,
                    }}))
                }
                "DOM.disable" => Ok(serde_json::json!({})),
                _ => return None,
            }
            .into(),
        )
    }

    /// Handle the `Network` domain.
    pub(super) async fn handle_network_domain(
        &mut self,
        page: &mut Page,
        req: &CdpRequest,
    ) -> Option<HandlerOutcome> {
        Some(
            match req.method.as_str() {
            // --- Network domain ---
            "Network.enable" => {
                self.enable_domain("Network");
                Ok(serde_json::json!({}))
            }
            "Network.getCookies" => {
                let urls: Vec<String> = req
                    .params
                    .get("urls")
                    .and_then(|value| value.as_array())
                    .map_or_else(
                        || vec![page.url().to_string()],
                        |values| {
                            values
                                .iter()
                                .filter_map(|value| value.as_str().map(ToString::to_string))
                                .collect()
                        },
                    );
                let mut cookies = Vec::new();
                for url in urls {
                    for cookie in page.cookies_for(&url).await {
                        cookies.push(cookie_to_json(&cookie));
                    }
                }
                Ok(serde_json::json!({ "cookies": cookies }))
            }
            "Network.getAllCookies" => {
                let cookies = page
                    .all_cookies()
                    .await
                    .iter()
                    .map(cookie_to_json)
                    .collect::<Vec<_>>();
                Ok(serde_json::json!({ "cookies": cookies }))
            }
            "Network.setCookie" | "Network.setCookies" => {
                let values = if req.method == "Network.setCookie" {
                    req.params
                        .get("cookie")
                        .cloned()
                        .into_iter()
                        .collect::<Vec<_>>()
                } else {
                    req.params
                        .get("cookies")
                        .and_then(|value| value.as_array())
                        .cloned()
                        .unwrap_or_default()
                };
                for value in values {
                    let name = value.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    let cookie_value = value.get("value").and_then(|v| v.as_str()).unwrap_or("");
                    if name.is_empty() {
                        continue;
                    }
                    let mut raw = format!("{name}={cookie_value}");
                    if let Some(domain) = value.get("domain").and_then(|v| v.as_str()) {
                        raw.push_str(&format!("; Domain={domain}"));
                    }
                    if let Some(path) = value.get("path").and_then(|v| v.as_str()) {
                        raw.push_str(&format!("; Path={path}"));
                    }
                    if value.get("secure").and_then(|v| v.as_bool()) == Some(true) {
                        raw.push_str("; Secure");
                    }
                    if value.get("httpOnly").and_then(|v| v.as_bool()) == Some(true) {
                        raw.push_str("; HttpOnly");
                    }
                    let url = value
                        .get("url")
                        .and_then(|v| v.as_str())
                        .unwrap_or_else(|| page.url());
                    page.set_cookie(url, &raw).await;
                }
                Ok(serde_json::json!({}))
            }
            "Network.disable" => {
                self.enabled_domains.remove("Network");
                Ok(serde_json::json!({}))
            }
            "Network.setExtraHTTPHeaders" => {
                let headers = req
                    .params
                    .get("headers")
                    .and_then(|value| value.as_object())
                    .map_or_default(|object| {
                        object
                            .iter()
                            .filter_map(|(name, value)| {
                                value
                                    .as_str()
                                    .map(|value| (name.clone(), value.to_string()))
                            })
                            .collect::<Vec<_>>()
                    });
                page.set_extra_headers(headers);
                Ok(serde_json::json!({}))
            }
            "Network.getResponseBody" => {
                let request_id = req.params.get("requestId").and_then(|value| value.as_str());
                match request_id {
                    Some(id) if self.response_bodies.contains_key(id) => Ok(serde_json::json!({
                        "body": base64_simd::STANDARD.encode_to_string(
                            self.response_bodies.get(id).map_or_default(Vec::as_slice)
                        ),
                        "base64Encoded": true,
                    })),
                    Some(id) if self.last_document_request.as_deref() == Some(id) => {
                        Ok(serde_json::json!({
                            "body": base64_simd::STANDARD.encode_to_string(page.last_response_body()),
                            "base64Encoded": true,
                        }))
                    }
                    Some(id) => Err(format!("No resource with given identifier found: {id}")),
                    None => Err("Network.getResponseBody: missing requestId".to_string()),
                }
            }
            "Network.clearBrowserCache" => Ok(serde_json::json!({})),
            "Network.clearBrowserCookies" => Ok(serde_json::json!({})),
            "Network.setCacheDisabled" => Ok(serde_json::json!({})),
                _ => return None,
            }
            .into(),
        )
    }

    /// Handle the `Emulation` domain.
    pub(super) fn handle_emulation_domain(
        page: &mut Page,
        req: &CdpRequest,
    ) -> Option<HandlerOutcome> {
        Some(
            match req.method.as_str() {
                // --- Emulation domain ---
                "Emulation.setDeviceMetricsOverride" => {
                    let width = req
                        .params
                        .get("width")
                        .and_then(|value| value.as_f64())
                        .unwrap_or_else(|| f64::from(page.viewport().width));
                    let height = req
                        .params
                        .get("height")
                        .and_then(|value| value.as_f64())
                        .unwrap_or_else(|| f64::from(page.viewport().height));
                    let scale = req
                        .params
                        .get("deviceScaleFactor")
                        .and_then(|value| value.as_f64())
                        .unwrap_or_else(|| f64::from(page.viewport().device_pixel_ratio));
                    page.set_viewport(width as f32, height as f32, scale as f32);
                    Ok(serde_json::json!({}))
                }
                "Emulation.clearDeviceMetricsOverride" => {
                    page.set_viewport(1920.0, 1080.0, 1.0);
                    Ok(serde_json::json!({}))
                }
                "Emulation.setUserAgentOverride" => {
                    let user_agent = req
                        .params
                        .get("userAgent")
                        .and_then(|value| value.as_str())
                        .filter(|value| !value.is_empty())
                        .map(ToString::to_string);
                    page.set_user_agent_override(user_agent);
                    Ok(serde_json::json!({}))
                }
                "Emulation.setTouchEmulationEnabled" => Ok(serde_json::json!({})),
                _ => return None,
            }
            .into(),
        )
    }

    /// Handle the `Accessibility` domain.
    #[cfg_attr(
        not(feature = "a11y"),
        expect(
            clippy::needless_pass_by_ref_mut,
            reason = "the page is only mutated when the a11y feature is enabled"
        )
    )]
    pub(super) fn handle_accessibility_domain(
        page: &mut Page,
        req: &CdpRequest,
    ) -> Option<HandlerOutcome> {
        Some(
            match req.method.as_str() {
                // --- Accessibility domain ---
                "Accessibility.enable" | "Accessibility.disable" => Ok(serde_json::json!({})),
                "Accessibility.getFullAXTree" => {
                    #[cfg(feature = "a11y")]
                    {
                        let update = page.accessibility_tree_update();
                        let nodes = update
                            .nodes
                            .iter()
                            .map(|(id, node)| {
                                let children = node
                                    .children()
                                    .iter()
                                    .map(|child| child.0.to_string())
                                    .collect::<Vec<_>>();
                                serde_json::json!({
                                    "nodeId": id.0.to_string(),
                                    "ignored": false,
                                    "role": {
                                        "type": "role",
                                        "value": format!("{:?}", node.role()).to_ascii_lowercase(),
                                    },
                                    "name": {
                                        "type": "computedString",
                                        "value": node.label().unwrap_or(""),
                                    },
                                    "childIds": children,
                                    "backendDOMNodeId": id.0,
                                })
                            })
                            .collect::<Vec<_>>();
                        Ok(serde_json::json!({ "nodes": nodes }))
                    }
                    #[cfg(not(feature = "a11y"))]
                    {
                        let _ = page;
                        Err("Accessibility.getFullAXTree requires the `a11y` feature".to_string())
                    }
                }
                _ => return None,
            }
            .into(),
        )
    }

    /// Handle the `HPX` agent-extension domain.
    pub(super) fn handle_hpx_domain(page: &mut Page, req: &CdpRequest) -> Option<HandlerOutcome> {
        Some(
            match req.method.as_str() {
                // --- HPX domain (Agent extensions) ---
                "HPX.getMarkdown" => Ok(serde_json::json!({
                    "markdown": page.to_markdown(),
                    "url": page.url(),
                    "title": page.title(),
                })),
                "HPX.getPageInfo" => Ok(serde_json::json!({
                    "url": page.url(),
                    "title": page.title(),
                    "status": page.status_code(),
                    "mimeType": page.mime_type(),
                })),
                "HPX.getStructuredPage" => {
                    let headings = page
                        .dom()
                        .query_selector_all(page.dom().document(), "h1, h2, h3, h4, h5, h6")
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|node| {
                            let level = match &page.dom().get(node)?.data {
                                crate::dom::NodeData::Element(element) => {
                                    element.name.local[1..].parse::<u8>().ok()?
                                }
                                _ => return None,
                            };
                            Some(serde_json::json!({
                                "level": level,
                                "text": page.dom().text_content(node),
                            }))
                        })
                        .collect::<Vec<_>>();
                    let links = crate::extract::extract_links(page.content())
                        .into_iter()
                        .map(|(text, href)| serde_json::json!({ "text": text, "href": href }))
                        .collect::<Vec<_>>();
                    Ok(serde_json::json!({
                        "url": page.url(),
                        "title": page.title(),
                        "headings": headings,
                        "links": links,
                    }))
                }
                "HPX.getAccessibilityTree" => {
                    #[cfg(feature = "a11y")]
                    {
                        Ok(page.accessibility_tree())
                    }
                    #[cfg(not(feature = "a11y"))]
                    {
                        Err("HPX.getAccessibilityTree requires the `a11y` feature".to_string())
                    }
                }
                "HPX.getVisibleText" => {
                    let policy = req
                        .params
                        .get("policy")
                        .and_then(|value| value.as_str())
                        .and_then(crate::visibility::VisibilityPolicy::from_name)
                        .unwrap_or_default();
                    Ok(serde_json::json!({ "text": page.visible_text(policy) }))
                }
                "HPX.getArticle" => {
                    #[cfg(feature = "extract")]
                    {
                        let options = crate::article::ExtractOptions {
                            readability: req
                                .params
                                .get("readability")
                                .and_then(|value| value.as_bool())
                                .unwrap_or(true),
                            selector: req
                                .params
                                .get("selector")
                                .and_then(|value| value.as_str())
                                .map(ToString::to_string),
                            markdown: req
                                .params
                                .get("markdown")
                                .and_then(|value| value.as_bool())
                                .unwrap_or(true),
                            visibility: req
                                .params
                                .get("visibility")
                                .and_then(|value| value.as_str())
                                .and_then(crate::visibility::VisibilityPolicy::from_name)
                                .unwrap_or_default(),
                        };
                        page.extract_article(&options)
                            .map_err(|error| error.to_string())
                            .and_then(|article| {
                                serde_json::to_value(article).map_err(|error| error.to_string())
                            })
                    }
                    #[cfg(not(feature = "extract"))]
                    {
                        Err("HPX.getArticle requires the `extract` feature".to_string())
                    }
                }
                _ => return None,
            }
            .into(),
        )
    }

    /// Handle the small informational domains (`Browser`, `Log`, `Inspector`,
    /// `Performance`, `Security`).
    pub(super) fn handle_misc_domain(req: &CdpRequest) -> Option<HandlerOutcome> {
        Some(
            match req.method.as_str() {
                // --- Browser domain ---
                "Browser.getVersion" => Ok(serde_json::json!({
                    "protocolVersion": "1.3",
                    "product": "hpx-browser/0.1.0",
                    "revision": "0",
                    "userAgent": "Mozilla/5.0 hpx-browser/0.1.0",
                    "jsVersion": "V8",
                })),

                // --- Log domain ---
                "Log.enable" => Ok(serde_json::json!({})),
                "Log.disable" => Ok(serde_json::json!({})),

                // --- Inspector domain ---
                "Inspector.enable" => Ok(serde_json::json!({})),

                // --- Performance domain ---
                "Performance.enable" => Ok(serde_json::json!({})),

                // --- Security domain ---
                "Security.enable" => Ok(serde_json::json!({})),
                _ => return None,
            }
            .into(),
        )
    }

    /// Handle the `Input` domain.
    pub(super) fn handle_input_domain(
        &mut self,
        page: &mut Page,
        req: &CdpRequest,
        events: &mut Vec<CdpEvent>,
    ) -> Option<HandlerOutcome> {
        Some(
            match req.method.as_str() {
                // --- Input domain ---
                "Input.dispatchMouseEvent" => {
                    if self.ignore_input_events {
                        return Some(HandlerOutcome::Final(
                            to_json(&CdpResponse::empty(req.id)),
                            std::mem::take(events),
                        ));
                    }
                    let event_type = req
                        .params
                        .get("type")
                        .and_then(|value| value.as_str())
                        .unwrap_or("mouseMoved");
                    let x = req
                        .params
                        .get("x")
                        .and_then(|value| value.as_f64())
                        .unwrap_or(0.0);
                    let y = req
                        .params
                        .get("y")
                        .and_then(|value| value.as_f64())
                        .unwrap_or(0.0);
                    let button = req
                        .params
                        .get("button")
                        .and_then(|value| value.as_u64())
                        .unwrap_or(0) as u8;
                    let click_count = req
                        .params
                        .get("clickCount")
                        .and_then(|value| value.as_u64())
                        .unwrap_or(1) as u32;
                    page.dispatch_mouse_event(event_type, x, y, button, click_count)
                        .map(|_| serde_json::json!({}))
                        .map_err(|error| error.to_string())
                }
                "Input.dispatchKeyEvent" => {
                    if self.ignore_input_events {
                        return Some(HandlerOutcome::Final(
                            to_json(&CdpResponse::empty(req.id)),
                            std::mem::take(events),
                        ));
                    }
                    let event_type = req
                        .params
                        .get("type")
                        .and_then(|value| value.as_str())
                        .unwrap_or("keyDown");
                    let key = req
                        .params
                        .get("key")
                        .and_then(|value| value.as_str())
                        .unwrap_or("");
                    let code = req
                        .params
                        .get("code")
                        .and_then(|value| value.as_str())
                        .unwrap_or("");
                    let key_code = req
                        .params
                        .get("windowsVirtualKeyCode")
                        .and_then(|value| value.as_u64())
                        .unwrap_or(0) as u32;
                    let text = req.params.get("text").and_then(|value| value.as_str());
                    page.dispatch_key_event(event_type, key, code, key_code, text)
                        .map(|_| serde_json::json!({}))
                        .map_err(|error| error.to_string())
                }
                "Input.dispatchTouchEvent" => {
                    if self.ignore_input_events {
                        return Some(HandlerOutcome::Final(
                            to_json(&CdpResponse::empty(req.id)),
                            std::mem::take(events),
                        ));
                    }
                    let event_type = req
                        .params
                        .get("type")
                        .and_then(|value| value.as_str())
                        .unwrap_or("touchStart");
                    let point = req
                        .params
                        .get("touchPoints")
                        .and_then(|value| value.as_array())
                        .and_then(|points| points.first());
                    let x = point
                        .and_then(|point| point.get("x"))
                        .and_then(|value| value.as_f64())
                        .unwrap_or(0.0);
                    let y = point
                        .and_then(|point| point.get("y"))
                        .and_then(|value| value.as_f64())
                        .unwrap_or(0.0);
                    let mouse_type = if event_type == "touchEnd" {
                        "mouseReleased"
                    } else {
                        "mousePressed"
                    };
                    page.dispatch_mouse_event(mouse_type, x, y, 0, 1)
                        .map(|_| serde_json::json!({}))
                        .map_err(|error| error.to_string())
                }
                "Input.insertText" => {
                    if self.ignore_input_events {
                        return Some(HandlerOutcome::Final(
                            to_json(&CdpResponse::empty(req.id)),
                            std::mem::take(events),
                        ));
                    }
                    let text = req
                        .params
                        .get("text")
                        .and_then(|value| value.as_str())
                        .unwrap_or("");
                    page.insert_text(text)
                        .map(|_| serde_json::json!({}))
                        .map_err(|error| error.to_string())
                }
                "Input.setIgnoreInputEvents" => {
                    self.ignore_input_events = req
                        .params
                        .get("ignore")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false);
                    Ok(serde_json::json!({}))
                }
                _ => return None,
            }
            .into(),
        )
    }
}
