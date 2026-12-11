//! JavaScript evaluation, init scripts, and DOM/runtime synchronization.

#[cfg(any(feature = "cdp", feature = "v8"))]
use std::sync::Arc;
use std::time::Duration;

use super::Page;
#[cfg(feature = "v8")]
use super::extract_title;
#[cfg(feature = "v8")]
use crate::js_runtime::runtime::BrowserJsRuntime;
use crate::{
    js_value::{CallArgument, PropertyInfo, ScriptResult},
    page::PageError,
};

impl Page {
    /// Evaluate JavaScript and let the asynchronous work it schedules settle.
    ///
    /// The script runs synchronously; the JS event loop is then drained so
    /// promise callbacks, timers and `fetch()` continuations scheduled by the
    /// script actually run before the result is returned.
    #[cfg_attr(
        not(feature = "v8"),
        expect(
            clippy::unused_async_trait_impl,
            reason = "signature must match the V8 implementation"
        )
    )]
    pub async fn evaluate_async(&mut self, script: &str) -> Result<serde_json::Value, PageError> {
        #[cfg(feature = "v8")]
        {
            self.ensure_js_runtime();
            if let Some(ref mut rt) = self.js_runtime {
                let result = rt
                    .execute_script_async(script, self.js_event_loop_timeout, self.script_timeout)
                    .await
                    .map_err(|e| PageError::Evaluation(e.to_string()));
                self.sync_dom_from_runtime();
                return result.map(serde_json::Value::String);
            }
        }
        let _ = script;
        Err(PageError::Evaluation(
            "evaluate_async requires v8 feature".into(),
        ))
    }

    /// Set the budget used for draining the JS event loop.
    ///
    /// Applies to [`Page::evaluate_async`] and to the script execution that
    /// follows a navigation.
    pub fn set_js_event_loop_timeout(&mut self, timeout: Duration) {
        self.js_event_loop_timeout = timeout;
    }

    /// Drain pending JavaScript work (promise callbacks, timers, `fetch()`
    /// continuations) without evaluating a new script.
    ///
    /// Asynchronous test harnesses such as WPT's `testharness.js` complete
    /// their work in timers and promises, so a runner that only re-evaluates a
    /// probe expression would never observe completion.
    pub async fn pump_javascript(&mut self) {
        self.drain_js_event_loop().await;
    }

    /// Register a script that runs at the start of every new document.
    ///
    /// This backs CDP `Page.addScriptToEvaluateOnNewDocument`. Scripts run
    /// before the document's own inline and external scripts, matching Chrome.
    pub fn add_init_script(&mut self, source: String) {
        self.init_scripts.push(source);
        self.init_scripts_ran = false;
    }

    /// Run registered init scripts once for the current document.
    pub(super) fn execute_init_scripts(&mut self) {
        if self.init_scripts_ran {
            return;
        }
        self.init_scripts_ran = true;
        if self.init_scripts.is_empty() {
            return;
        }
        #[cfg(feature = "v8")]
        {
            self.ensure_js_runtime();
            let timeout = self.script_timeout;
            let scripts = self.init_scripts.clone();
            if let Some(ref mut rt) = self.js_runtime {
                for script in &scripts {
                    if let Err(error) = rt.execute_script_with_timeout(script, timeout) {
                        tracing::warn!(error = %error, "init script execution failed");
                    }
                }
            }
        }
        #[cfg(not(feature = "v8"))]
        {
            self.init_scripts.clear();
        }
    }

    /// Override the user agent used by requests and `navigator.userAgent`.
    pub fn set_user_agent_override(&mut self, user_agent: Option<String>) {
        self.user_agent_override = user_agent;
        self.client = None;
        #[cfg(feature = "v8")]
        {
            if let Some(user_agent) = self.user_agent_override.clone() {
                self.ensure_js_runtime();
                if let Some(ref mut rt) = self.js_runtime {
                    rt.set_user_agent(&user_agent);
                    rt.run_page_init();
                }
            }
        }
        #[cfg(feature = "v8")]
        self.refresh_fetch_client();
    }

    /// Attach the CDP `Fetch` broker used to pause navigations.
    #[cfg(feature = "cdp")]
    pub fn set_fetch_broker(&mut self, broker: Arc<crate::protocol::intercept::FetchBroker>) {
        self.fetch_broker = Some(broker);
    }

    /// Set headers appended to every navigation and subresource request.
    pub fn set_extra_headers(&mut self, headers: Vec<(String, String)>) {
        self.extra_headers = headers;
        self.client = None;
        #[cfg(feature = "v8")]
        self.refresh_fetch_client();
    }

    /// Set the layout viewport used by CDP `Emulation.setDeviceMetricsOverride`.
    pub fn set_viewport(&mut self, width: f32, height: f32, device_pixel_ratio: f32) {
        self.viewport = crate::layout::Viewport {
            width: width.max(1.0),
            height: height.max(1.0),
            device_pixel_ratio: device_pixel_ratio.max(0.1),
        };
    }

    /// The current layout viewport.
    #[must_use]
    pub fn viewport(&self) -> crate::layout::Viewport {
        self.viewport
    }

    /// Set the wall-clock budget for one synchronous script.
    pub fn set_script_timeout(&mut self, timeout: Duration) {
        self.script_timeout = timeout;
    }

    /// The current per-script wall-clock budget.
    #[must_use]
    pub fn script_timeout(&self) -> Duration {
        self.script_timeout
    }

    /// Evaluate JavaScript using V8.
    ///
    /// Returns an error when the `v8` feature is disabled instead of silently
    /// pretending the script evaluated to `undefined`.
    pub fn evaluate(&mut self, script: &str) -> Result<String, PageError> {
        #[cfg(feature = "v8")]
        {
            self.ensure_js_runtime();
            if let Some(ref mut rt) = self.js_runtime {
                let result = rt
                    .execute_script_with_timeout(script, self.script_timeout)
                    .map_err(|e| PageError::Evaluation(e.to_string()));
                self.sync_dom_from_runtime();
                return result;
            }
        }
        let _ = script;
        Err(PageError::Evaluation(
            "JavaScript evaluation requires the `v8` feature".to_string(),
        ))
    }

    /// Evaluate JavaScript and return a structured result for CDP.
    ///
    /// Unlike [`Page::evaluate`], objects and arrays are preserved as JSON
    /// instead of being flattened by `Value::to_string`.
    pub fn evaluate_result(&mut self, script: &str) -> Result<ScriptResult, PageError> {
        self.evaluate_result_inner(script, false)
            .map(|(result, _)| result)
    }

    /// Like [`Self::evaluate_result`], but retains object/function results as
    /// a live handle for `Runtime.callFunctionOn`.
    pub fn evaluate_result_with_handle(
        &mut self,
        script: &str,
    ) -> Result<(ScriptResult, Option<u64>), PageError> {
        self.evaluate_result_inner(script, true)
    }

    #[cfg_attr(
        not(feature = "v8"),
        expect(
            clippy::needless_pass_by_ref_mut,
            clippy::unused_self,
            reason = "the V8 implementation mutates the runtime"
        )
    )]
    pub(super) fn evaluate_result_inner(
        &mut self,
        script: &str,
        keep_object: bool,
    ) -> Result<(ScriptResult, Option<u64>), PageError> {
        #[cfg(feature = "v8")]
        {
            self.ensure_js_runtime();
            if let Some(ref mut rt) = self.js_runtime {
                let result = if keep_object {
                    rt.execute_script_object_with_timeout(script, self.script_timeout)
                } else {
                    rt.execute_script_result_with_timeout(script, self.script_timeout)
                        .map(|result| (result, None))
                }
                .map_err(|e| PageError::Evaluation(e.to_string()));
                self.sync_dom_from_runtime();
                return result;
            }
        }
        let _ = (script, keep_object);
        Err(PageError::Evaluation(
            "evaluate_result requires v8 feature".into(),
        ))
    }

    /// Evaluate an expression that may return a Promise and wait for it to
    /// settle before reading the result.
    ///
    /// `Runtime.evaluate` with `awaitPromise: true` routes here. The wrapper
    /// keeps the resolved value in a global so the synchronous result reader
    /// can serialise it with the same rules as [`Page::evaluate_result`].
    pub async fn evaluate_await_result(
        &mut self,
        expression: &str,
    ) -> Result<ScriptResult, PageError> {
        self.evaluate_await_inner(expression, false)
            .await
            .map(|(result, _)| result)
    }

    /// Like [`Self::evaluate_await_result`], but retains object/function
    /// results as a live handle.
    pub async fn evaluate_await_result_with_handle(
        &mut self,
        expression: &str,
    ) -> Result<(ScriptResult, Option<u64>), PageError> {
        self.evaluate_await_inner(expression, true).await
    }

    #[cfg_attr(
        not(feature = "v8"),
        expect(
            clippy::needless_pass_by_ref_mut,
            clippy::unused_async_trait_impl,
            reason = "the V8 implementation mutates the runtime"
        )
    )]
    pub(super) async fn evaluate_await_inner(
        &mut self,
        expression: &str,
        keep_object: bool,
    ) -> Result<(ScriptResult, Option<u64>), PageError> {
        #[cfg(feature = "v8")]
        {
            self.ensure_js_runtime();
            let event_loop_timeout = self.js_event_loop_timeout;
            let script_timeout = self.script_timeout;
            let wrapped = format!(
                "globalThis.__hpx_await_result = {{ state: 'pending' }};\n\
                 (async () => {{\n\
                   try {{ globalThis.__hpx_await_result = {{ state: 'fulfilled', value: await ({expression}) }}; }}\n\
                   catch (error) {{ globalThis.__hpx_await_result = {{ state: 'rejected', error: String(error && error.stack || error) }}; }}\n\
                 }})();"
            );
            if let Some(ref mut rt) = self.js_runtime {
                rt.execute_script_async(&wrapped, event_loop_timeout, script_timeout)
                    .await
                    .map_err(|e| PageError::Evaluation(e.to_string()))?;
                let state = rt
                    .execute_script_result_with_timeout(
                        "globalThis.__hpx_await_result.state",
                        script_timeout,
                    )
                    .map_err(|e| PageError::Evaluation(e.to_string()))?;
                if state.value.as_ref().and_then(serde_json::Value::as_str) == Some("rejected") {
                    let error = rt
                        .execute_script_result_with_timeout(
                            "globalThis.__hpx_await_result.error",
                            script_timeout,
                        )
                        .map_err(|e| PageError::Evaluation(e.to_string()))?;
                    self.sync_dom_from_runtime();
                    return Err(PageError::Evaluation(
                        error
                            .value
                            .and_then(|v| v.as_str().map(ToString::to_string))
                            .unwrap_or_else(|| "promise rejected".into()),
                    ));
                }
                let result = if keep_object {
                    rt.execute_script_object_with_timeout(
                        "globalThis.__hpx_await_result.value",
                        script_timeout,
                    )
                } else {
                    rt.execute_script_result_with_timeout(
                        "globalThis.__hpx_await_result.value",
                        script_timeout,
                    )
                    .map(|result| (result, None))
                }
                .map_err(|e| PageError::Evaluation(e.to_string()));
                self.sync_dom_from_runtime();
                return result;
            }
        }
        let _ = (expression, keep_object);
        Err(PageError::Evaluation(
            "evaluate_await_result requires v8 feature".into(),
        ))
    }

    /// Invoke a CDP function declaration against a live handle/argument set.
    ///
    /// Returns the structured result and, when the result is an object or
    /// function, a live handle callers can address as `obj-<id>`.
    #[cfg_attr(
        not(feature = "v8"),
        expect(
            clippy::unused_async_trait_impl,
            reason = "signature must match the V8 implementation"
        )
    )]
    pub async fn call_function_on(
        &mut self,
        this: Option<CallArgument>,
        declaration: &str,
        arguments: &[CallArgument],
        await_promise: bool,
    ) -> Result<(ScriptResult, Option<u64>), PageError> {
        #[cfg(feature = "v8")]
        {
            self.ensure_js_runtime();
            let event_loop_timeout = self.js_event_loop_timeout;
            let script_timeout = self.script_timeout;
            if let Some(ref mut rt) = self.js_runtime {
                let result = rt
                    .call_function_on(
                        this,
                        declaration,
                        arguments,
                        await_promise,
                        event_loop_timeout,
                        script_timeout,
                    )
                    .await
                    .map_err(|e| PageError::Evaluation(e.to_string()));
                self.sync_dom_from_runtime();
                return result;
            }
        }
        let _ = (this, declaration, arguments, await_promise);
        Err(PageError::Evaluation(
            "callFunctionOn requires v8 feature".into(),
        ))
    }

    /// Release a live object handle created by a previous evaluation.
    pub fn release_object(&mut self, object_id: u64) -> bool {
        #[cfg(feature = "v8")]
        {
            if let Some(ref mut rt) = self.js_runtime {
                return rt.release_object(object_id);
            }
        }
        let _ = object_id;
        false
    }

    /// Enumerate properties of a live object or DOM node.
    pub fn get_properties(
        &mut self,
        target: CallArgument,
        own_only: bool,
    ) -> Result<Vec<PropertyInfo>, PageError> {
        #[cfg(feature = "v8")]
        {
            self.ensure_js_runtime();
            if let Some(ref mut rt) = self.js_runtime {
                let result = rt
                    .get_properties(&target, own_only)
                    .map_err(|e| PageError::Evaluation(e.to_string()));
                self.sync_dom_from_runtime();
                return result;
            }
        }
        let _ = (target, own_only);
        Err(PageError::Evaluation(
            "getProperties requires v8 feature".into(),
        ))
    }

    /// Copy JS DOM mutations back into the page DOM.
    ///
    /// `BrowserJsRuntime` owns the live DOM; `Page` keeps a layout copy.
    /// After scripts/evaluate, serialize the runtime document and rebuild the
    /// page copy so extraction, CDP and screenshots see JS-rendered content.
    #[cfg(feature = "v8")]
    pub(super) fn sync_dom_from_runtime(&mut self) {
        let Some(html) = self
            .js_runtime
            .as_ref()
            .and_then(BrowserJsRuntime::dom_html)
        else {
            return;
        };
        if html == self.html {
            return;
        }
        self.html = html;
        self.dom = crate::html_parser::parse_html(&self.html);
        self.title = extract_title(&self.html);
        self.refresh_meta_csp();
    }

    /// Lazily create the V8 runtime from current page HTML.
    #[cfg(feature = "v8")]
    pub(super) fn ensure_js_runtime(&mut self) {
        if self.js_runtime.is_some() {
            return;
        }
        let rt_dom = crate::html_parser::parse_html(&self.html);
        match BrowserJsRuntime::with_net_config_and_session(
            rt_dom,
            url::Url::parse(&self.url).ok(),
            Arc::clone(&self.net_config),
            Arc::clone(&self.session),
        ) {
            Ok(mut rt) => {
                if let Some(user_agent) = &self.user_agent_override {
                    rt.set_user_agent(user_agent);
                    rt.run_page_init();
                }
                if let Ok(client) = self.make_client() {
                    rt.set_fetch_client(client);
                }
                self.js_runtime = Some(rt);
            }
            Err(e) => tracing::error!("BrowserJsRuntime init failed in ensure_js_runtime: {e}"),
        }
        self.sync_runtime_csp();
    }

    /// Execute all inline `<script>` tags (those without `src`) in document order.
    ///
    /// With the `v8` feature, scripts run in the page's persistent `BrowserJsRuntime`
    /// so globals set by inline scripts are accessible via `evaluate()`.
    pub fn execute_inline_scripts(&mut self) -> Result<(), PageError> {
        if self.inline_scripts_ran {
            return Ok(());
        }
        self.inline_scripts_ran = true;
        let scripts = self.collect_inline_scripts();
        if scripts.is_empty() {
            return Ok(());
        }

        #[cfg(feature = "v8")]
        {
            self.ensure_js_runtime();
            let timeout = self.script_timeout;
            if let Some(ref mut rt) = self.js_runtime {
                for script in &scripts {
                    if let Err(e) = rt.execute_script_with_timeout(script, timeout) {
                        tracing::warn!(error = %e, "inline script execution failed");
                    }
                }
            }
        }

        #[cfg(not(feature = "v8"))]
        {
            for script in &scripts {
                tracing::warn!(len = script.len(), "inline script skipped (no v8)");
            }
        }

        #[cfg(feature = "v8")]
        self.sync_dom_from_runtime();
        Ok(())
    }

    /// Execute all scripts (inline + external) in document order.
    ///
    /// Inline scripts are executed first, then external scripts from the
    /// provided list (filtered to `ResourceType::Script`).
    /// Script errors are logged as warnings and do not stop execution.
    pub fn execute_scripts(
        &mut self,
        external_scripts: &[crate::resource_loader::LoadedResource],
    ) -> Result<(), PageError> {
        use crate::resource_loader::ResourceType;

        self.execute_inline_scripts()?;

        for script in external_scripts {
            if script.resource_type != ResourceType::Script {
                continue;
            }
            #[cfg(feature = "v8")]
            {
                self.ensure_js_runtime();
                let timeout = self.script_timeout;
                if let Some(ref mut rt) = self.js_runtime
                    && let Err(e) = rt.execute_script_with_timeout(&script.content, timeout)
                {
                    tracing::warn!(url = %script.url, error = %e, "external script execution failed");
                }
            }
            #[cfg(not(feature = "v8"))]
            {
                tracing::debug!(url = %script.url, "external script skipped (no v8)");
            }
        }

        #[cfg(feature = "v8")]
        self.sync_dom_from_runtime();
        Ok(())
    }

    /// Collect text content of inline `<script>` elements (no `src` attribute)
    /// in document order.
    pub fn collect_inline_scripts(&self) -> Vec<String> {
        self.dom.collect_inline_scripts()
    }

    /// Resolve subresource URLs that are relative to the document.
    ///
    /// The HTML parser leaves `<script src="/app.js">` untouched, while the
    /// network layer only accepts absolute URLs; resolve them against the
    /// page URL before fetching, like a browser does.
    pub(super) fn resolve_resource_urls(
        &self,
        resources: Vec<crate::resource_loader::ResourceUrl>,
    ) -> Vec<crate::resource_loader::ResourceUrl> {
        let Ok(base) = url::Url::parse(&self.url) else {
            return resources;
        };
        resources
            .into_iter()
            .map(|mut resource| {
                if url::Url::parse(&resource.url).is_err()
                    && let Ok(resolved) = base.join(&resource.url)
                {
                    resource.url = resolved.to_string();
                }
                resource
            })
            .collect()
    }

    /// Execute inline and external scripts in document order.
    ///
    /// Browsers run scripts in the order the parser reaches them, and pages
    /// depend on that: an inline script that calls a function defined by an
    /// earlier `<script src>` fails if inline scripts are hoisted above
    /// external ones.
    #[cfg_attr(
        not(feature = "v8"),
        expect(
            clippy::needless_pass_by_ref_mut,
            reason = "the V8 implementation mutates the DOM"
        )
    )]
    pub(super) fn execute_document_scripts(
        &mut self,
        external_scripts: &[crate::resource_loader::LoadedResource],
    ) -> Result<(), PageError> {
        use crate::resource_loader::ResourceType;

        enum ScriptSource {
            Inline(String),
            External(String),
        }

        let base = url::Url::parse(&self.url).ok();
        let script_ids = self
            .dom
            .get_elements_by_tag_name(self.dom.document(), "script");
        let mut sources = Vec::with_capacity(script_ids.len());
        for script_id in script_ids {
            let Some(element) = crate::dom::DomElement::new(&self.dom, script_id) else {
                continue;
            };
            if let Some(src) = element.attr("src").map(str::to_string) {
                let resolved = base
                    .as_ref()
                    .and_then(|base| base.join(&src).ok())
                    .map_or_else(|| src.clone(), |url| url.to_string());
                sources.push(ScriptSource::External(resolved));
            } else {
                let content = self.dom.text_content(script_id);
                if !content.is_empty() {
                    sources.push(ScriptSource::Inline(content));
                }
            }
        }

        for source in sources {
            let (code, url) = match source {
                ScriptSource::Inline(code) => (code, None),
                ScriptSource::External(url) => {
                    let Some(resource) = external_scripts.iter().find(|resource| {
                        resource.resource_type == ResourceType::Script && resource.url == url
                    }) else {
                        continue;
                    };
                    (resource.content.clone(), Some(resource.url.clone()))
                }
            };
            #[cfg(feature = "v8")]
            {
                self.ensure_js_runtime();
                let timeout = self.script_timeout;
                if let Some(ref mut rt) = self.js_runtime
                    && let Err(error) = rt.execute_script_with_timeout(&code, timeout)
                {
                    match &url {
                        Some(url) => {
                            tracing::warn!(url = %url, error = %error, "external script execution failed");
                        }
                        None => {
                            tracing::warn!(error = %error, "inline script execution failed");
                        }
                    }
                }
            }
            #[cfg(not(feature = "v8"))]
            {
                let _ = code;
                tracing::debug!(url = ?url, "script skipped (no v8)");
            }
        }
        Ok(())
    }
}
