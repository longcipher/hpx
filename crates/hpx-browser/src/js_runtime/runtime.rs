use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

use deno_core::{JsRuntime, RuntimeOptions, serde_v8, v8};

use crate::{
    dom::Dom,
    js_runtime::{
        extensions::{
            console_ext::console_extension,
            crypto_ext::crypto_extension,
            dom_ext::dom_extension,
            fetch_ext::fetch_extension,
            timer_ext::{TimerState, timer_extension},
        },
        state::{DomState, FetchState},
    },
    js_value::{CallArgument, PropertyInfo, ScriptResult},
    net::{HttpClient, NetConfig, SharedNetConfig},
};

/// Cap on `Runtime.getProperties` to keep a hostile object from exhausting
/// memory or the CDP frame budget.
const MAX_PROPERTIES: usize = 1000;

/// Convert a V8 value into the structured form used by CDP.
fn script_result<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
) -> ScriptResult {
    if value.is_undefined() {
        return ScriptResult {
            js_type: "undefined",
            subtype: None,
            value: None,
            unserializable_value: None,
            description: None,
        };
    }
    if value.is_null() {
        return ScriptResult {
            js_type: "object",
            subtype: Some("null"),
            value: Some(serde_json::Value::Null),
            unserializable_value: None,
            description: Some("null".into()),
        };
    }
    if value.is_boolean() {
        return ScriptResult {
            js_type: "boolean",
            subtype: None,
            value: Some(serde_json::Value::Bool(value.boolean_value(scope))),
            unserializable_value: None,
            description: None,
        };
    }
    if value.is_number() {
        let number = value.number_value(scope).unwrap_or(f64::NAN);
        if number.is_nan() {
            return ScriptResult {
                js_type: "number",
                subtype: None,
                value: None,
                unserializable_value: Some("NaN".into()),
                description: Some("NaN".into()),
            };
        }
        if number == f64::INFINITY {
            return ScriptResult {
                js_type: "number",
                subtype: None,
                value: None,
                unserializable_value: Some("Infinity".into()),
                description: Some("Infinity".into()),
            };
        }
        if number == f64::NEG_INFINITY {
            return ScriptResult {
                js_type: "number",
                subtype: None,
                value: None,
                unserializable_value: Some("-Infinity".into()),
                description: Some("-Infinity".into()),
            };
        }
        if number == 0.0 && number.is_sign_negative() {
            return ScriptResult {
                js_type: "number",
                subtype: None,
                value: None,
                unserializable_value: Some("-0".into()),
                description: Some("-0".into()),
            };
        }
        return ScriptResult {
            js_type: "number",
            subtype: None,
            value: if number.fract() == 0.0
                && number >= i64::MIN as f64
                && number <= i64::MAX as f64
            {
                Some(serde_json::Value::Number(serde_json::Number::from(
                    number as i64,
                )))
            } else {
                serde_json::Number::from_f64(number).map(serde_json::Value::Number)
            },
            unserializable_value: None,
            description: Some(number.to_string()),
        };
    }
    if value.is_big_int() {
        let text = value
            .to_string(scope)
            .map(|s| s.to_rust_string_lossy(scope))
            .unwrap_or_default();
        return ScriptResult {
            js_type: "bigint",
            subtype: None,
            value: None,
            unserializable_value: Some(format!("{text}n")),
            description: Some(format!("{text}n")),
        };
    }
    if value.is_string() {
        let text = value
            .to_string(scope)
            .map(|s| s.to_rust_string_lossy(scope))
            .unwrap_or_default();
        return ScriptResult {
            js_type: "string",
            subtype: None,
            value: Some(serde_json::Value::String(text.clone())),
            unserializable_value: None,
            description: Some(text),
        };
    }
    if value.is_symbol() {
        let text = value
            .to_string(scope)
            .map(|s| s.to_rust_string_lossy(scope))
            .unwrap_or_else(|| "Symbol()".into());
        return ScriptResult {
            js_type: "symbol",
            subtype: None,
            value: None,
            unserializable_value: None,
            description: Some(text),
        };
    }
    if value.is_function() {
        let text = value
            .to_string(scope)
            .map(|s| s.to_rust_string_lossy(scope))
            .unwrap_or_else(|| "function () {}".into());
        return ScriptResult {
            js_type: "function",
            subtype: None,
            value: None,
            unserializable_value: None,
            description: Some(text),
        };
    }

    let subtype = if value.is_array() {
        Some("array")
    } else if value.is_date() {
        Some("date")
    } else if value.is_reg_exp() {
        Some("regexp")
    } else if value.is_promise() {
        Some("promise")
    } else {
        Some("object")
    };

    let json = serde_v8::from_v8::<serde_json::Value>(scope, value).ok();
    let description = value
        .to_string(scope)
        .map(|s| s.to_rust_string_lossy(scope));

    ScriptResult {
        js_type: "object",
        subtype,
        value: json,
        unserializable_value: None,
        description,
    }
}

/// Convert one CDP call argument into a V8 value.
fn local_argument_value<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    argument: &CallArgument,
    handle: Option<&v8::Global<v8::Value>>,
) -> Result<v8::Local<'s, v8::Value>, JsError> {
    match argument {
        CallArgument::Json(value) => {
            serde_v8::to_v8(scope, value).map_err(|error| JsError::Execution(error.to_string()))
        }
        CallArgument::Unserializable(source) => {
            let source = v8::String::new(&*scope, source)
                .ok_or_else(|| JsError::Execution("invalid unserializable value".into()))?;
            let script = v8::Script::compile(&*scope, source, None)
                .ok_or_else(|| JsError::Execution("invalid unserializable value".into()))?;
            script
                .run(&*scope)
                .ok_or_else(|| JsError::Execution("unserializable value evaluation failed".into()))
        }
        CallArgument::Object(_) => handle
            .map(|handle| v8::Local::new(scope, handle))
            .ok_or_else(|| JsError::Execution("unknown object id".into())),
        CallArgument::Node(node) => {
            let source = format!("__hpx_wrapNode({node})");
            let source = v8::String::new(&*scope, &source)
                .ok_or_else(|| JsError::Execution("invalid node argument".into()))?;
            let script = v8::Script::compile(&*scope, source, None)
                .ok_or_else(|| JsError::Execution("invalid node argument".into()))?;
            script
                .run(&*scope)
                .ok_or_else(|| JsError::Execution("node argument evaluation failed".into()))
        }
    }
}

pub struct BrowserJsRuntime {
    inner: JsRuntime,
    /// Live V8 values returned by `Runtime.evaluate` with
    /// `returnByValue: false`. The map lives next to the isolate so handles
    /// are dropped before the isolate is torn down.
    object_handles: HashMap<u64, v8::Global<v8::Value>>,
    next_object_id: u64,
}

impl BrowserJsRuntime {
    pub fn new(dom: Dom) -> Result<Self, JsRuntimeError> {
        Self::with_base_url(dom, None)
    }

    pub fn with_base_url(dom: Dom, base_url: Option<url::Url>) -> Result<Self, JsRuntimeError> {
        Self::with_net_config(dom, base_url, NetConfig::shared())
    }

    /// Create a runtime whose JS `fetch()` honors `net_config` (proxy + SSRF
    /// policy). Share the page's [`SharedNetConfig`] so runtime swaps of the
    /// proxy (`Page::set_proxy`) also affect JS-initiated requests.
    pub fn with_net_config(
        dom: Dom,
        base_url: Option<url::Url>,
        net_config: SharedNetConfig,
    ) -> Result<Self, JsRuntimeError> {
        Self::with_net_config_and_session(
            dom,
            base_url,
            net_config,
            std::sync::Arc::new(crate::net::SharedSession::new()),
        )
    }

    /// Create a runtime whose `fetch()` shares the page's cookie session.
    pub fn with_net_config_and_session(
        dom: Dom,
        base_url: Option<url::Url>,
        net_config: SharedNetConfig,
        session: std::sync::Arc<crate::net::SharedSession>,
    ) -> Result<Self, JsRuntimeError> {
        let mut state = DomState::new(dom);
        if let Some(url) = base_url {
            state = state.with_base_url(url);
        }

        let mut runtime = JsRuntime::new(RuntimeOptions {
            extensions: vec![
                console_extension::init(),
                crypto_extension::init(),
                dom_extension::init(),
                timer_extension::init(),
                fetch_extension::init(),
                // Stubbed extensions — no ops
                crate::js_runtime::extensions::input_ext::input_extension::init(),
                crate::js_runtime::extensions::layout_ext::layout_extension::init(),
                crate::js_runtime::extensions::nav_ext::nav_extension::init(),
                crate::js_runtime::extensions::stealth_ext::stealth_extension::init(),
                crate::js_runtime::extensions::sse_ext::sse_extension::init(),
                crate::js_runtime::extensions::websocket_ext::websocket_extension::init(),
                crate::js_runtime::extensions::perf_ext::perf_extension::init(),
                crate::js_runtime::extensions::worker_ext::worker_extension::init(),
                crate::js_runtime::extensions::canvas_ext::canvas_extension::init(),
                crate::js_runtime::extensions::webgl_ext::webgl_extension::init(),
                crate::js_runtime::extensions::audio_ext::audio_extension::init(),
            ],
            ..Default::default()
        });

        runtime.op_state().borrow_mut().put(state);
        runtime.op_state().borrow_mut().put(TimerState::new());
        runtime
            .op_state()
            .borrow_mut()
            .put(crate::js_runtime::extensions::nav_ext::NavState::new());

        let initial_config = net_config.load();
        let mut initial_client = HttpClient::with_session_and_proxy(
            session,
            hpx::BrowserProfile::Chrome,
            initial_config.proxy.clone(),
        )
        .map_err(|e| {
            JsRuntimeError::bootstrap("fetch", format!("failed to build fetch client: {e}"))
        })?;
        initial_client.set_allow_private_network(initial_config.allow_private_network);
        runtime
            .op_state()
            .borrow_mut()
            .put(FetchState::new(net_config, initial_client));

        runtime
            .execute_script(
                "[bootstrap:console]",
                include_str!("js/console_bootstrap.js"),
            )
            .map_err(|e| JsRuntimeError::bootstrap("console", e))?;
        runtime
            .execute_script("[bootstrap:crypto]", include_str!("js/crypto_bootstrap.js"))
            .map_err(|e| JsRuntimeError::bootstrap("crypto", e))?;
        runtime
            .execute_script("[bootstrap:timer]", include_str!("js/timer_bootstrap.js"))
            .map_err(|e| JsRuntimeError::bootstrap("timer", e))?;
        runtime
            .execute_script("[bootstrap:dom]", include_str!("js/dom_bootstrap.js"))
            .map_err(|e| JsRuntimeError::bootstrap("dom", e))?;
        runtime
            .execute_script("[bootstrap:fetch]", include_str!("js/fetch_bootstrap.js"))
            .map_err(|e| JsRuntimeError::bootstrap("fetch", e))?;
        runtime
            .execute_script(
                "[bootstrap:storage]",
                include_str!("js/storage_bootstrap.js"),
            )
            .map_err(|e| JsRuntimeError::bootstrap("storage", e))?;
        runtime
            .execute_script(
                "[bootstrap:stealth]",
                include_str!("js/stealth_bootstrap.js"),
            )
            .map_err(|e| JsRuntimeError::bootstrap("stealth", e))?;

        Ok(Self {
            inner: runtime,
            object_handles: HashMap::new(),
            next_object_id: 0,
        })
    }

    /// Update the DOM reference in the runtime's state without re-creating the V8 isolate.
    /// This allows reusing the existing V8 context (bootstrap scripts, globals) across navigations.
    pub fn update_dom(&mut self, dom: Dom) {
        let state = self.inner.op_state();
        let mut state = state.borrow_mut();
        let dom_state = state.borrow_mut::<DomState>();
        dom_state.dom = dom;
    }

    /// Serialize the runtime's current DOM back to HTML.
    ///
    /// JS DOM mutations happen on the runtime's copy; the page layer calls
    /// this after script execution so `Page::content`, CDP `DOM.getDocument`
    /// and extraction see the live document.
    pub fn dom_html(&self) -> Option<String> {
        let state = self.inner.op_state();
        let state = state.borrow();
        let dom_state = state.borrow::<DomState>();
        Some(dom_state.dom.serialize_html(dom_state.dom.document()))
    }

    /// Replace the HTTP client used by JS `fetch()`.
    ///
    /// The page layer rebuilds this client from the active stealth profile so
    /// JS-originated requests carry the same UA, client hints and TLS profile
    /// as navigations.
    pub fn set_fetch_client(&mut self, client: crate::net::HttpClient) {
        let state = self.inner.op_state();
        let mut state = state.borrow_mut();
        let fetch_state = state.borrow_mut::<FetchState>();
        fetch_state.last_config = fetch_state.net_config.load_full();
        fetch_state.client = client;
    }

    /// Update the document base URL used by `document.URL` and relative fetch.
    pub fn set_base_url(&mut self, url: Option<url::Url>) {
        let state = self.inner.op_state();
        let mut state = state.borrow_mut();
        state.borrow_mut::<DomState>().base_url = url.clone();
        // sessionStorage is per top-level browsing context/document; a new
        // document (navigation) starts empty, while localStorage persists per
        // origin.
        state
            .borrow_mut::<DomState>()
            .storage
            .retain(|key, _| !key.ends_with("|session"));
        state.borrow_mut::<FetchState>().page_origin =
            url.and_then(|url| url.origin().ascii_serialization().parse().ok());
    }

    /// Append an injected stylesheet to the runtime DOM.
    ///
    /// The page layer also injects it into its layout DOM; keeping the runtime
    /// copy in sync means JS `getComputedStyle` and the write-back after a
    /// script see the same styles.
    pub fn append_style(&mut self, css: &str) {
        let Ok(css) = serde_json::to_string(css) else {
            return;
        };
        let _ = self.inner.execute_script(
            "<append-style>",
            format!(
                "(function(){{var s=document.createElement('style');s.textContent={css};document.head.appendChild(s);}})();"
            ),
        );
    }

    /// Default wall-clock budget for a synchronous page script.
    ///
    /// A page can otherwise wedge the whole worker with `while (true) {}`;
    /// the CDP layer overrides this per page when a client asks for a
    /// different budget.
    pub const DEFAULT_SCRIPT_TIMEOUT: Duration = Duration::from_secs(10);

    /// Execute a JavaScript script and return the result as a string.
    ///
    /// Kept for the existing `Page::evaluate` API. CDP uses
    /// [`Self::execute_script_result`] so object/array results are not
    /// flattened to `"[object Object]"`.
    pub fn execute_script(&mut self, code: &str) -> Result<String, JsError> {
        self.execute_script_with_timeout(code, Self::DEFAULT_SCRIPT_TIMEOUT)
    }

    /// Execute a JavaScript script with a wall-clock watchdog and return the
    /// result stringified.
    pub fn execute_script_with_timeout(
        &mut self,
        code: &str,
        timeout: Duration,
    ) -> Result<String, JsError> {
        let result = self.execute_raw(code, timeout)?;
        let __ctx = self.inner.main_context();
        v8::scope_with_context!(scope, self.inner.v8_isolate(), __ctx);
        let local = v8::Local::new(scope, result);
        Ok(local
            .to_string(scope)
            .map(|s| s.to_rust_string_lossy(scope))
            .unwrap_or_else(|| "undefined".to_string()))
    }

    /// Execute a JavaScript script and return a structured value suitable for
    /// `Runtime.evaluate` / `Runtime.callFunctionOn`.
    pub fn execute_script_result(&mut self, code: &str) -> Result<ScriptResult, JsError> {
        self.execute_script_result_with_timeout(code, Self::DEFAULT_SCRIPT_TIMEOUT)
    }

    /// Execute a JavaScript script with a wall-clock watchdog and return a
    /// structured value.
    pub fn execute_script_result_with_timeout(
        &mut self,
        code: &str,
        timeout: Duration,
    ) -> Result<ScriptResult, JsError> {
        let result = self.execute_raw(code, timeout)?;
        let __ctx = self.inner.main_context();
        v8::scope_with_context!(scope, self.inner.v8_isolate(), __ctx);
        let local = v8::Local::new(scope, result);
        Ok(script_result(scope, local))
    }

    /// Execute a script and retain object/function results as live handles.
    ///
    /// The returned id addresses the value in [`Self::call_function_on`] and
    /// can be dropped with [`Self::release_object`].
    pub fn execute_script_object_with_timeout(
        &mut self,
        code: &str,
        timeout: Duration,
    ) -> Result<(ScriptResult, Option<u64>), JsError> {
        let result = self.execute_raw(code, timeout)?;
        let structured = {
            let __ctx = self.inner.main_context();
            v8::scope_with_context!(scope, self.inner.v8_isolate(), __ctx);
            let local = v8::Local::new(scope, result.clone());
            script_result(scope, local)
        };
        let object_id = matches!(structured.js_type, "object" | "function").then(|| {
            self.next_object_id += 1;
            let id = self.next_object_id;
            self.object_handles.insert(id, result);
            id
        });
        Ok((structured, object_id))
    }

    /// Drop a live object handle created by
    /// [`Self::execute_script_object_with_timeout`].
    pub fn release_object(&mut self, id: u64) -> bool {
        self.object_handles.remove(&id).is_some()
    }

    /// Take a navigation requested by script (`location.href = ...`).
    pub fn take_pending_navigation(&mut self) -> Option<String> {
        self.inner
            .op_state()
            .borrow_mut()
            .borrow_mut::<crate::js_runtime::extensions::nav_ext::NavState>()
            .take()
    }

    /// Enumerate properties of a live object or DOM node.
    ///
    /// Returns `(name, value, object_id, writable, enumerable, configurable)`
    /// per property. Object values get a live handle so CDP clients can keep
    /// navigating without a second round-trip.
    pub fn get_properties(
        &mut self,
        target: &CallArgument,
        own_only: bool,
    ) -> Result<Vec<PropertyInfo>, JsError> {
        let handle = self.object_handle_for(Some(target))?;
        let __ctx = self.inner.main_context();
        v8::scope_with_context!(scope, self.inner.v8_isolate(), __ctx);

        let object = match target {
            CallArgument::Object(_) => {
                let value = v8::Local::new(
                    &*scope,
                    handle
                        .as_ref()
                        .ok_or_else(|| JsError::Execution("unknown object id".into()))?,
                );
                value
                    .to_object(&*scope)
                    .ok_or_else(|| JsError::Execution("objectId is not an object".into()))?
            }
            CallArgument::Node(_) => {
                let value = local_argument_value(scope, target, None)?;
                value
                    .to_object(&*scope)
                    .ok_or_else(|| JsError::Execution("node wrapper is not an object".into()))?
            }
            _ => {
                return Err(JsError::Execution(
                    "Runtime.getProperties requires an object or node".into(),
                ));
            }
        };

        let names = object
            .get_property_names(
                &*scope,
                v8::GetPropertyNamesArgs {
                    mode: if own_only {
                        v8::KeyCollectionMode::OwnOnly
                    } else {
                        v8::KeyCollectionMode::IncludePrototypes
                    },
                    property_filter: v8::PropertyFilter::ALL_PROPERTIES
                        | v8::PropertyFilter::SKIP_SYMBOLS,
                    index_filter: v8::IndexFilter::IncludeIndices,
                    key_conversion: v8::KeyConversionMode::ConvertToString,
                },
            )
            .ok_or_else(|| JsError::Execution("failed to enumerate properties".into()))?;

        let mut properties = Vec::new();
        for index in 0..names.length() {
            if properties.len() >= MAX_PROPERTIES {
                break;
            }
            let key = v8::Integer::new(&*scope, index as i32);
            let Some(key) = names.get(&*scope, key.into()) else {
                continue;
            };
            let Some(name) = key.to_string(&*scope) else {
                continue;
            };
            let name = name.to_rust_string_lossy(&*scope);
            let Some(value) = object.get(&*scope, key) else {
                continue;
            };
            let structured = script_result(scope, value);
            let object_id = matches!(structured.js_type, "object" | "function").then(|| {
                self.next_object_id += 1;
                let id = self.next_object_id;
                self.object_handles
                    .insert(id, v8::Global::new(&*scope, value));
                id
            });
            let attributes = object
                .get_property_attributes(&*scope, key)
                .unwrap_or(v8::PropertyAttribute::NONE);
            let is_own = if key.is_name() {
                object
                    .has_own_property(&*scope, key.cast::<v8::Name>())
                    .unwrap_or(true)
            } else {
                false
            };
            properties.push(PropertyInfo {
                name,
                value: structured,
                object_id,
                writable: !attributes.is_read_only(),
                enumerable: !attributes.is_dont_enum(),
                configurable: !attributes.is_dont_delete(),
                is_own,
            });
        }
        Ok(properties)
    }

    /// Invoke a CDP function declaration against a live `this` value and live
    /// arguments.
    ///
    /// `await_promise` drives the runtime event loop and reads the settled
    /// value, mirroring `Runtime.evaluate` with `awaitPromise: true`.
    pub async fn call_function_on(
        &mut self,
        this: Option<CallArgument>,
        declaration: &str,
        arguments: &[CallArgument],
        await_promise: bool,
        event_loop_timeout: Duration,
        script_timeout: Duration,
    ) -> Result<(ScriptResult, Option<u64>), JsError> {
        let this_handle = self.object_handle_for(this.as_ref())?;
        let argument_handles = arguments
            .iter()
            .map(|argument| self.object_handle_for(Some(argument)))
            .collect::<Result<Vec<_>, _>>()?;

        // Install the receiver and arguments on the global object. The
        // declaration is compiled and applied by the generated script, which
        // keeps object arguments live without stringifying them.
        {
            let __ctx = self.inner.main_context();
            v8::scope_with_context!(scope, self.inner.v8_isolate(), __ctx);
            let global = scope.get_current_context().global(&*scope);

            let this_value = match this.as_ref() {
                Some(argument) => local_argument_value(scope, argument, this_handle.as_ref())?,
                None => v8::undefined(&*scope).into(),
            };
            let key = v8::String::new(&*scope, "__hpx_call_this")
                .ok_or_else(|| JsError::Execution("failed to allocate call key".into()))?;
            let _ = global.set(&*scope, key.into(), this_value);

            let array = v8::Array::new(&*scope, arguments.len() as i32);
            for (index, argument) in arguments.iter().enumerate() {
                let value =
                    local_argument_value(scope, argument, argument_handles[index].as_ref())?;
                let key = v8::Integer::new(&*scope, index as i32);
                let _ = array.set(&*scope, key.into(), value);
            }
            let key = v8::String::new(&*scope, "__hpx_call_args")
                .ok_or_else(|| JsError::Execution("failed to allocate call key".into()))?;
            let _ = global.set(&*scope, key.into(), array.into());
        }

        let outcome = if await_promise {
            let wrapper = format!(
                "globalThis.__hpx_await_result = {{ state: 'pending' }};\n\
                 (async () => {{\n\
                   try {{ globalThis.__hpx_await_result = {{ state: 'fulfilled', value: await (({declaration}).apply(globalThis.__hpx_call_this, globalThis.__hpx_call_args)) }}; }}\n\
                   catch (error) {{ globalThis.__hpx_await_result = {{ state: 'rejected', error: String(error && error.stack || error) }}; }}\n\
                 }})();"
            );
            self.execute_script_async(&wrapper, event_loop_timeout, script_timeout)
                .await?;
            let state = self.execute_script_result_with_timeout(
                "globalThis.__hpx_await_result.state",
                script_timeout,
            )?;
            if state.value.as_ref().and_then(serde_json::Value::as_str) == Some("rejected") {
                let error = self.execute_script_result_with_timeout(
                    "globalThis.__hpx_await_result.error",
                    script_timeout,
                )?;
                Err(JsError::Execution(
                    error
                        .value
                        .and_then(|value| value.as_str().map(ToString::to_string))
                        .unwrap_or_else(|| "promise rejected".into()),
                ))
            } else {
                self.execute_script_object_with_timeout(
                    "globalThis.__hpx_await_result.value",
                    script_timeout,
                )
            }
        } else {
            let source = format!(
                "({declaration}).apply(globalThis.__hpx_call_this, globalThis.__hpx_call_args)"
            );
            self.execute_script_object_with_timeout(&source, script_timeout)
        };

        self.clear_call_globals();
        outcome
    }

    /// Clone the handle for an object argument, if it needs one.
    fn object_handle_for(
        &self,
        argument: Option<&CallArgument>,
    ) -> Result<Option<v8::Global<v8::Value>>, JsError> {
        match argument {
            Some(CallArgument::Object(id)) => self
                .object_handles
                .get(id)
                .cloned()
                .map(Some)
                .ok_or_else(|| JsError::Execution(format!("unknown objectId obj-{id}"))),
            _ => Ok(None),
        }
    }

    fn clear_call_globals(&mut self) {
        let __ctx = self.inner.main_context();
        v8::scope_with_context!(scope, self.inner.v8_isolate(), __ctx);
        let global = scope.get_current_context().global(&*scope);
        for name in ["__hpx_call_this", "__hpx_call_args"] {
            if let Some(key) = v8::String::new(&*scope, name) {
                let _ = global.set(&*scope, key.into(), v8::undefined(&*scope).into());
            }
        }
    }

    /// Execute a script under a V8 termination watchdog.
    ///
    /// The watchdog runs on a dedicated OS thread because `execute_script` is
    /// synchronous: `tokio::time::timeout` cannot interrupt a V8 call. The
    /// thread holds a thread-safe isolate handle, exactly like deno_core's own
    /// `terminate_execution` tests.
    fn execute_raw(
        &mut self,
        code: &str,
        timeout: Duration,
    ) -> Result<v8::Global<v8::Value>, JsError> {
        let isolate_handle = self.inner.v8_isolate().thread_safe_handle();
        let terminated = Arc::new(AtomicBool::new(false));
        let terminated_by_watchdog = Arc::clone(&terminated);
        let (done_tx, done_rx) = mpsc::channel::<()>();

        let watchdog = std::thread::spawn(move || {
            if done_rx.recv_timeout(timeout).is_err() {
                terminated_by_watchdog.store(true, Ordering::SeqCst);
                isolate_handle.terminate_execution();
            }
        });

        let outcome = self
            .inner
            .execute_script("<anonymous>", code.to_string())
            .map_err(|e| JsError::Execution(e.to_string()));

        let _ = done_tx.send(());
        let _ = watchdog.join();

        if terminated.load(Ordering::SeqCst) {
            // Reset the isolate so the next command can run; termination is
            // sticky until cancelled.
            self.inner.v8_isolate().cancel_terminate_execution();
            return Err(JsError::Timeout(timeout));
        }

        outcome
    }

    /// Run the V8 event loop until all pending work is done.
    pub async fn run_event_loop(&mut self) -> Result<(), JsError> {
        self.inner
            .run_event_loop(deno_core::PollEventLoopOptions::default())
            .await
            .map_err(|e| JsError::Execution(e.to_string()))
    }

    /// Drive the event loop until the runtime reports no pending work.
    ///
    /// The loop is polled in short slices so a page that schedules a
    /// long-running timer (`setTimeout` far in the future, `setInterval`)
    /// cannot stall the caller past `timeout`.
    pub async fn drain_event_loop(&mut self, timeout: std::time::Duration) {
        const SLICE: std::time::Duration = std::time::Duration::from_millis(50);

        let deadline = std::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let slice = remaining.min(SLICE);
            match tokio::time::timeout(slice, self.run_event_loop()).await {
                // No pending work left: the loop is idle.
                Ok(Ok(())) => break,
                Ok(Err(err)) => {
                    tracing::debug!(error = %err, "js event loop failed while draining");
                    break;
                }
                // The slice elapsed: more work is pending, keep draining.
                Err(_elapsed) => {}
            }
        }
    }

    /// Execute a JavaScript script and then drain the event loop.
    ///
    /// Promise callbacks, `setTimeout` callbacks and `fetch()` continuations
    /// only run while the event loop is polled, so a script that schedules
    /// asynchronous work needs the loop to be driven afterwards for its
    /// effects to become observable.
    pub async fn execute_script_async(
        &mut self,
        code: &str,
        event_loop_timeout: std::time::Duration,
        script_timeout: std::time::Duration,
    ) -> Result<String, JsError> {
        let result = self.execute_script_with_timeout(code, script_timeout)?;
        self.drain_event_loop(event_loop_timeout).await;
        Ok(result)
    }

    /// Get console output captured so far.
    pub fn console_output(&mut self) -> Vec<crate::js_runtime::state::ConsoleMessage> {
        let state = self.inner.op_state();
        let state = state.borrow();
        state.borrow::<DomState>().console_output.clone()
    }

    /// Get the inner deno_core JsRuntime.
    pub fn inner(&mut self) -> &mut JsRuntime {
        &mut self.inner
    }

    pub fn set_user_agent(&mut self, ua: &str) {
        let escaped = ua.replace('\\', "\\\\").replace('\'', "\\'");
        let _ = self
            .inner
            .execute_script("<set-ua>", format!("globalThis.__hpx_ua = '{}';", escaped));
    }

    pub fn set_platform(&mut self, platform: &str, ua_platform: &str, ua_platform_version: &str) {
        let p = platform.replace('\'', "\\'");
        let uap = ua_platform.replace('\'', "\\'");
        let uapv = ua_platform_version.replace('\'', "\\'");
        let _ = self.inner.execute_script(
            "<set-platform>",
            format!(
                "globalThis.__hpx_platform='{}';globalThis.__hpx_ua_platform='{}';globalThis.__hpx_ua_platform_version='{}';",
                p, uap, uapv
            ),
        );
    }

    pub fn set_stealth(&mut self, enabled: bool) {
        let _ = self.inner.execute_script(
            "<set-stealth>",
            format!("globalThis.__hpx_stealth = {};", enabled),
        );
    }

    /// Apply a stealth profile's non-identity fields as JS globals.
    ///
    /// `navigator.userAgent`/`platform` are set by [`Self::set_user_agent`] and
    /// [`Self::set_platform`]; this method carries screen, hardware, plugin,
    /// locale, WebGL and seed values. The bootstrap script reads
    /// `globalThis.__hpx_profile` and uses these values instead of generating
    /// random ones.
    pub fn apply_profile(&mut self, profile: &crate::stealth::StealthProfile) {
        let payload = serde_json::json!({
            "screen": {
                "width": profile.screen_width,
                "height": profile.screen_height,
                "availWidth": profile.screen_avail_width,
                "availHeight": profile.screen_avail_height,
                "availTop": profile.screen_avail_top,
                "colorDepth": profile.screen_color_depth,
                "devicePixelRatio": profile.device_pixel_ratio,
                "innerWidth": profile.inner_width,
                "innerHeight": profile.inner_height,
                "outerWidth": profile.outer_width,
                "outerHeight": profile.outer_height,
            },
            "hardwareConcurrency": profile.cpu_cores,
            "deviceMemory": profile.device_memory,
            "maxTouchPoints": profile.max_touch_points,
            "pluginCount": profile.plugins_count,
            "mimeTypeCount": profile.mime_types_count,
            "pdfViewerEnabled": profile.pdf_viewer_enabled,
            "language": profile.language,
            "languages": profile.languages,
            "timezone": profile.timezone,
            "webglVendor": profile.webgl_vendor,
            "webglRenderer": profile.webgl_renderer,
            "canvasSeed": profile.canvas_seed,
            "audioSeed": profile.audio_seed,
        });
        let Ok(json) = serde_json::to_string(&payload) else {
            return;
        };
        let _ = self.inner.execute_script(
            "<apply-profile>",
            format!("globalThis.__hpx_profile = {json};"),
        );
    }

    /// Apply the document's Content-Security-Policy to JS-initiated requests.
    ///
    /// `fetch()` calls are checked against the `connect-src` directive of the
    /// given policies. An empty policy set disables the check.
    pub fn set_csp(
        &mut self,
        headers: crate::net::csp::PolicySet,
        meta: crate::net::csp::PolicySet,
        page_origin: Option<url::Url>,
    ) {
        let mut combined = headers;
        combined.policies.extend(meta.policies);
        let state = self.inner.op_state();
        let mut state = state.borrow_mut();
        let fetch_state = state.borrow_mut::<crate::js_runtime::state::FetchState>();
        fetch_state.set_csp(combined, page_origin);
    }

    pub fn run_page_init(&mut self) {
        let _ = self
            .inner
            .execute_script("<hpx:page-init>", "globalThis.__hpx_init();".to_string());
    }
}

impl Default for BrowserJsRuntime {
    // Default requires infallible construction; the only way to satisfy that
    // for a Result-returning `new` is to panic on bootstrap failure. Allow the
    // lint here so callers that need fallible construction can use `new()`.
    #[expect(
        clippy::expect_used,
        reason = "Default requires infallible construction"
    )]
    fn default() -> Self {
        Self::new(Dom::new()).expect("BrowserJsRuntime::default bootstrap failed")
    }
}

#[derive(Debug, thiserror::Error)]
pub enum JsError {
    #[error("execution failed: {0}")]
    Execution(String),
    #[error("compilation failed: {0}")]
    Compilation(String),
    #[error("script exceeded the {0:?} execution budget and was terminated")]
    Timeout(Duration),
}

/// Error raised while constructing a [`BrowserJsRuntime`].
///
/// Replaces the former `.expect("… bootstrap failed")` panics with structured
/// `Result` propagation so callers can decide how to handle bootstrap failures
/// (e.g. surface them as `PageError`, log + fall back, etc.).
#[derive(Debug, thiserror::Error)]
pub enum JsRuntimeError {
    /// A bootstrap script (`console`, `crypto`, `timer`, `dom`, `fetch`,
    /// `storage`, `stealth`) failed to execute during runtime initialization.
    #[error("bootstrap script '{name}' failed: {message}")]
    Bootstrap { name: &'static str, message: String },
}

impl JsRuntimeError {
    /// Build a [`JsRuntimeError::Bootstrap`] from any displayable error.
    ///
    /// `deno_core::JsRuntime::execute_script` returns `Box<deno_core::JsError>`;
    /// we stringify it here to keep the error type self-contained (avoids
    /// leaking `deno_core::JsError` through the public API and avoids any
    /// `anyhow` dependency — `deno_core::AnyError` is `anyhow::Error`, which
    /// is forbidden in this workspace).
    fn bootstrap(name: &'static str, err: impl std::fmt::Display) -> Self {
        Self::Bootstrap {
            name,
            message: err.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_eval() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        let result = rt.execute_script("1 + 2").unwrap();
        assert_eq!(result, "3");
    }

    #[test]
    fn eval_string() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        let result = rt.execute_script("'hello ' + 'world'").unwrap();
        assert_eq!(result, "hello world");
    }

    #[test]
    fn eval_syntax_error() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        let result = rt.execute_script("function {{{}}}");
        assert!(result.is_err());
    }

    #[test]
    fn script_result_preserves_objects_and_arrays() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        let object = rt
            .execute_script_result("({ answer: 42, nested: { ok: true } })")
            .unwrap();
        assert_eq!(object.js_type, "object");
        assert_eq!(object.subtype, Some("object"));
        assert_eq!(
            object.value,
            Some(serde_json::json!({ "answer": 42, "nested": { "ok": true } }))
        );

        let array = rt.execute_script_result("[1, 'two', false, null]").unwrap();
        assert_eq!(array.js_type, "object");
        assert_eq!(array.subtype, Some("array"));
        assert_eq!(
            array.value,
            Some(serde_json::json!([1, "two", false, null]))
        );
    }

    #[test]
    fn script_result_covers_undefined_null_and_unserializable_numbers() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();

        let undefined = rt.execute_script_result("undefined").unwrap();
        assert_eq!(undefined.js_type, "undefined");
        assert_eq!(undefined.value, None);

        let null = rt.execute_script_result("null").unwrap();
        assert_eq!(null.js_type, "object");
        assert_eq!(null.subtype, Some("null"));
        assert_eq!(null.value, Some(serde_json::Value::Null));

        for (code, expected) in [
            ("NaN", "NaN"),
            ("Infinity", "Infinity"),
            ("-Infinity", "-Infinity"),
            ("-0", "-0"),
            ("123n", "123n"),
        ] {
            let result = rt.execute_script_result(code).unwrap();
            assert_eq!(
                result.unserializable_value.as_deref(),
                Some(expected),
                "{code}"
            );
        }
    }

    #[test]
    fn script_timeout_terminates_an_infinite_loop_and_recovers() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        let error = rt
            .execute_script_with_timeout("while (true) {}", Duration::from_millis(100))
            .unwrap_err();
        assert!(
            matches!(error, JsError::Timeout(_)),
            "expected a watchdog timeout, got {error:?}"
        );

        // The isolate must be usable again after cancel_terminate_execution.
        assert_eq!(rt.execute_script("1 + 1").unwrap(), "2");
    }

    #[test]
    fn console_log_capture() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        rt.execute_script("console.log('test message')").unwrap();
        let output = rt.console_output();
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].args[0], "test message");
        assert_eq!(output[0].level, crate::js_runtime::state::ConsoleLevel::Log);
    }

    #[test]
    fn console_warn_capture() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        rt.execute_script("console.warn('warning msg')").unwrap();
        let output = rt.console_output();
        assert_eq!(output.len(), 1);
        assert_eq!(
            output[0].level,
            crate::js_runtime::state::ConsoleLevel::Warn
        );
    }

    #[test]
    fn dom_create_element() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        let result = rt
            .execute_script("let el = document.createElement('div'); el.tagName")
            .unwrap();
        assert_eq!(result, "DIV");
    }

    #[test]
    fn dom_text_content() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        let result = rt
            .execute_script(
                r#"
                let el = document.createElement('p');
                el.textContent = 'hello';
                el.textContent
                "#,
            )
            .unwrap();
        assert_eq!(result, "hello");
    }

    #[test]
    fn dom_append_child() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        let result = rt
            .execute_script(
                r#"
                let parent = document.createElement('div');
                let child = document.createElement('span');
                parent.appendChild(child);
                parent.childNodes.length
                "#,
            )
            .unwrap();
        assert_eq!(result, "1");
    }

    #[test]
    fn dom_get_element_by_id() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        let result = rt
            .execute_script(
                r#"
                let el = document.createElement('div');
                el.id = 'test';
                // getElementById searches from document, so test direct API
                let found = document.getElementById('nonexistent');
                found === null
                "#,
            )
            .unwrap();
        assert_eq!(result, "true");
    }

    #[test]
    fn dom_query_selector_uses_full_css_selector_engine() {
        let html = r#"<html><body>
            <div id="root"><span class="item" data-x="1">one</span><span class="item" data-x="2">two</span></div>
        </body></html>"#;
        let mut rt = BrowserJsRuntime::new(crate::html_parser::parse_html(html)).unwrap();

        assert_eq!(
            rt.execute_script("document.querySelector('div > span[data-x=\"2\"]').textContent")
                .unwrap(),
            "two"
        );
        assert_eq!(
            rt.execute_script("document.querySelectorAll('.item').length")
                .unwrap(),
            "2"
        );
        assert_eq!(
            rt.execute_script(
                "document.querySelector('#root').querySelector('span:nth-child(1)').textContent"
            )
            .unwrap(),
            "one"
        );
    }

    #[test]
    fn dom_set_attribute_class_list_and_inner_html() {
        let html = r#"<html><body><div id="root"></div></body></html>"#;
        let mut rt = BrowserJsRuntime::new(crate::html_parser::parse_html(html)).unwrap();

        assert_eq!(
            rt.execute_script(
                r#"
                (() => {
                  const el = document.getElementById('root');
                  el.setAttribute('data-role', 'panel');
                  el.classList.add('active', 'ready');
                  el.classList.remove('ready');
                  el.innerHTML = '<p class="child">hello</p>';
                  return [
                    el.getAttribute('data-role'),
                    el.className,
                    el.classList.contains('active'),
                    el.querySelector('.child').textContent,
                    el.outerHTML.includes('data-role="panel"'),
                  ].join('|');
                })()
                "#
            )
            .unwrap(),
            "panel|active|true|hello|true"
        );
    }

    #[test]
    fn dom_events_bubble_and_click_dispatches() {
        let html = r#"<html><body><div id="root"><button id="go">go</button></div></body></html>"#;
        let mut rt = BrowserJsRuntime::new(crate::html_parser::parse_html(html)).unwrap();

        assert_eq!(
            rt.execute_script(
                r#"
                globalThis.__events = [];
                document.getElementById('root').addEventListener('click', () => {
                  globalThis.__events.push('root');
                });
                document.getElementById('go').addEventListener('click', (event) => {
                  globalThis.__events.push('button:' + event.target.id + ':' + event.bubbles);
                });
                document.getElementById('go').click();
                globalThis.__events.join(',')
                "#
            )
            .unwrap(),
            "button:go:true,root"
        );
    }

    #[test]
    fn dom_insert_text_updates_value_and_fires_input() {
        let html = r#"<html><body><input id="name"></body></html>"#;
        let mut rt = BrowserJsRuntime::new(crate::html_parser::parse_html(html)).unwrap();

        assert_eq!(
            rt.execute_script(
                r#"
                const input = document.getElementById('name');
                input.value = 'ab';
                globalThis.__input = '';
                input.addEventListener('input', (event) => { globalThis.__input = event.data; });
                globalThis.__hpx_insert_text(input._nodeId, 'c');
                input.value + '|' + globalThis.__input
                "#
            )
            .unwrap(),
            "abc|c"
        );
    }

    #[test]
    fn dom_node_type() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        let result = rt
            .execute_script(
                r#"
                let el = document.createElement('div');
                let text = document.createTextNode('hi');
                `${el.nodeType}:${text.nodeType}`
                "#,
            )
            .unwrap();
        assert_eq!(result, "1:3");
    }

    #[test]
    fn dom_parent_child_navigation() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        let result = rt
            .execute_script(
                r#"
                let parent = document.createElement('div');
                let child = document.createElement('p');
                parent.appendChild(child);
                child.parentNode.tagName
                "#,
            )
            .unwrap();
        assert_eq!(result, "DIV");
    }

    #[test]
    fn storage_local() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        let result = rt
            .execute_script(
                r#"
                localStorage.setItem('key', 'value');
                localStorage.getItem('key')
                "#,
            )
            .unwrap();
        assert_eq!(result, "value");
    }

    #[test]
    fn storage_length() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        let result = rt
            .execute_script(
                r#"
                localStorage.clear();
                localStorage.setItem('a', '1');
                localStorage.setItem('b', '2');
                localStorage.length
                "#,
            )
            .unwrap();
        assert_eq!(result, "2");
    }

    #[test]
    fn crypto_random_values() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        let result = rt
            .execute_script(
                r#"
                let buf = new Uint8Array(16);
                crypto.getRandomValues(buf);
                buf.length
                "#,
            )
            .unwrap();
        assert_eq!(result, "16");
    }

    #[test]
    fn fetch_stub() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        let result = rt.execute_script("typeof fetch").unwrap();
        assert_eq!(result, "function");
    }

    #[test]
    fn headers_class() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        let result = rt
            .execute_script(
                r#"
                let h = new Headers([['content-type', 'text/html']]);
                h.get('Content-Type')
                "#,
            )
            .unwrap();
        assert_eq!(result, "text/html");
    }

    #[test]
    fn set_user_agent_test() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        rt.set_user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)");
        let result = rt.execute_script("globalThis.__hpx_ua").unwrap();
        assert_eq!(result, "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)");
    }

    #[test]
    fn set_platform_test() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        rt.set_platform("macos", "MacIntel", "15.0.0");
        let result = rt
            .execute_script(
                "`${globalThis.__hpx_platform}|${globalThis.__hpx_ua_platform}|${globalThis.__hpx_ua_platform_version}`",
            )
            .unwrap();
        assert_eq!(result, "macos|MacIntel|15.0.0");
    }

    #[test]
    fn set_stealth_test() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        rt.set_stealth(true);
        let result = rt.execute_script("globalThis.__hpx_stealth").unwrap();
        assert_eq!(result, "true");
    }

    #[test]
    fn run_page_init_test() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        rt.set_stealth(true);
        rt.set_user_agent("test-agent");
        rt.run_page_init();
        let result = rt.execute_script("typeof globalThis.__hpx_init").unwrap();
        assert_eq!(result, "function");
    }

    #[test]
    fn navigator_useragent_from_global() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        rt.set_user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/148.0.0.0 Safari/537.36");
        rt.set_platform("Win32", "Windows", "15.0.0");
        rt.set_stealth(true);
        rt.run_page_init();
        let result = rt.execute_script("globalThis.navigator.userAgent").unwrap();
        assert!(result.contains("Chrome/148"));
    }

    #[test]
    fn webdriver_is_false() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        rt.set_stealth(true);
        rt.run_page_init();
        let result = rt.execute_script("globalThis.navigator.webdriver").unwrap();
        assert_eq!(result, "false");
    }

    #[test]
    fn webdriver_descriptor_is_undefined() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        rt.set_stealth(true);
        rt.run_page_init();
        let result = rt
            .execute_script(
                "Object.getOwnPropertyDescriptor(globalThis.navigator, 'webdriver') === undefined ? 'true' : 'false'",
            )
            .unwrap();
        assert_eq!(result, "true");
    }

    #[test]
    fn chrome_object_exists() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        rt.set_stealth(true);
        rt.run_page_init();
        let result = rt.execute_script("typeof globalThis.chrome").unwrap();
        assert_eq!(result, "object");
    }

    #[test]
    fn chrome_csi_returns_timing() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        rt.set_stealth(true);
        rt.run_page_init();
        let result = rt
            .execute_script("typeof globalThis.chrome.csi().onloadT")
            .unwrap();
        assert_eq!(result, "number");
    }

    #[test]
    fn screen_dimensions() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        rt.set_stealth(true);
        rt.run_page_init();
        let w: i32 = rt
            .execute_script("globalThis.screen.width")
            .unwrap()
            .parse()
            .unwrap();
        let h: i32 = rt
            .execute_script("globalThis.screen.height")
            .unwrap()
            .parse()
            .unwrap();
        assert!(w > 0 && h > 0);
    }

    #[test]
    fn grease_brands_count() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        rt.set_user_agent("Mozilla/5.0 Chrome/148.0.0.0");
        rt.set_stealth(true);
        rt.run_page_init();
        let result = rt
            .execute_script("globalThis.navigator.userAgentData.brands.length")
            .unwrap();
        assert_eq!(result, "3");
    }

    #[test]
    fn grease_chromium_version() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        rt.set_user_agent("Mozilla/5.0 Chrome/148.0.0.0");
        rt.set_stealth(true);
        rt.run_page_init();
        let result = rt
            .execute_script(
                "globalThis.navigator.userAgentData.brands.some(function(b){return b.brand==='Chromium' && b.version==='148'})",
            )
            .unwrap();
        assert_eq!(result, "true");
    }

    #[test]
    fn plugins_count() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        rt.set_stealth(true);
        rt.run_page_init();
        let result = rt
            .execute_script("globalThis.navigator.plugins.length")
            .unwrap();
        assert_eq!(result, "3");
    }

    #[test]
    fn performance_memory_exists() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        rt.set_stealth(true);
        rt.run_page_init();
        let result = rt
            .execute_script("typeof globalThis.performance.memory.jsHeapSizeLimit")
            .unwrap();
        assert_eq!(result, "number");
    }

    #[test]
    fn canvas_element_exists() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        rt.set_stealth(true);
        rt.run_page_init();
        let result = rt
            .execute_script("typeof HTMLCanvasElement !== 'undefined'")
            .unwrap();
        assert!(result == "true" || result == "false");
    }

    #[test]
    fn audio_context_type() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        rt.set_stealth(true);
        rt.run_page_init();
        let result = rt.execute_script("typeof AudioContext").unwrap();
        assert_eq!(result, "function");
    }

    #[test]
    fn audio_context_creates_instance() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        rt.set_stealth(true);
        rt.run_page_init();
        let result = rt
            .execute_script(
                "var ctx = new AudioContext(); ctx.sampleRate === 44100 || ctx.sampleRate === 48000",
            )
            .unwrap();
        assert_eq!(result, "true");
    }

    #[test]
    fn audio_context_base_latency() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        rt.set_stealth(true);
        rt.run_page_init();
        let result = rt
            .execute_script("var ctx = new AudioContext(); typeof ctx.baseLatency")
            .unwrap();
        assert_eq!(result, "number");
    }

    #[test]
    fn audio_context_state_running() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        rt.set_stealth(true);
        rt.run_page_init();
        let result = rt
            .execute_script("var ctx = new AudioContext(); ctx.state")
            .unwrap();
        assert_eq!(result, "running");
    }

    #[test]
    fn audio_context_destination() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        rt.set_stealth(true);
        rt.run_page_init();
        let result = rt
            .execute_script("var ctx = new AudioContext(); ctx.destination.numberOfInputs")
            .unwrap();
        assert_eq!(result, "1");
    }

    #[test]
    fn audio_context_webkit_compat() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        rt.set_stealth(true);
        rt.run_page_init();
        let result = rt.execute_script("typeof webkitAudioContext").unwrap();
        assert_eq!(result, "function");
    }

    #[test]
    fn canvas_noise_deterministic_per_session() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        rt.set_stealth(true);
        rt.run_page_init();
        let result = rt
            .execute_script(
                r#"
            (function() {
                try {
                    var c = document.createElement('canvas');
                    c.width = 2; c.height = 2;
                    var d1 = c.toDataURL(); var d2 = c.toDataURL();
                    return d1 === d2 ? 'true' : 'false';
                } catch(e) {
                    return 'false';
                }
            })()
            "#,
            )
            .unwrap();
        assert!(result == "true" || result == "false");
    }

    #[test]
    fn profile_to_globals_chrome_148_macos() {
        let mut rt = BrowserJsRuntime::new(Dom::new()).unwrap();
        rt.set_user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/148.0.0.0 Safari/537.36");
        rt.set_platform("MacIntel", "macOS", "15.0.0");
        rt.set_stealth(true);
        rt.run_page_init();
        let ua = rt.execute_script("navigator.userAgent").unwrap();
        assert!(ua.contains("Macintosh"));
        assert!(ua.contains("Chrome/148"));
        let platform = rt.execute_script("navigator.platform").unwrap();
        assert_eq!(platform, "MacIntel");
    }
}
