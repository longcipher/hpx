//! Frames, input events, history, and geometry.

#[cfg(all(not(feature = "cdp"), feature = "v8"))]
use super::FulfilledResponse;
use super::{HistoryEntry, Page};
use crate::{dom::NodeId, page::PageError};
#[cfg(feature = "v8")]
use crate::{net::RedirectPolicy, resource_loader::NetworkResource};

impl Page {
    /// Number of child iframe realms.
    #[must_use]
    pub fn frame_count(&self) -> usize {
        #[cfg(feature = "v8")]
        {
            self.iframes.len()
        }
        #[cfg(not(feature = "v8"))]
        {
            0
        }
    }

    /// Evaluate JavaScript in a child iframe realm by document-order index.
    #[cfg(feature = "v8")]
    pub async fn evaluate_in_frame(
        &mut self,
        frame_index: usize,
        script: &str,
    ) -> Result<String, PageError> {
        let frame = self.iframes.get_mut(frame_index).ok_or_else(|| {
            PageError::Evaluation(format!("frame index {frame_index} does not exist"))
        })?;
        frame
            .evaluate(script)
            .await
            .map_err(|error| PageError::Evaluation(error.to_string()))
    }

    /// Navigate a child iframe by document-order index.
    ///
    /// Updates the iframe's `src`, drops any `srcdoc`, and rebuilds the child
    /// realms. The top-level document and history are untouched.
    #[cfg(feature = "v8")]
    pub async fn navigate_frame(&mut self, index: usize, url: &str) -> Result<(), PageError> {
        let iframes = crate::iframe::find_iframes(&self.dom);
        let iframe = iframes
            .get(index)
            .ok_or_else(|| PageError::Navigation(format!("frame index {index} does not exist")))?;
        let node_id = iframe.node_id;
        self.dom.remove_attribute(node_id, "srcdoc");
        // `Dom::set_attribute` appends rather than replacing, so drop the old
        // `src` first; otherwise `find_iframes` keeps reading the stale value.
        self.dom.remove_attribute(node_id, "src");
        self.dom.set_attribute(node_id, "src", url);
        self.html = self.dom.serialize_html(self.dom.document());
        self.load_iframes().await
    }

    /// No-op without V8: child frames have no independent realm to navigate.
    #[cfg(not(feature = "v8"))]
    #[expect(
        clippy::unused_async_trait_impl,
        reason = "signature must match the V8 implementation"
    )]
    pub async fn navigate_frame(&mut self, index: usize, url: &str) -> Result<(), PageError> {
        let _ = (index, url);
        Err(PageError::Navigation(
            "frame navigation requires the v8 feature".into(),
        ))
    }

    /// Load child iframe documents into independent JS realms.
    #[cfg(feature = "v8")]
    pub(super) async fn load_iframes(&mut self) -> Result<(), PageError> {
        self.iframes.clear();
        let iframes = crate::iframe::find_iframes(&self.dom);
        if iframes.is_empty() {
            return Ok(());
        }
        let client = self.make_client()?;
        let profile = self.profile.clone().unwrap_or_default();
        for iframe in iframes {
            let child = if let Some(srcdoc) = iframe.srcdoc.as_deref() {
                crate::iframe::ChildIframe::from_srcdoc(iframe.node_id, srcdoc, &profile).await
            } else if let Some(src) = iframe.src.as_deref() {
                let resolved = url::Url::parse(&self.url)
                    .ok()
                    .and_then(|base| base.join(src).ok())
                    .map_or_else(|| src.to_string(), |url| url.to_string());
                #[cfg(feature = "cdp")]
                let mut resolved = resolved;

                #[cfg(feature = "cdp")]
                let mut fulfilled = None;
                #[cfg(feature = "cdp")]
                if let Some(broker) = self.fetch_broker.clone() {
                    match broker.pause(&resolved, "GET", "Document").await {
                        crate::protocol::intercept::FetchDecision::Continue {
                            url: Some(url),
                            ..
                        } => resolved = url,
                        crate::protocol::intercept::FetchDecision::Continue { .. } => {}
                        crate::protocol::intercept::FetchDecision::Fulfill {
                            status,
                            headers,
                            body,
                        } => fulfilled = Some((status, headers, body)),
                        crate::protocol::intercept::FetchDecision::Fail(reason) => {
                            self.network_log.push(NetworkResource {
                                url: resolved,
                                request_type: "Document",
                                status: 0,
                                headers: Vec::new(),
                                mime_type: None,
                                body: Vec::new(),
                                error: Some(reason),
                            });
                            continue;
                        }
                    }
                }

                #[cfg(feature = "cdp")]
                let fulfilled = fulfilled;
                #[cfg(not(feature = "cdp"))]
                let fulfilled: FulfilledResponse = None;

                let (html, final_url) = if let Some((status, headers, body)) = fulfilled {
                    let content_type = headers
                        .iter()
                        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
                        .map(|(_, value)| value.clone());
                    self.network_log.push(NetworkResource {
                        url: resolved.clone(),
                        request_type: "Document",
                        status,
                        headers,
                        mime_type: content_type.as_deref().map(|value| {
                            value.split(';').next().unwrap_or(value).trim().to_string()
                        }),
                        body: body.clone(),
                        error: None,
                    });
                    (
                        crate::net::decode_body(&body, content_type.as_deref()),
                        resolved,
                    )
                } else {
                    match client
                        .request("GET", &resolved, None, &[], RedirectPolicy::Manual)
                        .await
                    {
                        Ok(resp) => {
                            let content_type = resp.headers.get("content-type").cloned();
                            let final_url = resp.url.clone();
                            self.network_log.push(NetworkResource {
                                url: final_url.clone(),
                                request_type: "Document",
                                status: resp.status,
                                headers: resp
                                    .headers
                                    .iter()
                                    .map(|(name, value)| (name.clone(), value.clone()))
                                    .collect(),
                                mime_type: content_type,
                                body: resp.body.clone(),
                                error: None,
                            });
                            (resp.text(), final_url)
                        }
                        Err(error) => {
                            self.network_log.push(NetworkResource {
                                url: resolved,
                                request_type: "Document",
                                status: 0,
                                headers: Vec::new(),
                                mime_type: None,
                                body: Vec::new(),
                                error: Some(error.to_string()),
                            });
                            continue;
                        }
                    }
                };

                crate::iframe::ChildIframe::from_html_at_url(
                    iframe.node_id,
                    &html,
                    &final_url,
                    &profile,
                )
                .await
            } else {
                continue;
            };
            match child {
                Ok(child) => self.iframes.push(child),
                Err(error) => {
                    tracing::warn!(error = %error, "iframe realm initialization failed");
                }
            }
        }
        self.trim_network_log();
        Ok(())
    }

    /// No-op without V8: iframe elements stay as DOM children.
    #[cfg(not(feature = "v8"))]
    #[expect(
        clippy::needless_pass_by_ref_mut,
        clippy::unused_async_trait_impl,
        reason = "signature must match the V8 implementation"
    )]
    pub(super) async fn load_iframes(&mut self) -> Result<(), PageError> {
        Ok(())
    }

    /// Find the deepest laid-out element containing a viewport point.
    ///
    /// This is a linear walk over the DOM with the layout engine resolving
    /// once; CDP input tests use it to turn `Input.dispatchMouseEvent`
    /// coordinates into a real DOM target. The node count is capped so a
    /// hostile document cannot make a click unbounded.
    pub fn element_at_point(&mut self, x: f64, y: f64) -> Option<NodeId> {
        const MAX_NODES: usize = 20_000;
        let mut engine = crate::layout::LayoutEngine::new(self.viewport);
        let mut best = None;
        let mut best_depth = 0usize;
        let mut visited = 0usize;
        let mut stack = vec![(self.dom.document(), 0usize)];
        while let Some((node, depth)) = stack.pop() {
            if visited >= MAX_NODES {
                break;
            }
            visited += 1;
            let rect = engine.get_bounding_rect(&mut self.dom, node);
            if rect.width > 0.0
                && rect.height > 0.0
                && x >= rect.x
                && x <= rect.right
                && y >= rect.y
                && y <= rect.bottom
                && depth >= best_depth
            {
                best = Some(node);
                best_depth = depth;
            }
            for child in self.dom.child_elements(node) {
                stack.push((child, depth + 1));
            }
        }
        best
    }

    /// Dispatch a DOM mouse event at viewport coordinates.
    pub fn dispatch_mouse_event(
        &mut self,
        event_type: &str,
        x: f64,
        y: f64,
        button: u8,
        click_count: u32,
    ) -> Result<bool, PageError> {
        let node = self
            .element_at_point(x, y)
            .unwrap_or_else(|| self.dom.document());
        let dom_type = match event_type {
            "mousePressed" => "mousedown",
            "mouseReleased" => "mouseup",
            "mouseMoved" => "mousemove",
            "mouseWheel" => "wheel",
            other => other,
        };
        let init = serde_json::json!({
            "bubbles": true,
            "cancelable": true,
            "clientX": x,
            "clientY": y,
            "button": button,
            "buttons": i32::from(event_type == "mousePressed"),
            "detail": click_count,
        });
        let dom_type_json = format!("\"{dom_type}\"");
        let script = format!(
            "globalThis.__hpx_dispatch({}, {dom_type_json}, {init})",
            node.to_f64(),
        );
        let dispatched = self.evaluate(&script)?;
        if event_type == "mouseReleased" && button == 0 {
            let click = format!(
                r#"globalThis.__hpx_dispatch({}, "click", {})"#,
                node.to_f64(),
                init
            );
            let _ = self.evaluate(&click)?;
        }
        Ok(dispatched == "true")
    }

    /// Dispatch a keyboard event to the active element.
    pub fn dispatch_key_event(
        &mut self,
        event_type: &str,
        key: &str,
        code: &str,
        key_code: u32,
        text: Option<&str>,
    ) -> Result<bool, PageError> {
        let active = self.evaluate("globalThis.__hpx_active_element()")?;
        let node_id: i64 = active.parse().unwrap_or(-1);
        if node_id < 0 {
            return Ok(false);
        }
        let dom_type = match event_type {
            "keyDown" | "rawKeyDown" => "keydown",
            "keyUp" => "keyup",
            other => other,
        };
        let init = serde_json::json!({
            "bubbles": true,
            "cancelable": true,
            "key": key,
            "code": code,
            "keyCode": key_code,
            "which": key_code,
        });
        let dom_type_json = format!("\"{dom_type}\"");
        let script = format!("globalThis.__hpx_dispatch_key({node_id}, {dom_type_json}, {init})");
        let dispatched = self.evaluate(&script)?;
        if let Some(text) = text
            && !text.is_empty()
        {
            let insert = format!(
                "globalThis.__hpx_insert_text({node_id}, {})",
                serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string())
            );
            self.evaluate(&insert)?;
        }
        Ok(dispatched == "true")
    }

    /// Insert text into the focused element and fire `input`.
    pub fn insert_text(&mut self, text: &str) -> Result<bool, PageError> {
        let active = self.evaluate("globalThis.__hpx_active_element()")?;
        let node_id: i64 = active.parse().unwrap_or(-1);
        if node_id < 0 {
            return Ok(false);
        }
        let script = format!(
            "globalThis.__hpx_insert_text({node_id}, {})",
            serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string())
        );
        Ok(self.evaluate(&script)? == "true")
    }

    /// Record the current document as a history entry.
    pub fn record_history(&mut self) {
        let url = self.url.clone();
        let html = self.html.clone();
        self.push_history_entry(url, html);
    }

    /// Bounded session history entries as `(url, index)`.
    #[must_use]
    pub fn history(&self) -> Vec<(String, bool)> {
        self.history
            .iter()
            .enumerate()
            .map(|(index, entry)| (entry.url.clone(), index as isize == self.history_index))
            .collect()
    }

    /// Reload the previous history entry.
    pub async fn go_back(&mut self) -> Result<bool, PageError> {
        if self.history_index <= 0 {
            return Ok(false);
        }
        self.history_index -= 1;
        self.restore_history_entry().await?;
        Ok(true)
    }

    /// Reload the next history entry.
    pub async fn go_forward(&mut self) -> Result<bool, PageError> {
        let next = self.history_index + 1;
        if next < 0 || next as usize >= self.history.len() {
            return Ok(false);
        }
        self.history_index = next;
        self.restore_history_entry().await?;
        Ok(true)
    }

    /// Switch to a specific history index.
    pub async fn navigate_history_index(&mut self, index: usize) -> Result<bool, PageError> {
        if index >= self.history.len() {
            return Ok(false);
        }
        self.history_index = index as isize;
        self.restore_history_entry().await?;
        Ok(true)
    }

    pub(super) async fn restore_history_entry(&mut self) -> Result<(), PageError> {
        let Some(entry) = self
            .history
            .get(self.history_index.max(0) as usize)
            .cloned()
        else {
            return Ok(());
        };
        self.reload_html(&entry.html, &entry.url);
        self.load_subresources().await
    }

    pub(super) fn push_history_entry(&mut self, url: String, html: String) {
        if url.is_empty() {
            return;
        }
        // Do not duplicate the entry already at the cursor (a reload or a
        // second push for the same navigation).
        if self
            .history
            .get(self.history_index.max(0) as usize)
            .is_some_and(|entry| entry.url == url && entry.html == html)
        {
            return;
        }
        let keep = (self.history_index + 1).max(0) as usize;
        self.history.truncate(keep);
        self.history.push(HistoryEntry { url, html });
        if self.history.len() > 50 {
            self.history.remove(0);
        }
        self.history_index = self.history.len() as isize - 1;
    }

    /// CSS pixel size of the laid-out document, used by `Page.getLayoutMetrics`.
    #[must_use]
    pub fn content_size(&mut self) -> (f64, f64) {
        let root = self.dom.document();
        let root_element = self
            .dom
            .child_elements(root)
            .into_iter()
            .next()
            .unwrap_or(root);
        let rect = self.node_rect(root_element);
        (rect.width, rect.height)
    }

    /// A CDP box-model quad for a node, in `[x1,y1,x2,y2,x3,y3,x4,y4]` order.
    pub fn node_quad(&mut self, node: NodeId) -> Vec<f64> {
        let rect = self.node_rect(node);
        vec![
            rect.x,
            rect.y,
            rect.right,
            rect.y,
            rect.right,
            rect.bottom,
            rect.x,
            rect.bottom,
        ]
    }
}
