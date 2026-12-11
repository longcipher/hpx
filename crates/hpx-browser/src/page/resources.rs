//! Subresource discovery, filtering, and loading.

use std::collections::HashSet;

use super::{MAX_NETWORK_LOG_BYTES, Page, csp_directive_for};
#[cfg(feature = "cdp")]
use crate::resource_loader::NetworkResource;
use crate::{
    page::PageError,
    resource_loader::{
        ResourceType, extract_resource_urls, fetch_resources_with_log, filter_by_block_types,
    },
};

impl Page {
    /// Apply external stylesheets by injecting them as `<style>` tags in `<head>`.
    pub fn apply_stylesheets(&mut self, styles: &[crate::resource_loader::LoadedResource]) {
        use crate::resource_loader::ResourceType;

        let css: Vec<String> = styles
            .iter()
            .filter(|style| style.resource_type == ResourceType::Stylesheet)
            .map(|style| style.content.clone())
            .collect();
        self.dom.inject_stylesheets(&css);
        // Keep the raw HTML used to bootstrap a fresh V8 runtime in sync, so
        // external CSS is present when scripts first run.
        self.html = self.dom.serialize_html(self.dom.document());
        #[cfg(feature = "v8")]
        if let Some(rt) = self.js_runtime.as_mut() {
            for stylesheet in &css {
                rt.append_style(stylesheet);
            }
        }
    }

    /// Set which resource types to block during subresource loading.
    pub fn set_subresource_block_types(&mut self, types: HashSet<ResourceType>) {
        self.subresource_block_types = types;
    }

    /// Orchestrate the full subresource loading pipeline:
    /// discover → filter → fetch → apply CSS → execute scripts.
    pub async fn load_subresources(&mut self) -> Result<(), PageError> {
        self.execute_init_scripts();
        let resources = extract_resource_urls(&self.dom);
        let resources = self.resolve_resource_urls(resources);
        let filtered = filter_by_block_types(resources, &self.subresource_block_types);
        let filtered = self.filter_by_csp(filtered);
        if filtered.is_empty() {
            // No external sub-resources, but the document's inline scripts
            // still belong to the page: run them (and let their asynchronous
            // work settle) before reporting the page as loaded.
            let has_inline_scripts = !self.collect_inline_scripts().is_empty();
            self.execute_inline_scripts()?;
            if has_inline_scripts {
                self.drain_js_event_loop().await;
            }
            self.html = self.dom.serialize_html(self.dom.document());
            self.load_iframes().await?;
            return Ok(());
        }
        // Route subresources through the SSRF-guarded client so private
        // networks referenced by page markup are rejected like main-document
        // navigations are.
        let client = self.make_client()?;

        // CDP Fetch interception can pause, redirect, fulfill, or fail any
        // subresource before it reaches the network.
        #[cfg(feature = "cdp")]
        let mut to_fetch = filtered;
        #[cfg(not(feature = "cdp"))]
        let to_fetch = filtered;
        #[cfg(feature = "cdp")]
        let mut intercepted = Vec::new();
        #[cfg(feature = "cdp")]
        let mut intercepted_log = Vec::new();
        #[cfg(feature = "cdp")]
        {
            if let Some(broker) = self.fetch_broker.clone() {
                let mut pending = Vec::new();
                for mut resource in std::mem::take(&mut to_fetch) {
                    match broker
                        .pause(
                            &resource.url,
                            "GET",
                            crate::resource_loader::cdp_request_type(resource.resource_type),
                        )
                        .await
                    {
                        crate::protocol::intercept::FetchDecision::Continue {
                            url: Some(url),
                            ..
                        } => {
                            resource.url = url;
                            pending.push(resource);
                        }
                        crate::protocol::intercept::FetchDecision::Continue {
                            url: None, ..
                        } => {
                            pending.push(resource);
                        }
                        crate::protocol::intercept::FetchDecision::Fulfill {
                            status,
                            headers,
                            body,
                        } => {
                            let content_type_header = headers
                                .iter()
                                .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
                                .map(|(_, value)| value.clone());
                            let content_type = content_type_header.as_deref().map(|value| {
                                value.split(';').next().unwrap_or(value).trim().to_string()
                            });
                            intercepted.push(crate::resource_loader::LoadedResource {
                                url: resource.url.clone(),
                                resource_type: resource.resource_type,
                                content: crate::net::decode_body(
                                    &body,
                                    content_type_header.as_deref(),
                                ),
                                content_type: content_type.clone(),
                            });
                            intercepted_log.push(NetworkResource {
                                url: resource.url,
                                request_type: crate::resource_loader::cdp_request_type(
                                    resource.resource_type,
                                ),
                                status,
                                headers,
                                mime_type: content_type,
                                body,
                                error: None,
                            });
                        }
                        crate::protocol::intercept::FetchDecision::Fail(reason) => {
                            intercepted_log.push(NetworkResource {
                                url: resource.url,
                                request_type: crate::resource_loader::cdp_request_type(
                                    resource.resource_type,
                                ),
                                status: 0,
                                headers: Vec::new(),
                                mime_type: None,
                                body: Vec::new(),
                                error: Some(reason),
                            });
                        }
                    }
                }
                to_fetch = pending;
            }
        }

        let (loaded, network_log) =
            fetch_resources_with_log(&client, to_fetch, &self.subresource_block_types, 6).await;
        #[cfg(feature = "cdp")]
        let (loaded, network_log) = {
            let mut loaded = loaded;
            let mut network_log = network_log;
            loaded.extend(intercepted);
            network_log.extend(intercepted_log);
            (loaded, network_log)
        };
        self.network_log.extend(network_log);
        self.trim_network_log();

        let styles: Vec<_> = loaded
            .iter()
            .filter(|r| r.resource_type == ResourceType::Stylesheet)
            .cloned()
            .collect();
        let scripts: Vec<_> = loaded
            .iter()
            .filter(|r| r.resource_type == ResourceType::Script)
            .cloned()
            .collect();

        // Only pages that actually ran scripts can have pending JS work.
        // Draining the event loop for a script-less page would burn the whole
        // settle budget on every navigation for nothing.
        let ran_scripts = !scripts.is_empty() || !self.collect_inline_scripts().is_empty();

        self.apply_stylesheets(&styles);
        self.execute_document_scripts(&scripts)?;
        if ran_scripts {
            self.drain_js_event_loop().await;
        }

        // Sync html field with DOM state (stylesheets injected as <style> tags).
        self.html = self.dom.serialize_html(self.dom.document());
        self.load_iframes().await?;

        Ok(())
    }

    /// Keep the newest network bodies within the page's total log budget.
    pub(super) fn trim_network_log(&mut self) {
        let mut total = 0usize;
        for resource in self.network_log.iter_mut().rev() {
            total = total.saturating_add(resource.body.len());
            if total > MAX_NETWORK_LOG_BYTES {
                resource.body.clear();
            }
        }
    }

    /// Drain the JS event loop so the asynchronous work scheduled by the
    /// page's scripts (promise callbacks, timers, `fetch()` continuations)
    /// settles before the page is considered loaded.
    #[cfg(feature = "v8")]
    pub(super) async fn drain_js_event_loop(&mut self) {
        if let Some(ref mut rt) = self.js_runtime {
            rt.drain_event_loop(self.js_event_loop_timeout).await;
        }
        self.sync_dom_from_runtime();
    }

    /// No-op without the `v8` feature.
    #[cfg(not(feature = "v8"))]
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "signature must match the V8 implementation"
    )]
    pub(super) async fn drain_js_event_loop(&mut self) {}

    /// Drop the resources the page's Content Security Policy forbids.
    ///
    /// Each resource type maps to the CSP directive that governs it
    /// (`script-src-elem`, `style-src-elem`, `img-src`, `font-src`,
    /// `media-src`). Relative URLs are resolved against the page URL before
    /// the check, exactly like a browser resolves them.
    pub(super) fn filter_by_csp(
        &self,
        resources: Vec<crate::resource_loader::ResourceUrl>,
    ) -> Vec<crate::resource_loader::ResourceUrl> {
        if !self.csp_enforced || (self.csp_headers.is_empty() && self.csp_meta.is_empty()) {
            return resources;
        }
        let Some(origin) = self.page_origin() else {
            return resources;
        };

        resources
            .into_iter()
            .filter(|resource| {
                let resolved = origin.join(&resource.url).ok();
                let Some(url) = resolved else {
                    tracing::debug!(
                        url = %resource.url,
                        "resource URL could not be resolved against the page URL; blocked by CSP"
                    );
                    return false;
                };
                let directive = csp_directive_for(resource.resource_type);
                let allowed = self
                    .csp_headers
                    .allows_url(directive, &url, &origin)
                    .allowed
                    && self.csp_meta.allows_url(directive, &url, &origin).allowed;
                if !allowed {
                    tracing::debug!(
                        url = %resource.url,
                        directive = directive.as_str(),
                        "resource blocked by Content-Security-Policy"
                    );
                }
                allowed
            })
            .collect()
    }
}
