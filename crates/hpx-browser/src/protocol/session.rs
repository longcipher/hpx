use std::{
    collections::{HashMap, HashSet},
    sync::atomic::{AtomicU32, Ordering},
    time::SystemTime,
};

use crate::{
    dom::{Dom, NodeData, NodeId},
    page::Page,
    protocol::types::*,
};

/// Upper bound on the number of nodes serialized in one CDP response.
///
/// `DOM.getDocument` with `depth: -1` on a hostile page must not allocate an
/// unbounded tree in the server process.
const MAX_DOM_NODES: usize = 10_000;

/// Per-connection CDP session state.
pub struct CdpSession {
    pub enabled_domains: HashSet<String>,
    pub scripts_on_new_document: Vec<String>,
    pub frame_id: String,
    loader_counter: u64,
    request_counter: u64,
    /// Maps the node ids handed out to CDP clients onto the page's real DOM
    /// nodes.
    ///
    /// CDP clients address nodes by an opaque integer. Handing out invented
    /// ids (a constant for the document, another one for "a match") breaks
    /// every follow-up command that references the node, so the session
    /// keeps a real registry instead.
    node_ids: HashMap<u32, NodeId>,
    next_node_id: AtomicU32,
    ignore_input_events: bool,
    console_cursor: usize,
}

impl Default for CdpSession {
    fn default() -> Self {
        Self::new()
    }
}

impl CdpSession {
    pub fn new() -> Self {
        Self {
            enabled_domains: HashSet::new(),
            scripts_on_new_document: Vec::new(),
            frame_id: "main".to_string(),
            loader_counter: 0,
            request_counter: 0,
            node_ids: HashMap::new(),
            next_node_id: AtomicU32::new(1),
            ignore_input_events: false,
            console_cursor: 0,
        }
    }

    /// Set the CDP frame id used by this target.
    pub fn set_frame_id(&mut self, frame_id: impl Into<String>) {
        self.frame_id = frame_id.into();
    }

    /// Register a real DOM node and return the CDP node id for it.
    fn register_node(&mut self, node: NodeId) -> u32 {
        let id = self.next_node_id.fetch_add(1, Ordering::Relaxed);
        self.node_ids.insert(id, node);
        id
    }

    /// Look up the DOM node behind a CDP node id.
    pub fn resolve_node(&self, node_id: u32) -> Option<NodeId> {
        self.node_ids.get(&node_id).copied()
    }

    /// Resolve the `nodeId` parameter of a DOM command, if present.
    fn resolve_request_node(&self, req: &CdpRequest) -> Option<NodeId> {
        req.params
            .get("nodeId")
            .and_then(|v| v.as_u64())
            .and_then(|id| u32::try_from(id).ok())
            .and_then(|id| self.resolve_node(id))
    }

    /// Serialize a DOM subtree into the CDP `Node` shape.
    ///
    /// `depth` follows CDP: `-1` is the full subtree, `0` is the node only,
    /// and positive values limit the number of child levels. `budget` caps the
    /// total node count so a pathological document cannot exhaust memory.
    fn node_json(
        &mut self,
        dom: &Dom,
        id: NodeId,
        depth: i64,
        budget: &mut usize,
    ) -> serde_json::Value {
        if *budget == 0 {
            return serde_json::json!({
                "nodeId": 0,
                "backendNodeId": 0,
                "nodeType": 0,
                "nodeName": "#truncated",
                "localName": "",
                "nodeValue": "",
                "childNodeCount": 0,
            });
        }
        *budget -= 1;

        let node_id = self.register_node(id);
        let Some(node) = dom.get(id) else {
            return serde_json::json!({
                "nodeId": node_id,
                "backendNodeId": node_id,
                "nodeType": 0,
                "nodeName": "",
                "localName": "",
                "nodeValue": "",
                "childNodeCount": 0,
            });
        };

        let (node_type, node_name, local_name, node_value, attributes) = match &node.data {
            NodeData::Element(element) => {
                let name = element.name.local.clone();
                let mut attrs = Vec::with_capacity(element.attrs.len() * 2);
                for attribute in &element.attrs {
                    attrs.push(attribute.name.local.clone());
                    attrs.push(attribute.value.clone());
                }
                (1, name.to_ascii_uppercase(), name, String::new(), attrs)
            }
            NodeData::Text(text) => (
                3,
                "#text".to_string(),
                String::new(),
                text.clone(),
                Vec::new(),
            ),
            NodeData::Comment(text) => (
                8,
                "#comment".to_string(),
                String::new(),
                text.clone(),
                Vec::new(),
            ),
            NodeData::Document => (
                9,
                "#document".to_string(),
                String::new(),
                String::new(),
                Vec::new(),
            ),
            NodeData::DocumentType { name, .. } => {
                (10, name.clone(), name.clone(), String::new(), Vec::new())
            }
            NodeData::DocumentFragment => (
                11,
                "#document-fragment".to_string(),
                String::new(),
                String::new(),
                Vec::new(),
            ),
            NodeData::ProcessingInstruction { target, data } => {
                (7, target.clone(), target.clone(), data.clone(), Vec::new())
            }
            NodeData::ShadowRoot { .. } => (
                11,
                "#shadow-root".to_string(),
                String::new(),
                String::new(),
                Vec::new(),
            ),
        };

        let child_ids = dom.children(id);
        let child_count = child_ids.len();
        let mut value = serde_json::json!({
            "nodeId": node_id,
            "backendNodeId": node_id,
            "nodeType": node_type,
            "nodeName": node_name,
            "localName": local_name,
            "nodeValue": node_value,
            "childNodeCount": child_count,
        });
        if !attributes.is_empty() {
            value["attributes"] = serde_json::json!(attributes);
        }
        if depth != 0 {
            let mut children = Vec::new();
            for child in child_ids {
                if *budget == 0 {
                    break;
                }
                children.push(self.node_json(dom, child, depth - 1, budget));
            }
            value["children"] = serde_json::json!(children);
        }
        value
    }

    pub fn next_request_id(&mut self) -> String {
        self.request_counter += 1;
        format!("{}.1", self.request_counter)
    }

    pub fn next_loader_id(&mut self) -> String {
        self.loader_counter += 1;
        format!("loader-{}", self.loader_counter)
    }

    pub fn is_domain_enabled(&self, domain: &str) -> bool {
        self.enabled_domains.contains(domain)
    }

    pub fn enable_domain(&mut self, domain: &str) {
        self.enabled_domains.insert(domain.to_string());
    }

    /// Handle a CDP request and return response + events to emit.
    pub async fn handle_request(
        &mut self,
        page: &mut Page,
        req: &CdpRequest,
    ) -> (String, Vec<CdpEvent>) {
        // Fast path: Runtime.evaluate
        if req.method == "Runtime.evaluate" {
            let (response, mut events) = self.handle_runtime_evaluate(page, req).await;
            if self.is_domain_enabled("Runtime") {
                events.extend(self.drain_console_events(page));
            }
            return (response, events);
        }

        let mut events = Vec::new();

        let result: Result<serde_json::Value, String> = match req.method.as_str() {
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

            // --- Page domain ---
            "Page.enable" => {
                self.enable_domain("Page");
                Ok(serde_json::json!({}))
            }
            "Page.navigate" => self.handle_page_navigate(page, req, &mut events).await,
            "Page.getFrameTree" => {
                let loader_id = format!("loader-{}", self.loader_counter);
                let child_frames = crate::iframe::find_iframes(page.dom())
                    .into_iter()
                    .enumerate()
                    .map(|(index, iframe)| {
                        let frame_id = format!("{}-frame-{}", self.frame_id, index + 1);
                        let url = iframe
                            .src
                            .clone()
                            .or(iframe.srcdoc.as_ref().map(|_| "about:srcdoc".to_string()))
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
            "Page.setLifecycleEventsEnabled" => Ok(serde_json::json!({})),
            "Page.reload" => {
                let url = page.url().to_string();
                page.navigate(&url)
                    .await
                    .map(|()| serde_json::json!({}))
                    .map_err(|error| error.to_string())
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
                page.navigate_history_index(index)
                    .await
                    .map(|_| serde_json::json!({}))
                    .map_err(|error| error.to_string())
            }
            "Page.goBack" | "Page.goForward" => {
                let result = if req.method == "Page.goBack" {
                    page.go_back().await
                } else {
                    page.go_forward().await
                };
                result
                    .map(|_| serde_json::json!({}))
                    .map_err(|error| error.to_string())
            }
            "Page.createIsolatedWorld" => Ok(serde_json::json!({ "executionContextId": 2 })),
            "Page.captureScreenshot" => self.handle_capture_screenshot(page, req),
            "Page.printToPDF" => self.handle_print_to_pdf(page, req),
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
                return self.handle_runtime_call_function_on(page, req).await;
            }
            "Runtime.disable" => Ok(serde_json::json!({})),
            "Runtime.runIfWaitingForDebugger" => Ok(serde_json::json!({})),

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
                    return (
                        to_json(&CdpError::internal(req.id, "unknown node id")),
                        events,
                    );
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
                    .map(|values| {
                        values
                            .iter()
                            .filter_map(|value| value.as_str().map(ToString::to_string))
                            .collect()
                    })
                    .unwrap_or_else(|| vec![page.url().to_string()]);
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
                    .map(|object| {
                        object
                            .iter()
                            .filter_map(|(name, value)| {
                                value
                                    .as_str()
                                    .map(|value| (name.clone(), value.to_string()))
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                page.set_extra_headers(headers);
                Ok(serde_json::json!({}))
            }
            "Network.getResponseBody" => Ok(serde_json::json!({
                "body": base64_simd::STANDARD.encode_to_string(page.last_response_body()),
                "base64Encoded": true,
            })),
            "Network.clearBrowserCache" => Ok(serde_json::json!({})),
            "Network.clearBrowserCookies" => Ok(serde_json::json!({})),
            "Network.setCacheDisabled" => Ok(serde_json::json!({})),

            // --- Emulation domain ---
            "Emulation.setDeviceMetricsOverride" => {
                let width = req
                    .params
                    .get("width")
                    .and_then(|value| value.as_f64())
                    .unwrap_or(page.viewport().width as f64);
                let height = req
                    .params
                    .get("height")
                    .and_then(|value| value.as_f64())
                    .unwrap_or(page.viewport().height as f64);
                let scale = req
                    .params
                    .get("deviceScaleFactor")
                    .and_then(|value| value.as_f64())
                    .unwrap_or(page.viewport().device_pixel_ratio as f64);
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
                    Err("Accessibility.getFullAXTree requires the `a11y` feature".to_string())
                }
            }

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

            // --- Input domain ---
            "Input.dispatchMouseEvent" => {
                if self.ignore_input_events {
                    return (to_json(&CdpResponse::empty(req.id)), events);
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
                    return (to_json(&CdpResponse::empty(req.id)), events);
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
                    return (to_json(&CdpResponse::empty(req.id)), events);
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
                    return (to_json(&CdpResponse::empty(req.id)), events);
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

            // Unknown method
            _ => {
                let err = CdpError::method_not_found(req.id, &req.method);
                return (to_json(&err), events);
            }
        };

        if self.is_domain_enabled("Runtime") {
            events.extend(self.drain_console_events(page));
        }

        match result {
            Ok(value) => (to_json(&CdpResponse::ok(req.id, value)), events),
            Err(msg) => (to_json(&CdpError::internal(req.id, &msg)), events),
        }
    }

    /// Emit `Runtime.consoleAPICalled` for messages logged since the last poll.
    fn drain_console_events(&mut self, page: &mut Page) -> Vec<CdpEvent> {
        #[cfg(feature = "v8")]
        {
            let messages = page.console_messages();
            if messages.len() <= self.console_cursor {
                return Vec::new();
            }
            let events = messages[self.console_cursor..]
                .iter()
                .map(|message| {
                    let level = match message.level {
                        crate::js_runtime::state::ConsoleLevel::Log => "log",
                        crate::js_runtime::state::ConsoleLevel::Warn => "warning",
                        crate::js_runtime::state::ConsoleLevel::Error => "error",
                        crate::js_runtime::state::ConsoleLevel::Info => "info",
                        crate::js_runtime::state::ConsoleLevel::Debug => "debug",
                    };
                    CdpEvent::new(
                        "Runtime.consoleAPICalled",
                        serde_json::json!({
                            "type": level,
                            "args": message.args.iter().map(|arg| {
                                serde_json::json!({ "type": "string", "value": arg })
                            }).collect::<Vec<_>>(),
                            "executionContextId": 1,
                            "timestamp": timestamp() * 1000.0,
                        }),
                    )
                })
                .collect();
            self.console_cursor = messages.len();
            return events;
        }
        #[cfg(not(feature = "v8"))]
        {
            let _ = page;
            Vec::new()
        }
    }

    /// Handle `Runtime.evaluate`.
    ///
    /// The previous implementation stringified every V8 value, so
    /// `returnByValue` for an object produced `"[object Object]"`. The
    /// structured path preserves objects/arrays and maps `NaN`, `Infinity`,
    /// `-0` and `BigInt` to `unserializableValue`, matching CDP.
    async fn handle_runtime_evaluate(
        &mut self,
        page: &mut Page,
        req: &CdpRequest,
    ) -> (String, Vec<CdpEvent>) {
        let expression = req
            .params
            .get("expression")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let return_by_value = req
            .params
            .get("returnByValue")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let await_promise = req
            .params
            .get("awaitPromise")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let context_id = req
            .params
            .get("contextId")
            .and_then(|value| value.as_u64())
            .unwrap_or(1);
        if context_id > 1 {
            #[cfg(feature = "v8")]
            {
                let result = page
                    .evaluate_in_frame((context_id - 2) as usize, expression)
                    .await;
                return match result {
                    Ok(value) => (
                        to_json(&serde_json::json!({
                            "id": req.id,
                            "result": { "result": { "type": "string", "value": value } }
                        })),
                        Vec::new(),
                    ),
                    Err(error) => (
                        to_json(&serde_json::json!({
                            "id": req.id,
                            "result": {
                                "exceptionDetails": {
                                    "text": error.to_string(),
                                    "lineNumber": 0,
                                    "columnNumber": 0,
                                }
                            }
                        })),
                        Vec::new(),
                    ),
                };
            }
            #[cfg(not(feature = "v8"))]
            {
                return (
                    to_json(&CdpError::internal(
                        req.id,
                        "child frame evaluation requires the v8 feature",
                    )),
                    Vec::new(),
                );
            }
        }

        let result = if await_promise {
            page.evaluate_await_result(expression).await
        } else {
            page.evaluate_result(expression)
        };

        match result {
            Ok(value) => {
                let remote = value.to_remote_object(return_by_value);
                (
                    to_json(&serde_json::json!({
                        "id": req.id,
                        "result": { "result": remote }
                    })),
                    Vec::new(),
                )
            }
            Err(error) => (
                to_json(&serde_json::json!({
                    "id": req.id,
                    "result": {
                        "exceptionDetails": {
                            "text": error.to_string(),
                            "lineNumber": 0,
                            "columnNumber": 0,
                        }
                    }
                })),
                Vec::new(),
            ),
        }
    }

    /// Handle `Runtime.callFunctionOn`.
    ///
    /// Supports the two addressing modes Playwright/Puppeteer use:
    /// - no `objectId`: call the declaration with the supplied arguments;
    /// - `objectId: "node-<id>"` (from `DOM.resolveNode`): call it with the
    ///   DOM wrapper as `this`, so `locator`-style code sees the element.
    async fn handle_runtime_call_function_on(
        &mut self,
        page: &mut Page,
        req: &CdpRequest,
    ) -> (String, Vec<CdpEvent>) {
        let declaration = req
            .params
            .get("functionDeclaration")
            .and_then(|v| v.as_str())
            .unwrap_or("function () { return undefined; }");
        let return_by_value = req
            .params
            .get("returnByValue")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let await_promise = req
            .params
            .get("awaitPromise")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let mut arguments = Vec::new();
        if let Some(values) = req.params.get("arguments").and_then(|v| v.as_array()) {
            for value in values {
                if let Some(unserializable) =
                    value.get("unserializableValue").and_then(|v| v.as_str())
                {
                    arguments.push(unserializable.to_string());
                    continue;
                }
                if let Some(raw) = value.get("value") {
                    match serde_json::to_string(raw) {
                        Ok(text) => arguments.push(text),
                        Err(error) => {
                            return (
                                to_json(&CdpError::internal(req.id, &error.to_string())),
                                Vec::new(),
                            );
                        }
                    }
                    continue;
                }
                // Object references are not supported yet; passing `undefined`
                // is safer than silently substituting a wrong value.
                arguments.push("undefined".to_string());
            }
        }
        let args = arguments.join(", ");

        let code = match req.params.get("objectId").and_then(|v| v.as_str()) {
            Some(object_id) => {
                let Some(node_id) = object_id
                    .strip_prefix("node-")
                    .and_then(|raw| raw.parse::<u32>().ok())
                else {
                    return (
                        to_json(&CdpError::internal(
                            req.id,
                            "unsupported objectId; only DOM node ids are implemented",
                        )),
                        Vec::new(),
                    );
                };
                let Some(real_node) = self.resolve_node(node_id) else {
                    return (
                        to_json(&CdpError::internal(req.id, "unknown node id")),
                        Vec::new(),
                    );
                };
                format!(
                    "({declaration}).call(__hpx_wrapNode({}), {args})",
                    real_node.to_f64()
                )
            }
            None => format!("({declaration})({args})"),
        };

        let result = if await_promise {
            page.evaluate_await_result(&code).await
        } else {
            page.evaluate_result(&code)
        };

        match result {
            Ok(value) => {
                let remote = value.to_remote_object(return_by_value);
                (
                    to_json(&serde_json::json!({
                        "id": req.id,
                        "result": { "result": remote }
                    })),
                    Vec::new(),
                )
            }
            Err(error) => (
                to_json(&serde_json::json!({
                    "id": req.id,
                    "result": {
                        "exceptionDetails": {
                            "text": error.to_string(),
                            "lineNumber": 0,
                            "columnNumber": 0,
                        }
                    }
                })),
                Vec::new(),
            ),
        }
    }

    /// Handle `Page.captureScreenshot`.
    ///
    /// The paint path is pure Rust (`blitz-paint` + `anyrender_vello_cpu`).
    /// `captureBeyondViewport` maps to a full-page capture; `clip` is accepted
    /// but currently rendered at full size (cropping is a follow-up).
    fn handle_capture_screenshot(
        &mut self,
        page: &mut Page,
        req: &CdpRequest,
    ) -> Result<serde_json::Value, String> {
        #[cfg(not(feature = "render"))]
        {
            let _ = (page, req);
            return Err("Page.captureScreenshot requires the `render` feature".into());
        }
        #[cfg(feature = "render")]
        {
            let format = req
                .params
                .get("format")
                .and_then(|value| value.as_str())
                .unwrap_or("png");
            let full_page = req
                .params
                .get("captureBeyondViewport")
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            let scale = req
                .params
                .get("clip")
                .and_then(|clip| clip.get("scale"))
                .and_then(|value| value.as_f64())
                .unwrap_or(1.0);
            let quality = req
                .params
                .get("quality")
                .and_then(|value| value.as_u64())
                .unwrap_or(80)
                .clamp(1, 100) as u8;

            let bytes = if format.eq_ignore_ascii_case("jpeg") || format.eq_ignore_ascii_case("jpg")
            {
                page.capture_jpeg(full_page, scale, quality)
                    .map_err(|error| error.to_string())?
            } else {
                page.capture_png(full_page, scale)
                    .map_err(|error| error.to_string())?
            };
            Ok(serde_json::json!({
                "data": base64_simd::STANDARD.encode_to_string(&bytes),
            }))
        }
    }

    /// Handle `Page.printToPDF` (full-page raster paginated onto paper).
    fn handle_print_to_pdf(
        &mut self,
        page: &mut Page,
        req: &CdpRequest,
    ) -> Result<serde_json::Value, String> {
        #[cfg(not(feature = "pdf"))]
        {
            let _ = (page, req);
            return Err("Page.printToPDF requires the `pdf` feature".into());
        }
        #[cfg(feature = "pdf")]
        {
            let mut options = crate::render::PdfOptions::default();
            if let Some(width) = req
                .params
                .get("paperWidth")
                .and_then(|value| value.as_f64())
            {
                options.width_mm = (width * 25.4) as f32;
            }
            if let Some(height) = req
                .params
                .get("paperHeight")
                .and_then(|value| value.as_f64())
            {
                options.height_mm = (height * 25.4) as f32;
            }
            // Chrome has four independent margins; the raster slicer uses one
            // uniform margin, so take the largest requested value.
            for key in ["marginTop", "marginBottom", "marginLeft", "marginRight"] {
                if let Some(margin) = req.params.get(key).and_then(|value| value.as_f64()) {
                    options.margin_mm = options.margin_mm.max((margin * 25.4) as f32);
                }
            }
            let pdf = page
                .print_to_pdf_with_options(true, 1.0, options)
                .map_err(|error| error.to_string())?;
            Ok(serde_json::json!({
                "data": base64_simd::STANDARD.encode_to_string(&pdf),
            }))
        }
    }

    /// Handle `Page.navigate`: emit pre/post lifecycle events, perform the
    /// navigation (fetch + parse + sub-resources), and build the response.
    async fn handle_page_navigate(
        &mut self,
        page: &mut Page,
        req: &CdpRequest,
        events: &mut Vec<CdpEvent>,
    ) -> Result<serde_json::Value, String> {
        let url = req
            .params
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or("about:blank")
            .to_string();
        let loader_id = self.next_loader_id();

        // The node ids handed out so far refer to the previous document; a
        // navigation replaces the DOM, so the registry is reset to keep it
        // from growing without bound over a long-lived session.
        self.node_ids.clear();

        // Chrome uses the loader id as the main-document request id. Puppeteer
        // matches `Network.responseReceived` to `page.goto()` by that equality;
        // inventing a second id leaves `page.goto()` returning null.
        let request_id = loader_id.clone();
        let network_enabled = self.is_domain_enabled("Network");
        let page_enabled = self.is_domain_enabled("Page");

        if network_enabled {
            events.push(CdpEvent::new(
                "Network.requestWillBeSent",
                serde_json::json!({
                    "requestId": request_id,
                    "loaderId": loader_id,
                    "documentURL": url,
                    "request": {
                        "url": url,
                        "method": "GET",
                        "headers": {},
                    },
                    "timestamp": timestamp(),
                    "wallTime": timestamp(),
                    "type": "Document",
                }),
            ));
        }

        // Perform the navigation before publishing the response: status,
        // headers and MIME type come from the real fetch, not a hard-coded
        // 200. `about:blank` and `data:` URLs skip the network.
        let nav_result = if url == "about:blank" {
            page.reload_html("", "about:blank");
            page.load_subresources().await
        } else if let Some(html_payload) = url.strip_prefix("data:text/html,") {
            page.reload_html(html_payload, &url);
            page.load_subresources().await
        } else {
            page.navigate(&url).await
        };

        if let Err(error) = &nav_result {
            if network_enabled {
                events.push(CdpEvent::new(
                    "Network.loadingFailed",
                    serde_json::json!({
                        "requestId": request_id,
                        "timestamp": timestamp(),
                        "type": "Document",
                        "errorText": error.to_string(),
                        "canceled": false,
                    }),
                ));
            }
            return Err(error.to_string());
        }

        page.record_history();
        let final_url = page.url().to_string();
        let mime_type = page.mime_type().to_string();
        let status = page.status_code();
        let status_text = status_text(status);

        if page_enabled {
            events.push(CdpEvent::new(
                "Page.frameNavigated",
                serde_json::json!({
                    "frame": {
                        "id": self.frame_id,
                        "loaderId": loader_id,
                        "url": final_url,
                        "securityOrigin": final_url,
                        "mimeType": mime_type,
                    }
                }),
            ));
        }

        if network_enabled {
            let headers: serde_json::Map<String, serde_json::Value> = page
                .response_headers()
                .iter()
                .map(|(name, value)| (name.clone(), serde_json::Value::String(value.clone())))
                .collect();
            events.push(CdpEvent::new(
                "Network.responseReceived",
                serde_json::json!({
                    "requestId": request_id,
                    "loaderId": loader_id,
                    "timestamp": timestamp(),
                    "type": "Document",
                    "response": {
                        "url": final_url,
                        "status": status,
                        "statusText": status_text,
                        "headers": headers,
                        "mimeType": mime_type,
                        "connectionId": "0",
                        "encodedDataLength": 0,
                    },
                }),
            ));
        }

        if page_enabled {
            events.push(CdpEvent::new(
                "Page.domContentEventFired",
                serde_json::json!({ "timestamp": timestamp() }),
            ));
            events.push(CdpEvent::new(
                "Page.loadEventFired",
                serde_json::json!({ "timestamp": timestamp() }),
            ));
        }

        if network_enabled {
            events.push(CdpEvent::new(
                "Network.loadingFinished",
                serde_json::json!({
                    "requestId": request_id,
                    "timestamp": timestamp(),
                    "encodedDataLength": 0,
                }),
            ));
        }

        Ok(serde_json::json!({
            "frameId": self.frame_id,
            "loaderId": loader_id,
        }))
    }
}

/// Fast JSON string escaping — avoids serde_json::to_string overhead.
pub fn json_escape_string(s: &str) -> String {
    if s.bytes().all(|b| b > 31 && b != b'"' && b != b'\\') {
        let mut out = String::with_capacity(s.len() + 2);
        out.push('"');
        out.push_str(s);
        out.push('"');
        return out;
    }
    let mut out = String::with_capacity(s.len() + 8);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 32 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn cookie_to_json(cookie: &crate::net::cookies::CookieSnapshot) -> serde_json::Value {
    serde_json::json!({
        "name": cookie.name,
        "value": cookie.value,
        "domain": cookie.domain,
        "path": cookie.path,
        "secure": cookie.secure,
        "httpOnly": cookie.http_only,
        "session": cookie.expires.is_none(),
        "expires": cookie.expires.map(|value| value as f64).unwrap_or(-1.0),
    })
}

/// A minimal HTTP reason phrase for the common status codes.
fn status_text(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

fn timestamp() -> f64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn js_type(value: &str) -> &'static str {
    match value {
        "undefined" => "undefined",
        "null" => "object",
        "true" | "false" => "boolean",
        s if s.parse::<f64>().is_ok() => "number",
        _ => "string",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn handle_page_enable() {
        let mut session = CdpSession::new();
        let mut page = Page::from_html("<html><head></head><body></body></html>", false)
            .await
            .unwrap();
        let req = CdpRequest {
            id: 1,
            method: "Page.enable".to_string(),
            params: serde_json::Value::Null,
            session_id: None,
        };
        let (resp, _events) = session.handle_request(&mut page, &req).await;
        assert!(resp.contains("\"id\":1"));
        assert!(session.is_domain_enabled("Page"));
    }

    #[tokio::test]
    async fn handle_runtime_evaluate() {
        let mut session = CdpSession::new();
        let mut page = Page::from_html("<html><head></head><body></body></html>", false)
            .await
            .unwrap();
        let req = CdpRequest {
            id: 2,
            method: "Runtime.evaluate".to_string(),
            params: serde_json::json!({"expression": "1 + 2"}),
            session_id: None,
        };
        let (resp, _) = session.handle_request(&mut page, &req).await;
        // Page.evaluate is a stub returning "undefined" — that's fine for structure test
        assert!(resp.contains("\"id\":2"), "response: {}", resp);
    }

    #[tokio::test]
    async fn handle_runtime_enable_emits_context() {
        let mut session = CdpSession::new();
        let mut page = Page::from_html("<html><head></head><body></body></html>", false)
            .await
            .unwrap();
        let req = CdpRequest {
            id: 3,
            method: "Runtime.enable".to_string(),
            params: serde_json::Value::Null,
            session_id: None,
        };
        let (_, events) = session.handle_request(&mut page, &req).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].method, "Runtime.executionContextCreated");
    }

    #[tokio::test]
    async fn handle_page_navigate() {
        let mut session = CdpSession::new();
        session.enable_domain("Page");
        let mut page = Page::from_html("<html><head></head><body></body></html>", false)
            .await
            .unwrap();
        let req = CdpRequest {
            id: 4,
            method: "Page.navigate".to_string(),
            params: serde_json::json!({"url": "about:blank"}),
            session_id: None,
        };
        let (resp, events) = session.handle_request(&mut page, &req).await;
        assert!(resp.contains("frameId"));
        assert!(resp.contains("loaderId"));
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].method, "Page.frameNavigated");
        assert_eq!(events[1].method, "Page.domContentEventFired");
        assert_eq!(events[2].method, "Page.loadEventFired");
    }

    #[tokio::test]
    async fn handle_dom_get_document() {
        let mut session = CdpSession::new();
        let mut page = Page::from_html("<html><head></head><body></body></html>", false)
            .await
            .unwrap();
        let req = CdpRequest {
            id: 5,
            method: "DOM.getDocument".to_string(),
            params: serde_json::json!({}),
            session_id: None,
        };
        let (resp, _) = session.handle_request(&mut page, &req).await;
        assert!(resp.contains("\"nodeType\":9"));
        assert!(resp.contains("#document"));
    }

    #[tokio::test]
    async fn dom_node_ids_resolve_to_real_nodes() {
        // Regression: the DOM domain handed out invented node ids (a
        // constant for the document, another one for "a match"), so any
        // follow-up command that referenced the node addressed nothing.
        let mut session = CdpSession::new();
        let mut page = Page::from_html(
            "<html><head></head><body><div id=\"target\">hi</div></body></html>",
            false,
        )
        .await
        .unwrap();

        let doc_req = CdpRequest {
            id: 1,
            method: "DOM.getDocument".to_string(),
            params: serde_json::json!({}),
            session_id: None,
        };
        let (doc_resp, _) = session.handle_request(&mut page, &doc_req).await;
        let doc_id = extract_node_id(&doc_resp);
        assert!(
            session.resolve_node(doc_id).is_some(),
            "the document node id must resolve to a real node: {doc_resp}"
        );

        let query_req = CdpRequest {
            id: 2,
            method: "DOM.querySelector".to_string(),
            params: serde_json::json!({ "selector": "#target" }),
            session_id: None,
        };
        let (query_resp, _) = session.handle_request(&mut page, &query_req).await;
        let query_id = extract_node_id(&query_resp);
        assert_ne!(
            query_id, doc_id,
            "the matched element must get its own node id: {query_resp}"
        );
        let node = session
            .resolve_node(query_id)
            .expect("the matched node id must resolve");
        assert_eq!(page.dom().text_content(node), "hi");

        // A selector that matches nothing must report the CDP "no match"
        // sentinel instead of an invented id.
        let miss_req = CdpRequest {
            id: 3,
            method: "DOM.querySelector".to_string(),
            params: serde_json::json!({ "selector": "#missing" }),
            session_id: None,
        };
        let (miss_resp, _) = session.handle_request(&mut page, &miss_req).await;
        assert_eq!(extract_node_id(&miss_resp), 0, "response: {miss_resp}");
    }

    /// Extract the `nodeId` field from a CDP response body.
    fn extract_node_id(response: &str) -> u32 {
        serde_json::from_str::<serde_json::Value>(response)
            .ok()
            .and_then(|v| {
                v.get("result")
                    .and_then(|r| r.get("nodeId"))
                    .or_else(|| {
                        v.get("result")
                            .and_then(|r| r.get("root"))
                            .and_then(|r| r.get("nodeId"))
                    })
                    .and_then(|n| n.as_u64())
            })
            .unwrap_or(u64::from(u32::MAX)) as u32
    }

    #[tokio::test]
    async fn handle_unknown_method() {
        let mut session = CdpSession::new();
        let mut page = Page::from_html("<html><head></head><body></body></html>", false)
            .await
            .unwrap();
        let req = CdpRequest {
            id: 99,
            method: "Unknown.method".to_string(),
            params: serde_json::Value::Null,
            session_id: None,
        };
        let (resp, _) = session.handle_request(&mut page, &req).await;
        assert!(resp.contains("-32601"), "response: {}", resp);
        assert!(resp.contains("Unknown.method"));
    }

    #[tokio::test]
    async fn handle_browser_get_version() {
        let mut session = CdpSession::new();
        let mut page = Page::from_html("<html><head></head><body></body></html>", false)
            .await
            .unwrap();
        let req = CdpRequest {
            id: 7,
            method: "Browser.getVersion".to_string(),
            params: serde_json::Value::Null,
            session_id: None,
        };
        let (resp, _) = session.handle_request(&mut page, &req).await;
        assert!(resp.contains("hpx-browser"));
    }

    #[tokio::test]
    async fn handle_add_script_on_new_document() {
        let mut session = CdpSession::new();
        let mut page = Page::from_html("<html><head></head><body></body></html>", false)
            .await
            .unwrap();
        let req = CdpRequest {
            id: 8,
            method: "Page.addScriptToEvaluateOnNewDocument".to_string(),
            params: serde_json::json!({"source": "window.__test = true;"}),
            session_id: None,
        };
        let (resp, _) = session.handle_request(&mut page, &req).await;
        assert!(resp.contains("identifier"));
        assert_eq!(session.scripts_on_new_document.len(), 1);
    }

    #[tokio::test]
    async fn navigation_resets_the_node_id_registry() {
        // The node ids refer to the document that was loaded; a navigation
        // replaces the DOM, so the stale ids must not stay resolvable (and
        // the registry must not grow without bound).
        let mut session = CdpSession::new();
        let mut page = Page::from_html(
            "<html><head></head><body><div id=\"target\">hi</div></body></html>",
            false,
        )
        .await
        .unwrap();

        let doc_req = CdpRequest {
            id: 1,
            method: "DOM.getDocument".to_string(),
            params: serde_json::json!({}),
            session_id: None,
        };
        let (doc_resp, _) = session.handle_request(&mut page, &doc_req).await;
        let doc_id = extract_node_id(&doc_resp);
        assert!(session.resolve_node(doc_id).is_some());

        let nav_req = CdpRequest {
            id: 2,
            method: "Page.navigate".to_string(),
            params: serde_json::json!({ "url": "about:blank" }),
            session_id: None,
        };
        let _ = session.handle_request(&mut page, &nav_req).await;

        assert!(
            session.resolve_node(doc_id).is_none(),
            "node ids of the previous document must not survive a navigation"
        );
    }

    #[tokio::test]
    async fn cdp_navigate() {
        let mut session = CdpSession::new();
        session.enable_domain("Page");
        session.enable_domain("Network");
        let mut page = Page::from_html("<html><head></head><body></body></html>", false)
            .await
            .unwrap();
        let req = CdpRequest {
            id: 10,
            method: "Page.navigate".to_string(),
            params: serde_json::json!({"url": "about:blank"}),
            session_id: None,
        };
        let (resp, events) = session.handle_request(&mut page, &req).await;

        // Response contains frameId and loaderId.
        assert!(resp.contains("frameId"), "response: {resp}");
        assert!(resp.contains("loaderId"), "response: {resp}");

        // 6 events: request → commit → response → lifecycle → finished.
        assert_eq!(
            events.len(),
            6,
            "event methods: {:?}",
            events.iter().map(|e| &e.method).collect::<Vec<_>>()
        );

        assert_eq!(events[0].method, "Network.requestWillBeSent");
        assert_eq!(events[1].method, "Page.frameNavigated");
        assert_eq!(events[2].method, "Network.responseReceived");
        assert_eq!(events[3].method, "Page.domContentEventFired");
        assert_eq!(events[4].method, "Page.loadEventFired");
        assert_eq!(events[5].method, "Network.loadingFinished");

        // Puppeteer matches `page.goto()` on this equality.
        assert_eq!(
            events[0].params["requestId"], events[0].params["loaderId"],
            "main-document requestId must equal loaderId"
        );

        // Verify Page.frameNavigated contains correct frame info.
        let frame = &events[1].params["frame"];
        assert_eq!(frame["id"], "main");
        assert_eq!(frame["url"], "about:blank");

        // Verify Network.requestWillBeSent contains the URL.
        assert_eq!(events[0].params["request"]["url"], "about:blank");
        assert_eq!(events[0].params["type"], "Document");

        // Verify Network.responseReceived.
        assert_eq!(events[2].params["response"]["url"], "about:blank");
        assert_eq!(events[2].params["response"]["status"], 200);
    }

    #[tokio::test]
    async fn cdp_navigate_no_network_events_without_network_domain() {
        let mut session = CdpSession::new();
        session.enable_domain("Page");
        // Network domain NOT enabled.
        let mut page = Page::from_html("<html><head></head><body></body></html>", false)
            .await
            .unwrap();
        let req = CdpRequest {
            id: 11,
            method: "Page.navigate".to_string(),
            params: serde_json::json!({"url": "about:blank"}),
            session_id: None,
        };
        let (resp, events) = session.handle_request(&mut page, &req).await;
        assert!(resp.contains("frameId"));

        // Only 3 events: frameNavigated, domContentEventFired, loadEventFired.
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].method, "Page.frameNavigated");
        assert_eq!(events[1].method, "Page.domContentEventFired");
        assert_eq!(events[2].method, "Page.loadEventFired");
    }

    #[cfg(feature = "v8")]
    #[tokio::test]
    async fn cdp_evaluate_after_navigate_js_global() {
        let mut session = CdpSession::new();
        session.enable_domain("Page");
        let html = r#"<!DOCTYPE html><html><head></head><body><script>window.x = 42;</script></body></html>"#;
        let mut page = Page::from_html(html, false).await.unwrap();
        page.execute_inline_scripts().unwrap();

        let eval_req = CdpRequest {
            id: 1,
            method: "Runtime.evaluate".to_string(),
            params: serde_json::json!({"expression": "window.x", "returnByValue": true}),
            session_id: None,
        };
        let (resp, _) = session.handle_request(&mut page, &eval_req).await;
        assert!(resp.contains("\"value\":42"), "response: {}", resp);
    }

    #[cfg(feature = "v8")]
    #[tokio::test]
    async fn cdp_evaluate_after_navigate_computed_style() {
        let mut session = CdpSession::new();
        session.enable_domain("Page");
        let html = r#"<!DOCTYPE html><html><head><style>body{color:red}</style></head><body></body></html>"#;
        let mut page = Page::from_html(html, false).await.unwrap();

        let eval_req = CdpRequest {
            id: 2,
            method: "Runtime.evaluate".to_string(),
            params: serde_json::json!({"expression": "getComputedStyle(document.body).color", "returnByValue": true}),
            session_id: None,
        };
        let (resp, _) = session.handle_request(&mut page, &eval_req).await;
        assert!(resp.contains("\"value\":\"red\""), "response: {}", resp);
    }
}
