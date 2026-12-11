use std::{
    collections::{HashMap, HashSet},
    sync::atomic::{AtomicU32, Ordering},
    time::SystemTime,
};

use crate::{
    dom::{Dom, NodeData, NodeId},
    js_value::{CallArgument, ScriptResult},
    page::Page,
    protocol::types::*,
};

mod domains;

/// Upper bound on the number of nodes serialized in one CDP response.
///
/// `DOM.getDocument` with `depth: -1` on a hostile page must not allocate an
/// unbounded tree in the server process.
const MAX_DOM_NODES: usize = 10_000;

/// Cap on response bodies retained for `Network.getResponseBody`.
const MAX_STORED_RESPONSE_BODIES: usize = 64;

/// Skip storing bodies larger than this; `getResponseBody` errors instead.
const MAX_STORED_RESPONSE_BODY_BYTES: usize = 8 * 1024 * 1024;

/// One domain handler's result before the dispatcher formats it.
pub(super) enum HandlerOutcome {
    /// A successful value; [`CdpSession::handle_request`] builds the response.
    Value(serde_json::Value),
    /// A normal command error; the dispatcher builds a CDP error response.
    Error(String),
    /// A handler already built the full response and events; return them as-is.
    Final(String, Vec<CdpEvent>),
}

impl From<Result<serde_json::Value, String>> for HandlerOutcome {
    fn from(result: Result<serde_json::Value, String>) -> Self {
        match result {
            Ok(value) => Self::Value(value),
            Err(message) => Self::Error(message),
        }
    }
}

/// Per-connection CDP session state.
pub struct CdpSession {
    pub enabled_domains: HashSet<String>,
    pub scripts_on_new_document: Vec<String>,
    pub frame_id: String,
    loader_counter: u64,
    /// Loader id of the current main document, reused by `Page.getFrameTree`.
    current_loader_id: Option<String>,
    request_counter: u64,
    /// Set by `Page.setLifecycleEventsEnabled`; Chrome does not emit
    /// `Page.lifecycleEvent` until a client asks for it.
    lifecycle_events_enabled: bool,
    /// Request id of the document whose body [`Page::last_response_body`]
    /// currently holds. Chrome matches `Network.getResponseBody` on the
    /// request id it emitted in `Network.requestWillBeSent`.
    last_document_request: Option<String>,
    /// Bodies of subresource requests, keyed by the emitted request id.
    response_bodies: HashMap<String, Vec<u8>>,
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
    #[cfg(feature = "v8")]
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
            current_loader_id: None,
            request_counter: 0,
            lifecycle_events_enabled: false,
            last_document_request: None,
            response_bodies: HashMap::new(),
            node_ids: HashMap::new(),
            next_node_id: AtomicU32::new(1),
            ignore_input_events: false,
            #[cfg(feature = "v8")]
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

    /// Remember a response body for `Network.getResponseBody`.
    fn store_response_body(&mut self, request_id: String, body: &[u8]) {
        if body.len() > MAX_STORED_RESPONSE_BODY_BYTES {
            return;
        }
        if self.response_bodies.len() >= MAX_STORED_RESPONSE_BODIES
            && let Some(oldest) = self.response_bodies.keys().next().cloned()
        {
            self.response_bodies.remove(&oldest);
        }
        self.response_bodies.insert(request_id, body.to_vec());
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

        let domain = req.method.split('.').next().unwrap_or_default();
        let outcome = match domain {
            "Target" => Self::handle_target_domain(page, req),
            "Page" => self.handle_page_domain(page, req, &mut events).await,
            "Runtime" => self.handle_runtime_domain(page, req, &mut events).await,
            "DOM" => self.handle_dom_domain(page, req, &mut events),
            "Network" => self.handle_network_domain(page, req).await,
            "Emulation" => Self::handle_emulation_domain(page, req),
            "Accessibility" => Self::handle_accessibility_domain(page, req),
            "HPX" => Self::handle_hpx_domain(page, req),
            "Browser" | "Log" | "Inspector" | "Performance" | "Security" => {
                Self::handle_misc_domain(req)
            }
            "Input" => self.handle_input_domain(page, req, &mut events),
            _ => None,
        };

        let Some(outcome) = outcome else {
            let err = CdpError::method_not_found(req.id, &req.method);
            return (to_json(&err), events);
        };

        let result = match outcome {
            HandlerOutcome::Value(value) => Ok(value),
            HandlerOutcome::Error(message) => Err(message),
            HandlerOutcome::Final(response, finalized) => return (response, finalized),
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
            events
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
        &self,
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

        let result: Result<(ScriptResult, Option<u64>), crate::page::PageError> = if await_promise {
            if return_by_value {
                page.evaluate_await_result(expression)
                    .await
                    .map(|value| (value, None))
            } else {
                page.evaluate_await_result_with_handle(expression).await
            }
        } else if return_by_value {
            page.evaluate_result(expression).map(|value| (value, None))
        } else {
            page.evaluate_result_with_handle(expression)
        };

        let response = match result {
            Ok((value, object_id)) => {
                let mut remote = value.to_remote_object(return_by_value);
                if let Some(object_id) = object_id
                    && let Some(object) = remote.as_object_mut()
                {
                    object.insert(
                        "objectId".into(),
                        serde_json::Value::String(format!("obj-{object_id}")),
                    );
                }
                to_json(&serde_json::json!({
                    "id": req.id,
                    "result": { "result": remote }
                }))
            }
            Err(error) => to_json(&serde_json::json!({
                "id": req.id,
                "result": {
                    "exceptionDetails": {
                        "text": error.to_string(),
                        "lineNumber": 0,
                        "columnNumber": 0,
                    }
                }
            })),
        };

        // `location.href = ...` schedules a real navigation; follow it after
        // the evaluated value has been captured.
        let _ = page.apply_pending_navigation().await;
        (response, Vec::new())
    }

    /// Handle `Runtime.callFunctionOn`.
    ///
    /// Supports:
    /// - no `objectId`: call the declaration with the supplied arguments;
    /// - `objectId: "node-<id>"` (from `DOM.resolveNode`): bind `this` to the
    ///   DOM wrapper;
    /// - `objectId: "obj-<id>"` (from a previous `Runtime.evaluate`): bind
    ///   `this` to the live V8 value;
    /// - arguments as JSON values, `unserializableValue` literals, DOM nodes,
    ///   or live object handles.
    async fn handle_runtime_call_function_on(
        &self,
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

        let this = match req.params.get("objectId").and_then(|v| v.as_str()) {
            Some(object_id) => match self.call_argument_from_id(object_id) {
                Ok(argument) => Some(argument),
                Err(message) => {
                    return (to_json(&CdpError::internal(req.id, &message)), Vec::new());
                }
            },
            None => None,
        };

        let mut arguments = Vec::new();
        if let Some(values) = req.params.get("arguments").and_then(|v| v.as_array()) {
            for value in values {
                if let Some(object_id) = value.get("objectId").and_then(|v| v.as_str()) {
                    match self.call_argument_from_id(object_id) {
                        Ok(argument) => arguments.push(argument),
                        Err(message) => {
                            return (to_json(&CdpError::internal(req.id, &message)), Vec::new());
                        }
                    }
                    continue;
                }
                if let Some(unserializable) =
                    value.get("unserializableValue").and_then(|v| v.as_str())
                {
                    arguments.push(CallArgument::Unserializable(unserializable.to_string()));
                    continue;
                }
                if let Some(raw) = value.get("value") {
                    arguments.push(CallArgument::Json(raw.clone()));
                    continue;
                }
                arguments.push(CallArgument::Unserializable("undefined".to_string()));
            }
        }

        let result = page
            .call_function_on(this, declaration, &arguments, await_promise)
            .await;

        match result {
            Ok((value, object_id)) => {
                let mut remote = value.to_remote_object(return_by_value);
                if let Some(object_id) = object_id
                    && let Some(object) = remote.as_object_mut()
                {
                    object.insert(
                        "objectId".into(),
                        serde_json::Value::String(format!("obj-{object_id}")),
                    );
                }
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

    /// Map a CDP `objectId` string to a call argument.
    fn call_argument_from_id(&self, object_id: &str) -> Result<CallArgument, String> {
        if let Some(raw) = object_id.strip_prefix("obj-") {
            let id = raw
                .parse::<u64>()
                .map_err(|_| format!("invalid objectId: {object_id}"))?;
            return Ok(CallArgument::Object(id));
        }
        if let Some(raw) = object_id.strip_prefix("node-") {
            let node_id = raw
                .parse::<u32>()
                .map_err(|_| format!("invalid nodeId: {object_id}"))?;
            let real = self
                .resolve_node(node_id)
                .ok_or_else(|| "unknown node id".to_string())?;
            return Ok(CallArgument::Node(real.to_f64() as u64));
        }
        Err(format!("unsupported objectId: {object_id}"))
    }

    /// Handle `Page.captureScreenshot`.
    ///
    /// The paint path is pure Rust (`blitz-paint` + `anyrender_vello_cpu`).
    /// `captureBeyondViewport` maps to a full-page capture; `clip` crops the
    /// full-page render in CSS-pixel coordinates scaled by `clip.scale`.
    fn handle_capture_screenshot(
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
            let clip = req.params.get("clip").map(|clip| {
                let value = |name: &str| {
                    clip.get(name)
                        .and_then(|value| value.as_f64())
                        .ok_or_else(|| format!("Page.captureScreenshot: clip.{name} is required"))
                };
                Ok::<_, String>((
                    crate::render::Clip {
                        x: value("x")?,
                        y: value("y")?,
                        width: value("width")?,
                        height: value("height")?,
                    },
                    clip.get("scale")
                        .and_then(|value| value.as_f64())
                        .unwrap_or(1.0),
                ))
            });
            let clip = match clip {
                Some(Ok(clip)) => Some(clip),
                Some(Err(error)) => return Err(error),
                None => None,
            };
            let scale = clip.map_or(1.0, |(_, scale)| scale);
            let quality = req
                .params
                .get("quality")
                .and_then(|value| value.as_u64())
                .unwrap_or(80)
                .clamp(1, 100) as u8;

            let bytes = if format.eq_ignore_ascii_case("jpeg") || format.eq_ignore_ascii_case("jpg")
            {
                match clip {
                    Some((clip, _)) => page.capture_jpeg_clipped(scale, clip, quality),
                    None => page.capture_jpeg(full_page, scale, quality),
                }
                .map_err(|error| error.to_string())?
            } else {
                match clip {
                    Some((clip, _)) => page.capture_png_clipped(scale, clip),
                    None => page.capture_png(full_page, scale),
                }
                .map_err(|error| error.to_string())?
            };
            Ok(serde_json::json!({
                "data": base64_simd::STANDARD.encode_to_string(&bytes),
            }))
        }
    }

    /// Handle `Page.printToPDF` (full-page raster paginated onto paper).
    fn handle_print_to_pdf(page: &mut Page, req: &CdpRequest) -> Result<serde_json::Value, String> {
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

    /// Navigate a child iframe and emit its frame event.
    async fn handle_frame_navigate(
        &mut self,
        page: &mut Page,
        frame_id: &str,
        url: &str,
        events: &mut Vec<CdpEvent>,
    ) -> Result<serde_json::Value, String> {
        let prefix = format!("{}-frame-", self.frame_id);
        let index = frame_id
            .strip_prefix(&prefix)
            .and_then(|raw| raw.parse::<usize>().ok())
            .and_then(|one_based| one_based.checked_sub(1))
            .ok_or_else(|| format!("unknown frameId: {frame_id}"))?;
        let loader_id = self.next_loader_id();
        let network_enabled = self.is_domain_enabled("Network");

        if network_enabled {
            events.push(CdpEvent::new(
                "Network.requestWillBeSent",
                serde_json::json!({
                    "requestId": loader_id,
                    "loaderId": loader_id,
                    "documentURL": url,
                    "request": { "url": url, "method": "GET", "headers": {} },
                    "timestamp": timestamp(),
                    "wallTime": timestamp(),
                    "type": "Document",
                }),
            ));
        }

        if let Err(error) = page.navigate_frame(index, url).await {
            if network_enabled {
                events.push(CdpEvent::new(
                    "Network.loadingFailed",
                    serde_json::json!({
                        "requestId": loader_id,
                        "timestamp": timestamp(),
                        "type": "Document",
                        "errorText": error.to_string(),
                        "canceled": false,
                    }),
                ));
            }
            return Err(error.to_string());
        }

        events.push(CdpEvent::new(
            "Page.frameNavigated",
            serde_json::json!({
                "frame": {
                    "id": frame_id,
                    "parentId": self.frame_id,
                    "loaderId": loader_id,
                    "url": url,
                    "securityOrigin": url,
                    "mimeType": "text/html",
                }
            }),
        ));

        Ok(serde_json::json!({
            "frameId": frame_id,
            "loaderId": loader_id,
        }))
    }

    /// Emit the Page events produced by a history traversal.
    ///
    /// Back/forward restores from the in-memory history, so there is no new
    /// network request; the frame commit and load events still fire.
    fn emit_history_navigation(&mut self, page: &Page, events: &mut Vec<CdpEvent>) {
        if !self.is_domain_enabled("Page") {
            return;
        }
        let loader_id = self.next_loader_id();
        self.current_loader_id = Some(loader_id.clone());
        let url = page.url().to_string();
        let mime_type = page.mime_type().to_string();

        if self.lifecycle_events_enabled {
            events.push(CdpEvent::new(
                "Page.lifecycleEvent",
                serde_json::json!({
                    "frameId": self.frame_id,
                    "loaderId": loader_id,
                    "name": "init",
                    "timestamp": timestamp(),
                }),
            ));
        }
        events.push(CdpEvent::new(
            "Page.frameNavigated",
            serde_json::json!({
                "frame": {
                    "id": self.frame_id,
                    "loaderId": loader_id,
                    "url": url,
                    "securityOrigin": url,
                    "mimeType": mime_type,
                }
            }),
        ));
        if self.lifecycle_events_enabled {
            events.push(CdpEvent::new(
                "Page.lifecycleEvent",
                serde_json::json!({
                    "frameId": self.frame_id,
                    "loaderId": loader_id,
                    "name": "DOMContentLoaded",
                    "timestamp": timestamp(),
                }),
            ));
        }
        events.push(CdpEvent::new(
            "Page.domContentEventFired",
            serde_json::json!({ "timestamp": timestamp() }),
        ));
        if self.lifecycle_events_enabled {
            events.push(CdpEvent::new(
                "Page.lifecycleEvent",
                serde_json::json!({
                    "frameId": self.frame_id,
                    "loaderId": loader_id,
                    "name": "load",
                    "timestamp": timestamp(),
                }),
            ));
        }
        events.push(CdpEvent::new(
            "Page.loadEventFired",
            serde_json::json!({ "timestamp": timestamp() }),
        ));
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

        if let Some(frame_id) = req.params.get("frameId").and_then(|v| v.as_str())
            && frame_id != self.frame_id
        {
            return self
                .handle_frame_navigate(page, frame_id, &url, events)
                .await;
        }

        let loader_id = self.next_loader_id();
        self.current_loader_id = Some(loader_id.clone());

        // The node ids handed out so far refer to the previous document; a
        // navigation replaces the DOM, so the registry is reset to keep it
        // from growing without bound over a long-lived session.
        self.node_ids.clear();
        self.response_bodies.clear();

        // Chrome uses the loader id as the main-document request id. Puppeteer
        // matches `Network.responseReceived` to `page.goto()` by that equality;
        // inventing a second id leaves `page.goto()` returning null.
        let request_id = loader_id.clone();
        let network_enabled = self.is_domain_enabled("Network");
        let page_enabled = self.is_domain_enabled("Page");
        let lifecycle_enabled = page_enabled && self.lifecycle_events_enabled;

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

        if lifecycle_enabled {
            events.push(CdpEvent::new(
                "Page.lifecycleEvent",
                serde_json::json!({
                    "frameId": self.frame_id,
                    "loaderId": loader_id,
                    "name": "init",
                    "timestamp": timestamp(),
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
        self.last_document_request = Some(request_id.clone());
        let final_url = page.url().to_string();
        let mime_type = page.mime_type().to_string();
        let status = page.status_code();
        let reason = status_text(status);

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
                        "statusText": reason,
                        "headers": headers,
                        "mimeType": mime_type,
                        "connectionId": "0",
                        "encodedDataLength": 0,
                    },
                }),
            ));
        }

        // Subresources were fetched while the document loaded. Emit their
        // network events now and retain bodies for getResponseBody.
        let resources = page.take_network_log();
        if network_enabled {
            for resource in resources {
                let sub_request_id = self.next_request_id();
                let resource_type = resource.request_type;
                events.push(CdpEvent::new(
                    "Network.requestWillBeSent",
                    serde_json::json!({
                        "requestId": sub_request_id,
                        "loaderId": loader_id,
                        "documentURL": final_url,
                        "request": {
                            "url": &resource.url,
                            "method": "GET",
                            "headers": {},
                        },
                        "timestamp": timestamp(),
                        "wallTime": timestamp(),
                        "type": resource_type,
                    }),
                ));

                if let Some(error) = resource.error {
                    events.push(CdpEvent::new(
                        "Network.loadingFailed",
                        serde_json::json!({
                            "requestId": sub_request_id,
                            "timestamp": timestamp(),
                            "type": resource_type,
                            "errorText": error,
                            "canceled": false,
                        }),
                    ));
                    continue;
                }

                self.store_response_body(sub_request_id.clone(), &resource.body);
                let headers: serde_json::Map<String, serde_json::Value> = resource
                    .headers
                    .iter()
                    .map(|(name, value)| (name.clone(), serde_json::Value::String(value.clone())))
                    .collect();
                events.push(CdpEvent::new(
                    "Network.responseReceived",
                    serde_json::json!({
                        "requestId": sub_request_id,
                        "loaderId": loader_id,
                        "timestamp": timestamp(),
                        "type": resource_type,
                        "response": {
                            "url": &resource.url,
                            "status": resource.status,
                            "statusText": status_text(resource.status),
                            "headers": headers,
                            "mimeType": resource.mime_type,
                            "connectionId": "0",
                            "encodedDataLength": resource.body.len(),
                        },
                    }),
                ));
                events.push(CdpEvent::new(
                    "Network.loadingFinished",
                    serde_json::json!({
                        "requestId": sub_request_id,
                        "timestamp": timestamp(),
                        "encodedDataLength": resource.body.len(),
                    }),
                ));
            }
        }

        if lifecycle_enabled {
            events.push(CdpEvent::new(
                "Page.lifecycleEvent",
                serde_json::json!({
                    "frameId": self.frame_id,
                    "loaderId": loader_id,
                    "name": "DOMContentLoaded",
                    "timestamp": timestamp(),
                }),
            ));
        }
        if page_enabled {
            events.push(CdpEvent::new(
                "Page.domContentEventFired",
                serde_json::json!({ "timestamp": timestamp() }),
            ));
        }
        if lifecycle_enabled {
            events.push(CdpEvent::new(
                "Page.lifecycleEvent",
                serde_json::json!({
                    "frameId": self.frame_id,
                    "loaderId": loader_id,
                    "name": "load",
                    "timestamp": timestamp(),
                }),
            ));
        }
        if page_enabled {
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
        "expires": cookie.expires.map_or(-1.0, |value| value as f64),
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
        .map_or(0.0, |d| d.as_secs_f64())
}

#[cfg(test)]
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
mod tests;
