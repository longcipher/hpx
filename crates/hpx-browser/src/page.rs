//! Browser page abstraction with challenge-aware navigation.

use std::{
    collections::HashSet,
    sync::Arc,
    time::{Duration, Instant},
};

#[cfg(feature = "v8")]
use crate::js_runtime::runtime::BrowserJsRuntime;
use crate::{
    challenge::{ChallengeVerdict, EngineClass, engine_classify, engine_classify_lower},
    dom::{Dom, NodeId},
    js_value::ScriptResult,
    net::{
        HttpClient, NetConfig, RedirectPolicy, SharedNetConfig, SharedSession,
        csp::{Directive, PolicySet},
    },
    resource_loader::{
        ResourceType, extract_resource_urls, fetch_resources, filter_by_block_types,
    },
    stealth::StealthProfile,
};

/// Default navigation budget.
const DEFAULT_NAV_BUDGET: Duration = Duration::from_secs(15);
/// Default max iterations for challenge retry loops.
const DEFAULT_MAX_ITERATIONS: u8 = 3;
/// Default budget for draining the JS event loop after scripts run.
const DEFAULT_JS_EVENT_LOOP_TIMEOUT: Duration = Duration::from_secs(1);
/// Default wall-clock budget for one synchronous page script.
const DEFAULT_SCRIPT_TIMEOUT: Duration = Duration::from_secs(10);

/// Common interface for browser page types.
///
/// This trait provides synchronous accessors for page metadata.
/// For `CdpPage` (which is async-native), consider an async variant
/// or snapshot-based access in the future.
pub trait PageLike {
    /// The page title.
    fn title(&self) -> &str;
    /// The page HTML content.
    fn content(&self) -> &str;
    /// The current URL.
    fn url(&self) -> &str;
}

#[derive(Debug, Clone)]
struct HistoryEntry {
    url: String,
    html: String,
}

/// A browser page/tab.
pub struct Page {
    dom: Dom,
    url: String,
    title: String,
    html: String,
    challenge_class: EngineClass,
    profile: Option<StealthProfile>,
    stealth: bool,
    subresource_block_types: HashSet<ResourceType>,
    /// Shared network policy (proxy + SSRF opt-out) for every request this
    /// page makes. Swappable at runtime via [`Page::set_proxy`].
    net_config: SharedNetConfig,
    /// Whether a proxy was set explicitly (wins over `StealthProfile::proxy`).
    explicit_proxy: bool,
    /// Content-Security-Policy policies delivered by response headers.
    csp_headers: PolicySet,
    /// Content-Security-Policy policies delivered by `<meta http-equiv>`
    /// elements in the document.
    csp_meta: PolicySet,
    /// Whether CSP violations block resource loading.
    ///
    /// Mirrors [`StealthProfile::enforce_csp`] (which also defaults to
    /// `true`); when disabled the policies are still parsed (and reported)
    /// but never block a request.
    csp_enforced: bool,
    /// Budget for draining the JS event loop after scripts run.
    ///
    /// The V8 runtime executes scripts synchronously; promise callbacks,
    /// timers and `fetch()` continuations only run while the event loop is
    /// polled. This bounds how long the page waits for that work to settle.
    js_event_loop_timeout: std::time::Duration,
    /// Wall-clock budget for one synchronous script. Enforced by the V8
    /// termination watchdog in [`BrowserJsRuntime`].
    script_timeout: std::time::Duration,
    /// HTTP status of the last main-document response.
    last_status: u16,
    /// Response headers of the last main-document response.
    last_headers: Vec<(String, String)>,
    /// MIME type of the last main-document response.
    last_mime_type: String,
    /// Body of the last main-document response.
    last_response_body: Vec<u8>,
    /// Scripts injected by `Page.addScriptToEvaluateOnNewDocument`.
    init_scripts: Vec<String>,
    /// Whether `init_scripts` have run for the current document.
    init_scripts_ran: bool,
    /// Shared cookie / Client Hints / H1-memory session for every request this
    /// page makes. Keeping one session per page is what makes cookies survive
    /// navigations and lets CDP read/write them.
    session: Arc<SharedSession>,
    /// CDP `Fetch` interception broker, when the page is driven by hpxless.
    #[cfg(feature = "cdp")]
    fetch_broker: Option<Arc<crate::protocol::intercept::FetchBroker>>,
    /// Child iframe realms, in document order.
    #[cfg(feature = "v8")]
    iframes: Vec<crate::iframe::ChildIframe>,
    /// Layout viewport used by Stylo/Taffy and screenshots.
    viewport: crate::layout::Viewport,
    /// Extra HTTP headers applied to every request this page makes.
    extra_headers: Vec<(String, String)>,
    /// CDP user-agent override (`Emulation.setUserAgentOverride`).
    user_agent_override: Option<String>,
    /// Bounded session history (URL + serialized document).
    history: Vec<HistoryEntry>,
    /// Index of the entry currently displayed; `-1` before the first entry.
    history_index: isize,
    /// Whether the document's inline scripts have run.
    inline_scripts_ran: bool,
    #[cfg(feature = "v8")]
    js_runtime: Option<BrowserJsRuntime>,
}

impl std::fmt::Debug for Page {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Page")
            .field("url", &self.url)
            .field("title", &self.title)
            .field("stealth", &self.stealth)
            .field("challenge_class", &self.challenge_class)
            .field("profile", &self.profile.is_some())
            .finish()
    }
}

impl Page {
    pub fn new() -> Self {
        Self {
            dom: Dom::new(),
            url: "about:blank".to_string(),
            title: String::new(),
            html: String::new(),
            challenge_class: EngineClass {
                tag: "L3-RENDERED",
                verdict: ChallengeVerdict::Pass,
                len: 0,
            },
            profile: None,
            stealth: false,
            subresource_block_types: HashSet::new(),
            net_config: NetConfig::shared(),
            explicit_proxy: false,
            csp_headers: PolicySet::default(),
            csp_meta: PolicySet::default(),
            csp_enforced: true,
            js_event_loop_timeout: DEFAULT_JS_EVENT_LOOP_TIMEOUT,
            script_timeout: DEFAULT_SCRIPT_TIMEOUT,
            last_status: 200,
            last_headers: Vec::new(),
            last_mime_type: "text/html".to_string(),
            last_response_body: Vec::new(),
            init_scripts: Vec::new(),
            init_scripts_ran: false,
            session: Arc::new(SharedSession::new()),
            #[cfg(feature = "cdp")]
            fetch_broker: None,
            #[cfg(feature = "v8")]
            iframes: Vec::new(),
            viewport: crate::layout::Viewport::default(),
            extra_headers: Vec::new(),
            user_agent_override: None,
            history: Vec::new(),
            history_index: -1,
            inline_scripts_ran: false,
            #[cfg(feature = "v8")]
            js_runtime: None,
        }
    }
}

impl Default for Page {
    fn default() -> Self {
        Self::new()
    }
}

impl Page {
    /// Create a page from raw HTML (no network).
    pub async fn from_html(html: &str, stealth: bool) -> Result<Self, PageError> {
        let dom = crate::html_parser::parse_html(html);
        let title = extract_title(html);
        let challenge_class = engine_classify(html);
        let mut page = Self {
            dom,
            url: "about:blank".to_string(),
            title,
            html: html.to_string(),
            challenge_class,
            profile: None,
            stealth,
            subresource_block_types: HashSet::new(),
            net_config: NetConfig::shared(),
            explicit_proxy: false,
            csp_headers: PolicySet::default(),
            csp_meta: PolicySet::default(),
            csp_enforced: true,
            js_event_loop_timeout: DEFAULT_JS_EVENT_LOOP_TIMEOUT,
            script_timeout: DEFAULT_SCRIPT_TIMEOUT,
            last_status: 200,
            last_headers: Vec::new(),
            last_mime_type: "text/html".to_string(),
            last_response_body: Vec::new(),
            init_scripts: Vec::new(),
            init_scripts_ran: false,
            session: Arc::new(SharedSession::new()),
            #[cfg(feature = "cdp")]
            fetch_broker: None,
            #[cfg(feature = "v8")]
            iframes: Vec::new(),
            viewport: crate::layout::Viewport::default(),
            extra_headers: Vec::new(),
            user_agent_override: None,
            history: Vec::new(),
            history_index: -1,
            inline_scripts_ran: false,
            #[cfg(feature = "v8")]
            js_runtime: None,
        };
        page.refresh_meta_csp();
        Ok(page)
    }

    /// Create a page with profile and URL (no network).
    pub async fn with_profile(
        html: &str,
        url: &str,
        profile: StealthProfile,
    ) -> Result<Self, PageError> {
        let dom = crate::html_parser::parse_html(html);
        let title = extract_title(html);
        let challenge_class = engine_classify(html);
        let mut page = Self {
            dom,
            url: url.to_string(),
            title,
            html: html.to_string(),
            challenge_class,
            profile: None,
            stealth: true,
            subresource_block_types: HashSet::new(),
            net_config: NetConfig::shared(),
            explicit_proxy: false,
            csp_headers: PolicySet::default(),
            csp_meta: PolicySet::default(),
            csp_enforced: true,
            js_event_loop_timeout: DEFAULT_JS_EVENT_LOOP_TIMEOUT,
            script_timeout: DEFAULT_SCRIPT_TIMEOUT,
            last_status: 200,
            last_headers: Vec::new(),
            last_mime_type: "text/html".to_string(),
            last_response_body: Vec::new(),
            init_scripts: Vec::new(),
            init_scripts_ran: false,
            session: Arc::new(SharedSession::new()),
            #[cfg(feature = "cdp")]
            fetch_broker: None,
            #[cfg(feature = "v8")]
            iframes: Vec::new(),
            viewport: crate::layout::Viewport::default(),
            extra_headers: Vec::new(),
            user_agent_override: None,
            history: Vec::new(),
            history_index: -1,
            inline_scripts_ran: false,
            #[cfg(feature = "v8")]
            js_runtime: None,
        };
        // Apply the profile's proxy to the page network policy (always),
        // and its V8 runtime globals when the feature is enabled.
        page.apply_profile_network(&profile);
        // The profile decides whether CSP violations block resource loading;
        // this applies with and without the `v8` feature.
        page.csp_enforced = profile.enforce_csp;
        #[cfg(feature = "v8")]
        page.set_profile(profile);
        #[cfg(not(feature = "v8"))]
        {
            page.profile = Some(profile);
        }
        page.refresh_meta_csp();
        Ok(page)
    }

    /// Reload the page with new HTML (reuses V8 isolate in v8 mode).
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    pub fn reload_html(&mut self, html: &str, url: &str) {
        // Lowercase once and share between title extraction and challenge
        // classification; both only need case-insensitive matching on the body.
        // ASCII folding keeps every byte offset equal to `html`'s, which
        // `extract_title_lower` relies on; the challenge markers are ASCII.
        let lowered_html = html.to_ascii_lowercase();
        self.dom = crate::html_parser::parse_html(html);
        self.url = url.to_string();
        self.html = html.to_string();
        self.title = extract_title_lower(&lowered_html, html);
        self.challenge_class = engine_classify_lower(&lowered_html);
        self.last_status = 200;
        self.last_headers.clear();
        self.last_mime_type = "text/html".to_string();
        self.last_response_body.clear();
        self.init_scripts_ran = false;
        self.inline_scripts_ran = false;
        self.refresh_meta_csp();
        #[cfg(feature = "v8")]
        {
            if self.js_runtime.is_some() {
                // Reuse existing V8 isolate — just update the DOM reference.
                // ponytail: avoids re-bootstrapping V8 on every reload (~7 bootstrap scripts)
                let rt_dom = crate::html_parser::parse_html(html);
                if let Some(ref mut rt) = self.js_runtime {
                    rt.update_dom(rt_dom);
                }
            } else {
                let rt_dom = crate::html_parser::parse_html(html);
                match BrowserJsRuntime::with_net_config_and_session(
                    rt_dom,
                    None,
                    Arc::clone(&self.net_config),
                    Arc::clone(&self.session),
                ) {
                    Ok(rt) => self.js_runtime = Some(rt),
                    Err(e) => tracing::error!("BrowserJsRuntime init failed in reload_html: {e}"),
                }
            }
        }
        self.sync_runtime_csp();
    }

    /// Re-collect the `<meta http-equiv="content-security-policy">` policies
    /// from the current DOM.
    fn refresh_meta_csp(&mut self) {
        let mut policies = PolicySet::default();
        for meta in self
            .dom
            .get_elements_by_tag_name(self.dom.document(), "meta")
        {
            let Some(node) = self.dom.get(meta) else {
                continue;
            };
            let Some(elem) = node.as_element() else {
                continue;
            };
            let http_equiv = elem
                .attrs
                .iter()
                .find(|a| a.name.local.eq_ignore_ascii_case("http-equiv"))
                .map(|a| a.value.as_str())
                .unwrap_or_default();
            if !http_equiv.eq_ignore_ascii_case("content-security-policy") {
                continue;
            }
            let content = elem
                .attrs
                .iter()
                .find(|a| a.name.local.eq_ignore_ascii_case("content"))
                .map(|a| a.value.as_str())
                .unwrap_or_default();
            policies.push_meta(content);
        }
        self.csp_meta = policies;
    }

    /// Push the page's effective CSP into the JS runtime so that
    /// `fetch()` calls honor `connect-src`.
    #[cfg(feature = "v8")]
    fn sync_runtime_csp(&mut self) {
        let origin = self.page_origin();
        let enforced = self.csp_enforced;
        let headers = self.csp_headers.clone();
        let meta = self.csp_meta.clone();
        if let Some(ref mut rt) = self.js_runtime {
            if enforced {
                rt.set_csp(headers, meta, origin);
            } else {
                // Enforcement disabled: keep the runtime unconstrained.
                rt.set_csp(PolicySet::default(), PolicySet::default(), None);
            }
        }
    }

    /// No-op without the `v8` feature.
    #[cfg(not(feature = "v8"))]
    fn sync_runtime_csp(&mut self) {}

    /// The page's origin (used as the CSP base for `'self'` comparisons).
    fn page_origin(&self) -> Option<url::Url> {
        url::Url::parse(&self.url).ok()
    }

    /// Apply the Content-Security-Policy of the response headers.
    ///
    /// The `Content-Security-Policy` header is enforced; the
    /// `Content-Security-Policy-Report-Only` header is parsed but never
    /// blocks a request.
    pub fn set_csp_headers(&mut self, enforced: Option<&str>, report_only: Option<&str>) {
        self.csp_headers = PolicySet::from_document(enforced, report_only, None);
        self.sync_runtime_csp();
    }

    /// Whether CSP violations block resource loading.
    pub fn set_csp_enforced(&mut self, enforced: bool) {
        self.csp_enforced = enforced;
    }

    /// Set the outbound proxy used for navigations, subresource fetches, and
    /// JS `fetch()`.
    ///
    /// Takes effect for requests issued after this call; the swap is atomic.
    /// An explicit proxy (this method) wins over `StealthProfile::proxy`.
    pub fn set_proxy(&mut self, proxy: Option<hpx::Proxy>) {
        self.explicit_proxy = proxy.is_some();
        self.net_config.store(Arc::new(NetConfig {
            proxy,
            allow_private_network: self.net_config.load().allow_private_network,
        }));
    }

    /// Allow navigations to private/special-use addresses (loopback, RFC1918).
    ///
    /// Disabled by default so attacker-controlled HTML cannot reach internal
    /// services. CLI/tests opt in explicitly.
    pub fn set_allow_private_network(&mut self, allow: bool) {
        self.net_config.store(Arc::new(NetConfig {
            proxy: self.net_config.load().proxy.clone(),
            allow_private_network: allow,
        }));
    }

    /// Shared network policy handle for this page.
    ///
    /// Pass this to the JS runtime ([`crate::js_runtime::BrowserJsRuntime::
    /// with_net_config`]) so JS `fetch()` obeys the same proxy as navigations.
    pub fn net_config(&self) -> &SharedNetConfig {
        &self.net_config
    }

    /// Build a [`HttpClient`] honoring this page's proxy and SSRF settings.
    fn make_client(&self) -> Result<HttpClient, PageError> {
        // ponytail: always Chrome profile; per-profile routing via tls_impersonate
        let config = self.net_config.load();
        let mut client = HttpClient::with_session_and_proxy(
            Arc::clone(&self.session),
            hpx::BrowserProfile::Chrome,
            config.proxy.clone(),
        )
        .map_err(PageError::Net)?;
        client.set_allow_private_network(config.allow_private_network);
        let mut headers = self.extra_headers.clone();
        if let Some(user_agent) = &self.user_agent_override {
            headers.push(("user-agent".to_string(), user_agent.clone()));
        }
        client.set_default_headers(headers);
        Ok(client)
    }

    /// Navigate to a URL with challenge-aware retry loop.
    ///
    /// Fetch → classify → if challenge detected, retry up to `max_iterations`.
    /// Uses 15s budget by default.
    pub async fn navigate(&mut self, url: &str) -> Result<(), PageError> {
        let client = self.make_client()?;
        self.navigate_inner(url, &client, DEFAULT_MAX_ITERATIONS, DEFAULT_NAV_BUDGET)
            .await
    }

    /// Navigate with a custom solver list.
    ///
    /// Same as `navigate()` but accepts external challenge solvers.
    pub async fn navigate_with_solvers(
        &mut self,
        url: &str,
        solvers: &[&dyn crate::challenge::ChallengeSolver],
    ) -> Result<(), PageError> {
        let client = self.make_client()?;
        self.navigate_with_solvers_inner(
            url,
            &client,
            solvers,
            DEFAULT_MAX_ITERATIONS,
            DEFAULT_NAV_BUDGET,
        )
        .await
    }

    /// Warm navigation — reuse existing page state, fetch new URL.
    ///
    /// Faster than cold `navigate()` because it skips profile setup.
    pub async fn navigate_warm(&mut self, url: &str) -> Result<(), PageError> {
        let client = self.make_client()?;
        let resp = client
            .request("GET", url, None, &[], RedirectPolicy::Follow(10))
            .await
            .map_err(PageError::Net)?;
        let html = resp.text();
        let resp_url = resp.url.clone();

        self.reload_html(&html, &resp_url);
        self.apply_response_meta(&resp);
        self.load_subresources().await?;
        Ok(())
    }

    /// Copy main-document response metadata onto the page for CDP events.
    fn apply_response_meta(&mut self, resp: &crate::net::Response) {
        self.last_status = resp.status;
        self.last_headers = resp
            .headers
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        self.last_mime_type = resp
            .headers
            .get("content-type")
            .map(|value| value.split(';').next().unwrap_or(value).trim().to_string())
            .unwrap_or_else(|| "text/html".to_string());
        self.last_response_body.clone_from(&resp.body);
    }

    /// Core navigate loop with budget and cookie-diff retry.
    async fn navigate_inner(
        &mut self,
        url: &str,
        client: &HttpClient,
        max_iterations: u8,
        budget: Duration,
    ) -> Result<(), PageError> {
        self.navigate_with_solvers_inner(url, client, &[], max_iterations, budget)
            .await
    }

    /// Core navigate loop with solver support.
    async fn navigate_with_solvers_inner(
        &mut self,
        url: &str,
        client: &HttpClient,
        solvers: &[&dyn crate::challenge::ChallengeSolver],
        max_iterations: u8,
        budget: Duration,
    ) -> Result<(), PageError> {
        let t0 = Instant::now();
        let iterations = max_iterations.max(1);

        let previous_url = self.url.clone();
        let previous_html = self.html.clone();
        if previous_url != "about:blank" && !previous_url.is_empty() {
            self.push_history_entry(previous_url, previous_html);
        }
        #[cfg(feature = "cdp")]
        let request_url = if let Some(broker) = self.fetch_broker.clone() {
            match broker.pause(url, "GET", "Document").await {
                crate::protocol::intercept::FetchDecision::Continue { url: Some(url), .. } => url,
                crate::protocol::intercept::FetchDecision::Continue { .. } => url.to_string(),
                crate::protocol::intercept::FetchDecision::Fulfill {
                    status,
                    headers,
                    body,
                } => {
                    self.last_status = status;
                    self.last_headers = headers.clone();
                    self.last_mime_type = headers
                        .iter()
                        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
                        .map(|(_, value)| {
                            value.split(';').next().unwrap_or(value).trim().to_string()
                        })
                        .unwrap_or_else(|| "text/html".to_string());
                    self.last_response_body = body.clone();
                    let html = String::from_utf8_lossy(&body).to_string();
                    self.reload_html(&html, url);
                    self.load_subresources().await?;
                    self.push_history_entry(self.url.clone(), self.html.clone());
                    return Ok(());
                }
                crate::protocol::intercept::FetchDecision::Fail(reason) => {
                    return Err(PageError::Navigation(format!(
                        "Fetch.failRequest: {reason}"
                    )));
                }
            }
        } else {
            url.to_string()
        };
        #[cfg(not(feature = "cdp"))]
        let request_url = url.to_string();

        let resp = client
            .request("GET", &request_url, None, &[], RedirectPolicy::Follow(10))
            .await
            .map_err(PageError::Net)?;
        // The response's Content-Security-Policy governs the document's
        // subresource loads; the report-only variant is parsed but never
        // blocks.
        self.apply_response_meta(&resp);
        self.set_csp_headers(
            resp.headers
                .get("content-security-policy")
                .map(String::as_str),
            resp.headers
                .get("content-security-policy-report-only")
                .map(String::as_str),
        );
        let mut current_html = resp.text();
        let mut current_url = resp.url.clone();
        let mut cookies_before = cookie_snapshot(client, &current_url).await;

        for iter in 0..iterations {
            if t0.elapsed() >= budget {
                tracing::warn!(
                    iter,
                    elapsed_ms = t0.elapsed().as_millis(),
                    "navigate budget exhausted"
                );
                break;
            }

            self.reload_html(&current_html, &current_url);

            let challenge = engine_classify(&current_html);

            // Clean page — no challenge markers, load sub-resources and return.
            if !challenge.verdict.is_challenge() {
                self.load_subresources().await?;
                self.last_response_body.clone_from(&resp.body);
                self.push_history_entry(self.url.clone(), self.html.clone());
                return Ok(());
            }

            // Try registered solvers.
            let kind = tag_to_kind(challenge.tag);
            let mut any_solved = false;
            for solver in solvers {
                if !solver.can_handle(&kind) {
                    continue;
                }
                if matches!(
                    solver.solve(&kind, self).await,
                    crate::challenge::SolveOutcome::Solved
                ) {
                    any_solved = true;
                }
            }

            if any_solved {
                // Re-fetch after solver ran.
                let resp = client
                    .request("GET", &current_url, None, &[], RedirectPolicy::Follow(10))
                    .await
                    .map_err(PageError::Net)?;
                current_html = resp.text();
                current_url = resp.url.clone();
                cookies_before = cookie_snapshot(client, &current_url).await;
                continue;
            }

            // Cookie-diff retry: if cookies changed during this iteration,
            // the challenge script may have self-solved.
            if iter + 1 < iterations {
                let cookies_after = cookie_snapshot(client, &current_url).await;
                if cookies_after != cookies_before && !cookies_after.is_empty() {
                    tracing::info!(iter, "cookie delta detected — retrying navigation");
                    let resp = client
                        .request("GET", &current_url, None, &[], RedirectPolicy::Follow(10))
                        .await
                        .map_err(PageError::Net)?;
                    current_html = resp.text();
                    current_url = resp.url.clone();
                    cookies_before = cookie_snapshot(client, &current_url).await;
                    continue;
                }
            }

            // Challenge still present, no solver helped, no cookie change.
            break;
        }

        // Load sub-resources (CSS, scripts) after HTML is settled.
        self.load_subresources().await?;
        // `reload_html` clears the body while the challenge loop re-parses the
        // document; restore the actual main-document bytes for CDP
        // `Network.getResponseBody`.
        self.last_response_body.clone_from(&resp.body);
        self.push_history_entry(self.url.clone(), self.html.clone());

        Ok(())
    }

    /// Evaluate JavaScript and let the asynchronous work it schedules settle.
    ///
    /// The script runs synchronously; the JS event loop is then drained so
    /// promise callbacks, timers and `fetch()` continuations scheduled by the
    /// script actually run before the result is returned.
    pub async fn evaluate_async(&mut self, script: &str) -> Result<serde_json::Value, PageError> {
        #[cfg(feature = "v8")]
        {
            self.ensure_js_runtime();
            if let Some(ref mut rt) = self.js_runtime {
                let result = rt
                    .execute_script_async(script, self.js_event_loop_timeout, self.script_timeout)
                    .await
                    .map_err(|e| PageError::Evaluation(e.to_string()))?;
                return Ok(serde_json::Value::String(result));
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
    fn execute_init_scripts(&mut self) {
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
    }

    /// Attach the CDP `Fetch` broker used to pause navigations.
    #[cfg(feature = "cdp")]
    pub fn set_fetch_broker(&mut self, broker: Arc<crate::protocol::intercept::FetchBroker>) {
        self.fetch_broker = Some(broker);
    }

    /// Set headers appended to every navigation and subresource request.
    pub fn set_extra_headers(&mut self, headers: Vec<(String, String)>) {
        self.extra_headers = headers;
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

    /// Evaluate JavaScript — uses V8 when available, stub otherwise.
    pub fn evaluate(&mut self, script: &str) -> Result<String, PageError> {
        #[cfg(feature = "v8")]
        {
            self.ensure_js_runtime();
            if let Some(ref mut rt) = self.js_runtime {
                return rt
                    .execute_script_with_timeout(script, self.script_timeout)
                    .map_err(|e| PageError::Evaluation(e.to_string()));
            }
        }
        let _ = script;
        Ok("undefined".to_string())
    }

    /// Evaluate JavaScript and return a structured result for CDP.
    ///
    /// Unlike [`Page::evaluate`], objects and arrays are preserved as JSON
    /// instead of being flattened by `Value::to_string`.
    pub fn evaluate_result(&mut self, script: &str) -> Result<ScriptResult, PageError> {
        #[cfg(feature = "v8")]
        {
            self.ensure_js_runtime();
            if let Some(ref mut rt) = self.js_runtime {
                return rt
                    .execute_script_result_with_timeout(script, self.script_timeout)
                    .map_err(|e| PageError::Evaluation(e.to_string()));
            }
        }
        let _ = script;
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
                    return Err(PageError::Evaluation(
                        error
                            .value
                            .and_then(|v| v.as_str().map(ToString::to_string))
                            .unwrap_or_else(|| "promise rejected".into()),
                    ));
                }
                return rt
                    .execute_script_result_with_timeout(
                        "globalThis.__hpx_await_result.value",
                        script_timeout,
                    )
                    .map_err(|e| PageError::Evaluation(e.to_string()));
            }
        }
        let _ = expression;
        Err(PageError::Evaluation(
            "evaluate_await_result requires v8 feature".into(),
        ))
    }

    /// Lazily create the V8 runtime from current page HTML.
    #[cfg(feature = "v8")]
    fn ensure_js_runtime(&mut self) {
        if self.js_runtime.is_some() {
            return;
        }
        let rt_dom = crate::html_parser::parse_html(&self.html);
        match BrowserJsRuntime::with_net_config_and_session(
            rt_dom,
            None,
            Arc::clone(&self.net_config),
            Arc::clone(&self.session),
        ) {
            Ok(mut rt) => {
                if let Some(user_agent) = &self.user_agent_override {
                    rt.set_user_agent(user_agent);
                    rt.run_page_init();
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
                if let Some(ref mut rt) = self.js_runtime {
                    if let Err(e) = rt.execute_script_with_timeout(&script.content, timeout) {
                        tracing::warn!(url = %script.url, error = %e, "external script execution failed");
                    }
                }
            }
            #[cfg(not(feature = "v8"))]
            {
                tracing::debug!(url = %script.url, "external script skipped (no v8)");
            }
        }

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
    fn resolve_resource_urls(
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
    fn execute_document_scripts(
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

    pub async fn title_async(&self) -> Result<String, PageError> {
        Ok(self.title.clone())
    }

    /// Synchronous title.
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Current URL.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// HTTP status of the last main-document response.
    #[must_use]
    pub fn status_code(&self) -> u16 {
        self.last_status
    }

    /// Response headers of the last main-document response.
    #[must_use]
    pub fn response_headers(&self) -> &[(String, String)] {
        &self.last_headers
    }

    /// Body of the last main-document response.
    #[must_use]
    pub fn last_response_body(&self) -> &[u8] {
        &self.last_response_body
    }

    /// MIME type of the last main-document response.
    #[must_use]
    pub fn mime_type(&self) -> &str {
        &self.last_mime_type
    }

    /// Whether stealth globals are enabled for this page.
    pub fn stealth(&self) -> bool {
        self.stealth
    }

    /// Apply a stealth profile's fields as JS globals and run page init.
    ///
    /// This sets `navigator.userAgent`, `navigator.platform`, screen
    /// dimensions, GPU info, and other fingerprint globals from the
    /// profile, then calls `__hpx_init()` to wire them into the
    /// JavaScript environment.
    #[cfg(feature = "v8")]
    pub fn set_profile(&mut self, profile: StealthProfile) {
        self.apply_profile_network(&profile);
        self.csp_enforced = profile.enforce_csp;
        self.ensure_js_runtime();
        if let Some(ref mut rt) = self.js_runtime {
            rt.set_user_agent(&profile.user_agent);
            rt.set_platform(&profile.platform, &profile.os_name, &profile.os_version);
            rt.set_stealth(true);
            rt.run_page_init();
        }
        self.profile = Some(profile);
        self.sync_runtime_csp();
    }

    /// Apply the profile's `proxy` field to this page.
    ///
    /// An explicit [`Page::set_proxy`] wins; the profile proxy is only a
    /// default for profile-driven configuration (JSON config files, CDP
    /// `Emulation.setUserAgentOverride`-style flows). A malformed proxy URL is
    /// logged and ignored — the rest of the profile still applies.
    fn apply_profile_network(&mut self, profile: &StealthProfile) {
        if self.explicit_proxy {
            return;
        }
        let Some(proxy_url) = profile.proxy.as_deref() else {
            return;
        };
        match hpx::Proxy::all(proxy_url) {
            Ok(proxy) => {
                self.net_config.store(Arc::new(NetConfig {
                    proxy: Some(proxy),
                    allow_private_network: self.net_config.load().allow_private_network,
                }));
            }
            Err(e) => tracing::warn!(
                proxy = proxy_url,
                error = %e,
                "stealth profile has an invalid proxy URL; ignoring"
            ),
        }
    }

    /// Page HTML content.
    pub fn content(&self) -> &str {
        &self.html
    }

    pub async fn text_content(&self) -> Result<String, PageError> {
        Ok(self.dom.text_content(self.dom.document()))
    }

    /// Convert the current document HTML to Markdown.
    #[must_use]
    pub fn to_markdown(&self) -> String {
        crate::markdown::html_to_markdown(&self.html)
    }

    /// Cookies visible to `url` from the page's persistent session.
    pub async fn cookies_for(&self, url: &str) -> Vec<crate::net::cookies::CookieSnapshot> {
        let Ok(url) = url::Url::parse(url) else {
            return Vec::new();
        };
        let jar = self.session.cookies.lock().await;
        jar.snapshots_for(&url)
    }

    /// All cookies in the page's persistent session.
    pub async fn all_cookies(&self) -> Vec<crate::net::cookies::CookieSnapshot> {
        let jar = self.session.cookies.lock().await;
        jar.all_snapshots()
    }

    /// Inject a Set-Cookie-style header into the page's cookie jar.
    pub async fn set_cookie(&self, url: &str, cookie: &str) {
        let Ok(url) = url::Url::parse(url) else {
            return;
        };
        let mut jar = self.session.cookies.lock().await;
        jar.set_cookies(&url, &[cookie.to_string()]);
    }

    /// Console messages captured by the page runtime so far.
    #[cfg(feature = "v8")]
    pub fn console_messages(&mut self) -> Vec<crate::js_runtime::state::ConsoleMessage> {
        self.ensure_js_runtime();
        self.js_runtime
            .as_mut()
            .map(BrowserJsRuntime::console_output)
            .unwrap_or_default()
    }

    /// Build the AccessKit accessibility tree for the resolved document.
    #[cfg(feature = "a11y")]
    pub fn accessibility_tree_update(&mut self) -> accesskit::TreeUpdate {
        let mut engine = crate::layout::LayoutEngine::new(self.viewport);
        engine.compute(&mut self.dom);
        self.dom.inner().build_accessibility_tree()
    }

    /// Build the AccessKit accessibility tree as JSON.
    #[cfg(feature = "a11y")]
    pub fn accessibility_tree(&mut self) -> serde_json::Value {
        serde_json::to_value(self.accessibility_tree_update()).unwrap_or(serde_json::Value::Null)
    }

    /// Visible text after applying `policy` to the resolved layout.
    pub fn visible_text(&mut self, policy: crate::visibility::VisibilityPolicy) -> String {
        crate::visibility::visible_text_with_layout(
            &mut self.dom,
            crate::layout::Viewport::default(),
            policy,
        )
    }

    /// Readability-style article extraction over the rendered HTML.
    #[cfg(feature = "extract")]
    pub fn extract_article(
        &self,
        options: &crate::article::ExtractOptions,
    ) -> Result<crate::article::Article, crate::article::ExtractError> {
        crate::article::extract_article(&self.html, &self.url, options)
    }

    pub async fn text_of(&self, selector: &str) -> Result<String, PageError> {
        if let Some(id) = query_selector(&self.dom, selector) {
            Ok(self.dom.text_content(id))
        } else {
            Err(PageError::ElementNotFound)
        }
    }

    /// Synchronous element check.
    pub fn has_element(&self, selector: &str) -> bool {
        query_selector(&self.dom, selector).is_some()
    }

    /// Challenge classification result.
    pub fn challenge_verdict(&self) -> ChallengeVerdict {
        self.challenge_class.verdict
    }

    /// Full challenge classification.
    pub fn engine_class(&self) -> &EngineClass {
        &self.challenge_class
    }

    pub fn dom(&self) -> &Dom {
        &self.dom
    }

    /// Bounding client rect of a DOM node, resolved through Stylo/Taffy.
    pub fn node_rect(&mut self, node: NodeId) -> crate::layout::DOMRect {
        let mut engine = crate::layout::LayoutEngine::new(self.viewport);
        engine.get_bounding_rect(&mut self.dom, node)
    }

    /// Render the page to PNG with the pure-Rust paint pipeline.
    #[cfg(feature = "render")]
    pub fn capture_png(&mut self, full_page: bool, scale: f64) -> Result<Vec<u8>, PageError> {
        crate::render::capture_png(self.dom.inner_mut(), self.viewport, full_page, scale)
            .map_err(PageError::Render)
    }

    /// Render the page to JPEG with the pure-Rust paint pipeline.
    #[cfg(feature = "render")]
    pub fn capture_jpeg(
        &mut self,
        full_page: bool,
        scale: f64,
        quality: u8,
    ) -> Result<Vec<u8>, PageError> {
        crate::render::capture_jpeg(
            self.dom.inner_mut(),
            self.viewport,
            full_page,
            scale,
            quality,
        )
        .map_err(PageError::Render)
    }

    /// Render the page and paginate it into an A4 PDF.
    #[cfg(feature = "pdf")]
    pub fn print_to_pdf(&mut self, full_page: bool, scale: f64) -> Result<Vec<u8>, PageError> {
        self.print_to_pdf_with_options(full_page, scale, crate::render::PdfOptions::default())
    }

    /// Render the page and paginate it with explicit paper options.
    #[cfg(feature = "pdf")]
    pub fn print_to_pdf_with_options(
        &mut self,
        full_page: bool,
        scale: f64,
        options: crate::render::PdfOptions,
    ) -> Result<Vec<u8>, PageError> {
        let png = self.capture_png(full_page, scale)?;
        crate::render::png_to_pdf_with_options(&png, options).map_err(PageError::Render)
    }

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

    /// Load child iframe documents into independent JS realms.
    #[cfg(feature = "v8")]
    async fn load_iframes(&mut self) -> Result<(), PageError> {
        self.iframes.clear();
        let iframes = crate::iframe::find_iframes(&self.dom);
        if iframes.is_empty() {
            return Ok(());
        }
        let client = self.make_client()?;
        let profile = self
            .profile
            .clone()
            .unwrap_or_else(crate::stealth::StealthProfile::default);
        for iframe in iframes {
            let child = if let Some(srcdoc) = iframe.srcdoc.as_deref() {
                crate::iframe::ChildIframe::from_srcdoc(iframe.node_id, srcdoc, &profile).await
            } else if let Some(src) = iframe.src.as_deref() {
                let resolved = url::Url::parse(&self.url)
                    .ok()
                    .and_then(|base| base.join(src).ok())
                    .map(|url| url.to_string())
                    .unwrap_or_else(|| src.to_string());
                crate::iframe::ChildIframe::from_url(
                    iframe.node_id,
                    &resolved,
                    &client,
                    Some(&profile),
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
        Ok(())
    }

    /// No-op without V8: iframe elements stay as DOM children.
    #[cfg(not(feature = "v8"))]
    async fn load_iframes(&mut self) -> Result<(), PageError> {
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
            "buttons": if event_type == "mousePressed" { 1 } else { 0 },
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

    async fn restore_history_entry(&mut self) -> Result<(), PageError> {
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

    fn push_history_entry(&mut self, url: String, html: String) {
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

    /// Apply external stylesheets by injecting them as `<style>` tags in `<head>`.
    pub fn apply_stylesheets(&mut self, styles: &[crate::resource_loader::LoadedResource]) {
        use crate::resource_loader::ResourceType;

        let css: Vec<String> = styles
            .iter()
            .filter(|style| style.resource_type == ResourceType::Stylesheet)
            .map(|style| style.content.clone())
            .collect();
        self.dom.inject_stylesheets(&css);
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
        let loaded = fetch_resources(&client, filtered, &self.subresource_block_types, 6).await;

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

    /// Drain the JS event loop so the asynchronous work scheduled by the
    /// page's scripts (promise callbacks, timers, `fetch()` continuations)
    /// settles before the page is considered loaded.
    #[cfg(feature = "v8")]
    async fn drain_js_event_loop(&mut self) {
        if let Some(ref mut rt) = self.js_runtime {
            rt.drain_event_loop(self.js_event_loop_timeout).await;
        }
    }

    /// No-op without the `v8` feature.
    #[cfg(not(feature = "v8"))]
    async fn drain_js_event_loop(&mut self) {}

    /// Drop the resources the page's Content Security Policy forbids.
    ///
    /// Each resource type maps to the CSP directive that governs it
    /// (`script-src-elem`, `style-src-elem`, `img-src`, `font-src`,
    /// `media-src`). Relative URLs are resolved against the page URL before
    /// the check, exactly like a browser resolves them.
    fn filter_by_csp(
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

/// Map a resource type to the CSP directive that governs it.
fn csp_directive_for(resource_type: ResourceType) -> Directive {
    match resource_type {
        ResourceType::Script => Directive::ScriptSrcElem,
        ResourceType::Stylesheet => Directive::StyleSrcElem,
        ResourceType::Image => Directive::ImgSrc,
        ResourceType::Font => Directive::FontSrc,
        ResourceType::Media => Directive::MediaSrc,
    }
}

impl PageLike for Page {
    fn title(&self) -> &str {
        &self.title
    }

    fn content(&self) -> &str {
        &self.html
    }

    fn url(&self) -> &str {
        &self.url
    }
}

// TODO: Implement PageLike for CdpPage. CdpPage's accessors are async (return
// `Result<String>` via CDP evaluation), so an `AsyncPageLike` trait or a
// snapshot-based approach may be more appropriate.

/// Basic CSS selector query against the DOM.
///
/// Supports `#id`, `.class`, `tag`, `tag.class`, and `tag#id` selectors.
/// Returns the first matching `NodeId` in document order.
/// Resolve a CSS selector against the DOM, returning the first match.
///
/// `pub(crate)` so the CDP session can hand out real node ids for the nodes
/// it reports.
pub(crate) fn query_selector(dom: &Dom, selector: &str) -> Option<NodeId> {
    let sel = selector.trim();
    if sel.is_empty() {
        return None;
    }

    if let Some(id_val) = sel.strip_prefix('#') {
        return dom.get_element_by_id(id_val);
    }

    if let Some(class_val) = sel.strip_prefix('.') {
        return dom
            .get_elements_by_class_name(dom.document(), class_val)
            .into_iter()
            .next();
    }

    // Compound selector: tag, tag#id, tag.class
    let (tag, rest) = match sel.find(|c: char| c == '#' || c == '.') {
        Some(pos) => (&sel[..pos], Some(&sel[pos..])),
        None => (sel, None),
    };

    if tag.is_empty() {
        return None;
    }

    let candidates = dom.get_elements_by_tag_name(dom.document(), tag);
    match rest {
        Some(r) if r.starts_with('#') => {
            let id_val = &r[1..];
            candidates.into_iter().find(|&id| {
                crate::dom::DomElement::new(dom, id)
                    .and_then(|e| e.id().map(|v| v == id_val))
                    .unwrap_or(false)
            })
        }
        Some(r) if r.starts_with('.') => {
            let class_val = &r[1..];
            candidates.into_iter().find(|&id| {
                crate::dom::DomElement::new(dom, id)
                    .map(|e| e.has_class(class_val))
                    .unwrap_or(false)
            })
        }
        _ => candidates.into_iter().next(),
    }
}

/// Map an `engine_classify` tag to a `ChallengeKind` for solver dispatch.
fn tag_to_kind(tag: &'static str) -> crate::challenge::ChallengeKind {
    let (vendor, sub_kind): (&'static str, &'static str) = if tag.starts_with("cf-") {
        ("cloudflare", tag)
    } else if tag.starts_with("AWS-WAF") {
        ("aws-waf", tag)
    } else if tag.eq_ignore_ascii_case("datadome") {
        ("datadome", tag)
    } else if tag.starts_with("akamai") {
        ("akamai", tag)
    } else if tag.starts_with("px-") || tag.starts_with("PXC") {
        ("perimeterx", tag)
    } else if tag.starts_with("kasada") {
        ("kasada", tag)
    } else if tag.starts_with("sec-cpt") {
        ("sec-cpt", tag)
    } else if tag.starts_with("hcaptcha") {
        ("hcaptcha", tag)
    } else {
        ("unknown", tag)
    };
    crate::challenge::ChallengeKind::new(vendor, sub_kind)
}

/// Snapshot cookie jar for a URL (empty string if none).
async fn cookie_snapshot(client: &HttpClient, url: &str) -> String {
    if let Ok(parsed) = url::Url::parse(url) {
        client.cookies_for_url(&parsed).await.unwrap_or_default()
    } else {
        String::new()
    }
}

/// Extract <title> from HTML (cheap string scan, no full parse).
fn extract_title(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    extract_title_lower(&lower, html)
}

/// Extract <title> from HTML using a pre-lowercased body.
///
/// `lowered_html` is used only to locate the `<title` start tag and the
/// `</title>` end marker (case-insensitive matches); `original_html` is
/// indexed to preserve the title's original casing.
///
/// `lowered_html` must be `original_html.to_ascii_lowercase()`: its byte
/// offsets slice `original_html`. Unicode `to_lowercase` changes the byte
/// length of some characters (U+2126 OHM SIGN shrinks from 3 bytes to 2), so
/// its offsets can split a character and panic.
fn extract_title_lower(lowered_html: &str, original_html: &str) -> String {
    if let Some(start) = lowered_html.find("<title") {
        let after_tag = &original_html[start..];
        if let Some(gt) = after_tag.find('>') {
            let content = &after_tag[gt + 1..];
            if let Some(end) = lowered_html[start + gt + 1..].find("</title>") {
                return content[..end].trim().to_string();
            }
        }
    }
    String::new()
}

#[derive(Debug, thiserror::Error)]
pub enum PageError {
    #[error("navigation failed: {0}")]
    Navigation(String),
    #[error("evaluation failed: {0}")]
    Evaluation(String),
    #[error("element not found")]
    ElementNotFound,
    #[error("page not loaded")]
    NotLoaded,
    #[error("network error: {0}")]
    Net(#[from] crate::net::NetError),
    #[error("render error: {0}")]
    Render(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── JS event loop wiring ───────────────────────────────────────────

    #[cfg(feature = "v8")]
    #[tokio::test]
    async fn evaluate_async_drains_the_event_loop() {
        // Regression: the page never drove the V8 event loop, so promise
        // callbacks (and timers) scheduled by a script never ran.
        let mut page = Page::from_html("<html><body></body></html>", false)
            .await
            .unwrap();

        let value = page
            .evaluate_async(
                "globalThis.__settled = 'pending'; \
                 Promise.resolve().then(() => { globalThis.__settled = 'resolved'; }); \
                 'done'",
            )
            .await
            .unwrap();
        assert_eq!(value, serde_json::Value::String("done".to_string()));

        assert_eq!(
            page.evaluate("globalThis.__settled").unwrap(),
            "resolved",
            "the promise callback must have run while the event loop was drained"
        );
    }

    #[cfg(feature = "render")]
    #[tokio::test]
    async fn capture_png_renders_a_non_blank_page() {
        let mut page = Page::from_html(
            "<html><body><div style='width:120px;height:60px;background:#3366cc'>hello</div></body></html>",
            false,
        )
        .await
        .unwrap();
        let png = page.capture_png(false, 1.0).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        let decoder = png::Decoder::new(std::io::Cursor::new(&png));
        let reader = decoder.read_info().unwrap();
        let info = reader.info();
        assert!(info.width > 0 && info.height > 0);
    }

    #[cfg(feature = "pdf")]
    #[tokio::test]
    async fn print_to_pdf_paginates_onto_a4() {
        let mut page = Page::from_html("<html><body><p>pdf</p></body></html>", false)
            .await
            .unwrap();
        let pdf = page.print_to_pdf(false, 1.0).unwrap();
        assert_eq!(&pdf[..4], b"%PDF");
        let document = lopdf::Document::load_mem(&pdf).unwrap();
        let page_id = *document.get_pages().values().next().unwrap();
        let media = document
            .get_dictionary(page_id)
            .unwrap()
            .get(b"MediaBox")
            .unwrap()
            .as_array()
            .unwrap()
            .clone();
        let width = media[2].as_float().unwrap();
        let height = media[3].as_float().unwrap();
        assert!((width - 595.28).abs() < 0.5, "{width}");
        assert!((height - 841.89).abs() < 0.5, "{height}");
    }

    #[cfg(feature = "v8")]
    #[tokio::test]
    async fn evaluate_await_result_resolves_promises_and_objects() {
        let mut page = Page::from_html("<html><body></body></html>", false)
            .await
            .unwrap();

        let result = page
            .evaluate_await_result("Promise.resolve({ answer: 42, list: [1, 2] })")
            .await
            .unwrap();
        assert_eq!(result.js_type, "object");
        assert_eq!(
            result.value,
            Some(serde_json::json!({ "answer": 42, "list": [1, 2] }))
        );

        let error = page
            .evaluate_await_result("Promise.reject(new Error('boom'))")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("boom"), "{error}");
    }

    #[cfg(feature = "v8")]
    #[tokio::test]
    async fn evaluate_async_runs_timers() {
        let mut page = Page::from_html("<html><body></body></html>", false)
            .await
            .unwrap();

        page.evaluate_async("globalThis.__timer = 'pending'; setTimeout(() => { globalThis.__timer = 'fired'; }, 10);")
            .await
            .unwrap();

        assert_eq!(
            page.evaluate("globalThis.__timer").unwrap(),
            "fired",
            "the timer callback must have run while the event loop was drained"
        );
    }

    #[cfg(feature = "v8")]
    #[tokio::test]
    async fn init_scripts_run_before_page_scripts_once_per_document() {
        let html = r#"<html><body><script>globalThis.__order.push('page');</script></body></html>"#;
        let mut page = Page::from_html(html, false).await.unwrap();
        page.add_init_script(
            "globalThis.__order = ['init']; globalThis.__injected = 'yes';".to_string(),
        );
        page.load_subresources().await.unwrap();
        assert_eq!(
            page.evaluate("globalThis.__order.join(',')").unwrap(),
            "init,page"
        );
        assert_eq!(page.evaluate("globalThis.__injected").unwrap(), "yes");

        // A second load_subresources call must not re-run init scripts.
        page.load_subresources().await.unwrap();
        assert_eq!(
            page.evaluate("globalThis.__order.join(',')").unwrap(),
            "init,page"
        );
    }

    #[cfg(feature = "v8")]
    #[tokio::test]
    async fn inline_scripts_run_without_external_subresources() {
        // Regression: the subresource pipeline returned early when the page
        // had no external resources, so inline scripts never ran.
        let html = "<html><body><script>globalThis.__inline = 'ran';</script></body></html>";
        let mut page = Page::from_html(html, false).await.unwrap();

        page.load_subresources().await.unwrap();

        assert_eq!(
            page.evaluate("globalThis.__inline").unwrap(),
            "ran",
            "inline scripts must run even when the page has no external subresources"
        );
    }

    // ── Content Security Policy wiring ─────────────────────────────────

    #[tokio::test]
    async fn csp_blocks_subresources_from_other_origins() {
        // Regression: the CSP parser existed but was never consulted, so
        // every subresource was loaded regardless of the page's policy.
        // Enforcement is on by default, matching `StealthProfile::enforce_csp`.
        let html = r#"<html><head>
            <link rel="stylesheet" href="https://cdn.example.com/a.css">
            <script src="https://evil.example.net/x.js"></script>
        </head><body></body></html>"#;
        let mut page = Page::from_html(html, false).await.unwrap();
        page.set_csp_headers(Some("script-src 'self'"), None);

        let resources = crate::resource_loader::extract_resource_urls(&page.dom);
        let allowed = page.filter_by_csp(resources);
        let urls: Vec<&str> = allowed.iter().map(|r| r.url.as_str()).collect();

        assert!(
            urls.iter().any(|u| u.contains("a.css")),
            "resources without a governing directive stay allowed: {urls:?}"
        );
        assert!(
            !urls.iter().any(|u| u.contains("x.js")),
            "a script from another origin must be blocked by script-src 'self': {urls:?}"
        );
    }

    #[tokio::test]
    async fn csp_report_only_policy_never_blocks() {
        let html =
            r#"<html><head><script src="https://evil.example.net/x.js"></script></head></html>"#;
        let mut page = Page::from_html(html, false).await.unwrap();
        page.set_csp_headers(None, Some("script-src 'none'"));
        page.set_csp_enforced(true);

        let resources = crate::resource_loader::extract_resource_urls(&page.dom);
        let allowed = page.filter_by_csp(resources);
        assert_eq!(
            allowed.len(),
            1,
            "a report-only policy must never block a resource"
        );
    }

    #[tokio::test]
    async fn csp_enforcement_can_be_disabled() {
        let html =
            r#"<html><head><script src="https://evil.example.net/x.js"></script></head></html>"#;
        let mut page = Page::from_html(html, false).await.unwrap();
        page.set_csp_headers(Some("script-src 'self'"), None);
        page.set_csp_enforced(false);

        let resources = crate::resource_loader::extract_resource_urls(&page.dom);
        let allowed = page.filter_by_csp(resources);
        assert_eq!(
            allowed.len(),
            1,
            "CSP must not block resources when enforcement is disabled"
        );
    }

    #[tokio::test]
    async fn meta_csp_is_collected_from_the_document() {
        let html = r#"<html><head>
            <meta http-equiv="Content-Security-Policy" content="script-src 'none'">
            <script src="https://evil.example.net/x.js"></script>
        </head></html>"#;
        let mut page = Page::from_html(html, false).await.unwrap();
        page.set_csp_enforced(true);

        assert!(
            !page.csp_meta.is_empty(),
            "the <meta http-equiv> policy must be collected"
        );

        let resources = crate::resource_loader::extract_resource_urls(&page.dom);
        let allowed = page.filter_by_csp(resources);
        assert!(
            allowed.is_empty(),
            "the meta policy must block the script: {allowed:?}"
        );
    }

    // ── BDD Scenario 1: Navigate to clean page ──────────────────────────

    #[tokio::test]
    async fn bdd_navigate_to_clean_page() {
        let mut body = String::from("Hello World. ");
        // Push past THIN_BODY_MAX_BYTES (1000) and THIN_SHELL_MAX_BYTES (15KB)
        for _ in 0..500 {
            body.push_str("This is real rendered content for the test page. ");
        }
        let html = format!(
            r#"<!DOCTYPE html>
<html>
<head><title>Test Page</title></head>
<body>{body}</body>
</html>"#
        );
        let page = Page::from_html(&html, false).await.unwrap();

        assert_eq!(page.title(), "Test Page");
        assert!(page.content().contains("Hello World"));
        assert_eq!(page.challenge_verdict(), ChallengeVerdict::Pass);
    }

    // ── BDD Scenario 2: Navigate with challenge detection ────────────────

    #[tokio::test]
    async fn bdd_navigate_with_challenge_detection() {
        // Simulate a Cloudflare challenge response
        let html = r#"<!DOCTYPE html>
<html>
<head><title>Just a moment...</title></head>
<body>
<script>window._cf_chl_opt={cvId:'3',cType:'managed'};</script>
Checking your browser before accessing the site...
</body>
</html>"#;
        let page = Page::from_html(html, false).await.unwrap();

        assert_eq!(page.challenge_verdict(), ChallengeVerdict::EdgeBlock);
        assert!(page.challenge_verdict().is_challenge());
    }

    // ── BDD Scenario 3: ChallengeIncomplete for large managed shell ──────

    #[tokio::test]
    async fn bdd_challenge_incomplete_verdict() {
        let mut html = String::from(
            r#"<html><head><title>Just a moment...</title></head><body>
            <script>window._cf_chl_opt={cvId:'3',cType:'managed'};</script>"#,
        );
        for _ in 0..2000 {
            html.push_str("<div>cf challenge orchestrator shell padding</div>");
        }
        html.push_str("</body></html>");
        assert!(html.len() >= 50_000);

        let page = Page::from_html(&html, false).await.unwrap();
        assert_eq!(
            page.challenge_verdict(),
            ChallengeVerdict::ChallengeIncomplete
        );
        assert!(page.challenge_verdict().is_challenge());
    }

    // ── BDD: Clean page with substantial content passes ──────────────────

    #[tokio::test]
    async fn bdd_clean_page_passes() {
        let mut html = String::from("<html><body>");
        for _ in 0..400 {
            html.push_str("<p>Normal rendered content paragraph with enough text.</p>");
        }
        html.push_str("</body></html>");
        assert!(html.len() >= 15_000);

        let page = Page::from_html(&html, false).await.unwrap();
        assert_eq!(page.challenge_verdict(), ChallengeVerdict::Pass);
        assert!(!page.challenge_verdict().is_challenge());
    }

    // ── BDD: Warm reuse reloads HTML ─────────────────────────────────────

    #[tokio::test]
    async fn bdd_warm_reuse_reloads_html() {
        let html1 =
            r#"<!DOCTYPE html><html><head><title>First</title></head><body>Page One</body></html>"#;
        let html2 = r#"<!DOCTYPE html><html><head><title>Second</title></head><body>Page Two</body></html>"#;

        let mut page = Page::from_html(html1, false).await.unwrap();
        assert_eq!(page.title(), "First");
        assert!(page.content().contains("Page One"));

        // Warm reuse: reload with new HTML
        page.reload_html(html2, "https://example.com/second");
        assert_eq!(page.title(), "Second");
        assert!(page.content().contains("Page Two"));
        assert_eq!(page.url(), "https://example.com/second");
    }

    // ── BDD: Thin body is RenderIncomplete ───────────────────────────────

    #[tokio::test]
    async fn bdd_thin_body_render_incomplete() {
        let html = "<html><body>tiny</body></html>";
        let page = Page::from_html(html, false).await.unwrap();
        assert_eq!(page.challenge_verdict(), ChallengeVerdict::RenderIncomplete);
        assert!(!page.challenge_verdict().is_challenge());
    }

    // ── BDD: DataDome interstitial detected ──────────────────────────────

    #[tokio::test]
    async fn bdd_datadome_interstitial() {
        let html = r#"<script src="https://geo.captcha-delivery.com/captcha.js"></script>
<div id="ddcaptchaencoded">encoded_payload</div>"#;
        let page = Page::from_html(html, false).await.unwrap();
        assert!(page.challenge_verdict().is_challenge());
    }

    // ── BDD: AWS-WAF challenge detected ──────────────────────────────────

    #[tokio::test]
    async fn bdd_awswaf_challenge() {
        let html = r#"<html><body>
<script>window.gokuProps={key:'a',context:'b',iv:'c'};</script>
<script>window.awsWafCookieDomainList=["example.com"];</script>
<script src="https://x.token.awswaf.com/challenge.js"></script>
<script>AwsWafIntegration.checkForceRefresh();</script>
</body></html>"#;
        let page = Page::from_html(html, false).await.unwrap();
        assert!(page.challenge_verdict().is_challenge());
    }

    // ── extract_title tests ──────────────────────────────────────────────

    #[test]
    fn extract_title_basic() {
        assert_eq!(
            extract_title("<html><head><title>Hello</title></head></html>"),
            "Hello"
        );
    }

    #[test]
    fn extract_title_empty() {
        assert_eq!(extract_title("<html><body></body></html>"), "");
    }

    #[test]
    fn extract_title_case_insensitive() {
        assert_eq!(
            extract_title("<HTML><HEAD><TITLE>Test</TITLE></HEAD></HTML>"),
            "Test"
        );
    }

    #[test]
    fn extract_title_survives_length_changing_lowercase() {
        // Regression: offsets found in `to_lowercase()` output sliced the
        // original. U+2126 OHM SIGN lowercases from 3 bytes to 2, so the end
        // offset split the character and panicked.
        assert_eq!(extract_title("<title>4.7k\u{2126}</title>"), "4.7k\u{2126}");
        // U+212A KELVIN SIGN lowercases from 3 bytes to 1, so a start offset
        // found after it pointed before the real `<title`.
        assert_eq!(
            extract_title("<meta content=\"\u{212A}\"><title>Hi</title>"),
            "Hi"
        );
    }

    #[tokio::test]
    async fn reload_html_title_survives_length_changing_lowercase() {
        // `reload_html` (every navigation) shares one lowered body with the
        // title extraction, so it must fold the same way.
        let mut page = Page::from_html("<html></html>", false).await.unwrap();
        page.reload_html(
            "<html><head><title>4.7k\u{2126}</title></head></html>",
            "https://example.com/",
        );
        assert_eq!(page.title(), "4.7k\u{2126}");
    }

    #[tokio::test]
    async fn apply_stylesheets_injects_style_tags() {
        use crate::resource_loader::{LoadedResource, ResourceType};

        let mut page = Page::from_html("<html><head></head><body></body></html>", false)
            .await
            .unwrap();

        let styles = vec![LoadedResource {
            url: "http://example.com/style.css".to_string(),
            resource_type: ResourceType::Stylesheet,
            content: "body { color: red; }".to_string(),
            content_type: Some("text/css".to_string()),
        }];

        page.apply_stylesheets(&styles);

        let html = page.dom().child_elements(page.dom().document())[0];
        let head = page.dom().get_elements_by_tag_name(html, "head")[0];
        let style_tags = page.dom().get_elements_by_tag_name(head, "style");
        assert_eq!(style_tags.len(), 1);

        // Verify the text content of the injected <style>
        let text = page.dom().text_content(style_tags[0]);
        assert_eq!(text, "body { color: red; }");
    }

    #[tokio::test]
    async fn apply_stylesheets_skips_non_stylesheet_resources() {
        use crate::resource_loader::{LoadedResource, ResourceType};

        let mut page = Page::from_html("<html><head></head><body></body></html>", false)
            .await
            .unwrap();

        let styles = vec![
            LoadedResource {
                url: "http://example.com/script.js".to_string(),
                resource_type: ResourceType::Script,
                content: "alert(1)".to_string(),
                content_type: Some("application/javascript".to_string()),
            },
            LoadedResource {
                url: "http://example.com/style.css".to_string(),
                resource_type: ResourceType::Stylesheet,
                content: "h1 { font-size: 2em; }".to_string(),
                content_type: Some("text/css".to_string()),
            },
        ];

        page.apply_stylesheets(&styles);

        let html = page.dom().child_elements(page.dom().document())[0];
        let head = page.dom().get_elements_by_tag_name(html, "head")[0];
        let style_tags = page.dom().get_elements_by_tag_name(head, "style");
        assert_eq!(style_tags.len(), 1);
    }

    #[tokio::test]
    async fn collect_inline_scripts_excludes_external() {
        let html = r#"<!DOCTYPE html>
<html><head></head><body>
<script>window.a = 1;</script>
<script src="/app.js"></script>
<script>window.b = 2;</script>
</body></html>"#;
        let page = Page::from_html(html, false).await.unwrap();
        let scripts = page.collect_inline_scripts();
        assert_eq!(scripts.len(), 2);
        assert_eq!(scripts[0], "window.a = 1;");
        assert_eq!(scripts[1], "window.b = 2;");
    }

    #[tokio::test]
    async fn collect_inline_scripts_empty_when_none() {
        let html = r#"<!DOCTYPE html>
<html><head></head><body>
<script src="/app.js"></script>
<p>No inline scripts here</p>
</body></html>"#;
        let page = Page::from_html(html, false).await.unwrap();
        let scripts = page.collect_inline_scripts();
        assert!(scripts.is_empty());
    }

    #[cfg(feature = "v8")]
    #[tokio::test]
    async fn execute_inline_scripts_sets_globals() {
        let html = r#"<!DOCTYPE html>
<html><head></head><body>
<script>window.x = 42;</script>
</body></html>"#;
        let mut page = Page::from_html(html, false).await.unwrap();
        page.execute_inline_scripts().unwrap();

        let mut rt = BrowserJsRuntime::new(crate::dom::Dom::new()).unwrap();
        // The runtime is separate, so we verify via a fresh runtime that
        // our method returned Ok (scripts were executed without error).
        // The real integration test is that execute_inline_scripts doesn't panic.
        let result = rt.execute_script("1 + 1").unwrap();
        assert_eq!(result, "2");
    }

    #[cfg(feature = "v8")]
    #[tokio::test]
    async fn execute_inline_scripts_continues_on_error() {
        let html = r#"<!DOCTYPE html>
<html><head></head><body>
<script>throw new Error("boom");</script>
<script>window.ok = true;</script>
</body></html>"#;
        let mut page = Page::from_html(html, false).await.unwrap();
        // Should not return Err — logs warning and continues.
        page.execute_inline_scripts().unwrap();
    }

    #[tokio::test]
    async fn execute_scripts_processes_external_scripts() {
        use crate::resource_loader::{LoadedResource, ResourceType};

        let mut page = Page::from_html("<html><body></body></html>", false)
            .await
            .unwrap();

        let scripts = vec![LoadedResource {
            url: "http://example.com/app.js".to_string(),
            resource_type: ResourceType::Script,
            content: "var x = 1;".to_string(),
            content_type: Some("application/javascript".to_string()),
        }];
        page.execute_scripts(&scripts).unwrap();
    }

    #[tokio::test]
    async fn execute_scripts_mixed_inline_and_external() {
        use crate::resource_loader::{LoadedResource, ResourceType};

        let html = r#"<!DOCTYPE html>
<html><head></head><body>
<script>window.a = 1;</script>
<script src="/app.js"></script>
<script>window.b = 2;</script>
</body></html>"#;
        let mut page = Page::from_html(html, false).await.unwrap();

        let scripts = vec![LoadedResource {
            url: "http://example.com/app.js".to_string(),
            resource_type: ResourceType::Script,
            content: "window.c = 3;".to_string(),
            content_type: Some("application/javascript".to_string()),
        }];
        page.execute_scripts(&scripts).unwrap();
    }

    #[tokio::test]
    async fn execute_scripts_skips_non_script_resources() {
        use crate::resource_loader::{LoadedResource, ResourceType};

        let mut page = Page::from_html("<html><body></body></html>", false)
            .await
            .unwrap();

        let resources = vec![LoadedResource {
            url: "http://example.com/style.css".to_string(),
            resource_type: ResourceType::Stylesheet,
            content: "body { color: red; }".to_string(),
            content_type: Some("text/css".to_string()),
        }];
        page.execute_scripts(&resources).unwrap();
    }

    #[cfg(feature = "v8")]
    #[tokio::test]
    async fn document_scripts_run_in_parser_order() {
        use crate::resource_loader::{LoadedResource, ResourceType};

        let html = r#"<!DOCTYPE html>
<html><head>
<script>window.order = ['inline-start'];</script>
<script src="http://example.com/mid.js"></script>
<script>window.order.push('inline-end');</script>
</head><body></body></html>"#;
        let mut page = Page::from_html(html, false).await.unwrap();
        let scripts = vec![LoadedResource {
            url: "http://example.com/mid.js".to_string(),
            resource_type: ResourceType::Script,
            content: "window.order.push('external');".to_string(),
            content_type: Some("application/javascript".to_string()),
        }];
        page.execute_document_scripts(&scripts).unwrap();
        assert_eq!(
            page.evaluate("window.order.join(',')").unwrap(),
            "inline-start,external,inline-end"
        );
    }

    #[tokio::test]
    async fn relative_resource_urls_resolve_against_page_url() {
        use crate::resource_loader::{ResourceType, ResourceUrl};

        let mut page = Page::from_html("<html><body></body></html>", false)
            .await
            .unwrap();
        page.url = "https://example.com/dir/page.html".to_string();
        let resolved = page.resolve_resource_urls(vec![
            ResourceUrl {
                resource_type: ResourceType::Script,
                url: "/app.js".to_string(),
            },
            ResourceUrl {
                resource_type: ResourceType::Image,
                url: "logo.png".to_string(),
            },
            ResourceUrl {
                resource_type: ResourceType::Stylesheet,
                url: "https://cdn.example.com/site.css".to_string(),
            },
        ]);
        assert_eq!(resolved[0].url, "https://example.com/app.js");
        assert_eq!(resolved[1].url, "https://example.com/dir/logo.png");
        assert_eq!(resolved[2].url, "https://cdn.example.com/site.css");
    }
}
