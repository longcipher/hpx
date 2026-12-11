//! Browser page abstraction with challenge-aware navigation.

use std::{collections::HashSet, sync::Arc, time::Duration};

#[cfg(feature = "v8")]
use crate::js_runtime::runtime::BrowserJsRuntime;
use crate::{
    challenge::{ChallengeVerdict, EngineClass, engine_classify, engine_classify_lower},
    dom::{Dom, NodeId},
    net::{
        HttpClient, NetConfig, SharedNetConfig, SharedSession,
        csp::{Directive, PolicySet},
    },
    resource_loader::ResourceType,
    stealth::StealthProfile,
};

mod content;
mod interaction;
mod js;
mod navigation;
mod render;
mod resources;

/// Default navigation budget.
const DEFAULT_NAV_BUDGET: Duration = Duration::from_secs(15);
/// Maximum total bytes kept in a page's network log.
///
/// The log backs CDP `Network.getResponseBody`; older bodies are dropped before
/// newer ones so a page with many large subresources stays bounded.
const MAX_NETWORK_LOG_BYTES: usize = 64 * 1024 * 1024;
/// Default max iterations for challenge retry loops.
const DEFAULT_MAX_ITERATIONS: u8 = 3;
/// Default budget for draining the JS event loop after scripts run.
const DEFAULT_JS_EVENT_LOOP_TIMEOUT: Duration = Duration::from_secs(1);
/// Default wall-clock budget for one synchronous page script.
const DEFAULT_SCRIPT_TIMEOUT: Duration = Duration::from_secs(10);

/// Intercepted response payload used by the V8 iframe loader without `cdp`.
#[cfg(all(not(feature = "cdp"), feature = "v8"))]
type FulfilledResponse = Option<(u16, Vec<(String, String)>, Vec<u8>)>;

/// Common interface for browser page types.
///
/// Deprecated: this trait has no remaining consumers and will be removed in
/// `hpx-browser` 3.0.
#[deprecated(
    since = "2.6.1",
    note = "PageLike is unused and will be removed in hpx-browser 3.0"
)]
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
    /// Wire-level emulation derived from `profile` (TLS/H2 + ordered headers).
    emulation: Option<hpx::Emulation>,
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
    /// Subresource requests observed while loading the current document.
    network_log: Vec<crate::resource_loader::NetworkResource>,
    /// Scripts injected by `Page.addScriptToEvaluateOnNewDocument`.
    init_scripts: Vec<String>,
    /// Whether `init_scripts` have run for the current document.
    init_scripts_ran: bool,
    /// Shared cookie / Client Hints / H1-memory session for every request this
    /// page makes. Keeping one session per page is what makes cookies survive
    /// navigations and lets CDP read/write them.
    session: Arc<SharedSession>,
    /// Cached transport for this page.
    ///
    /// Rebuilding `hpx::Client` per navigation creates a new connection pool
    /// and throws away keep-alive connections. The cache is invalidated when
    /// proxy / SSRF / emulation / default-header settings change.
    client: Option<HttpClient>,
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
            .finish_non_exhaustive()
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
            emulation: None,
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
            network_log: Vec::new(),
            init_scripts: Vec::new(),
            init_scripts_ran: false,
            session: Arc::new(SharedSession::new()),
            client: None,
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

#[expect(deprecated, reason = "compatibility impl until hpx-browser 3.0")]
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

impl Page {
    /// Create a page from raw HTML (no network).
    #[expect(
        clippy::unused_async_trait_impl,
        reason = "public API is async so callers can await uniformly"
    )]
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
            emulation: None,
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
            network_log: Vec::new(),
            init_scripts: Vec::new(),
            init_scripts_ran: false,
            session: Arc::new(SharedSession::new()),
            client: None,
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
    #[expect(
        clippy::unused_async_trait_impl,
        reason = "public API is async so callers can await uniformly"
    )]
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
            emulation: None,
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
            network_log: Vec::new(),
            init_scripts: Vec::new(),
            init_scripts_ran: false,
            session: Arc::new(SharedSession::new()),
            client: None,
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
            page.emulation = profile.http_emulation();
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
                    rt.set_base_url(url::Url::parse(url).ok());
                }
            } else {
                let rt_dom = crate::html_parser::parse_html(html);
                match BrowserJsRuntime::with_net_config_and_session(
                    rt_dom,
                    url::Url::parse(&self.url).ok(),
                    Arc::clone(&self.net_config),
                    Arc::clone(&self.session),
                ) {
                    Ok(rt) => self.js_runtime = Some(rt),
                    Err(e) => tracing::error!("BrowserJsRuntime init failed in reload_html: {e}"),
                }
            }
        }
        #[cfg(feature = "v8")]
        {
            if let Ok(client) = self.make_client()
                && let Some(rt) = self.js_runtime.as_mut()
            {
                rt.set_fetch_client(client);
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
                .map_or_default(|a| a.value.as_str());
            if !http_equiv.eq_ignore_ascii_case("content-security-policy") {
                continue;
            }
            let content = elem
                .attrs
                .iter()
                .find(|a| a.name.local.eq_ignore_ascii_case("content"))
                .map_or_default(|a| a.value.as_str());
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
    #[expect(
        clippy::needless_pass_by_ref_mut,
        clippy::unused_self,
        reason = "signature must match the V8 implementation"
    )]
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
        self.client = None;
        self.net_config.store(Arc::new(NetConfig {
            proxy,
            allow_private_network: self.net_config.load().allow_private_network,
        }));
        // The JS runtime owns a separate HttpClient; rebuild it so fetch()
        // observes the new proxy without waiting for the next navigation.
        #[cfg(feature = "v8")]
        self.refresh_fetch_client();
    }

    /// Allow navigations to private/special-use addresses (loopback, RFC1918).
    ///
    /// Disabled by default so attacker-controlled HTML cannot reach internal
    /// services. CLI/tests opt in explicitly.
    pub fn set_allow_private_network(&mut self, allow: bool) {
        self.client = None;
        self.net_config.store(Arc::new(NetConfig {
            proxy: self.net_config.load().proxy.clone(),
            allow_private_network: allow,
        }));
        // The JS runtime owns a separate HttpClient; rebuild it so fetch()
        // observes the new policy without waiting for the next reload.
        #[cfg(feature = "v8")]
        self.refresh_fetch_client();
    }

    /// Shared network policy handle for this page.
    ///
    /// Pass this to the JS runtime ([`crate::js_runtime::BrowserJsRuntime::
    /// with_net_config`]) so JS `fetch()` obeys the same proxy as navigations.
    pub fn net_config(&self) -> &SharedNetConfig {
        &self.net_config
    }

    /// Build (or reuse) a [`HttpClient`] honoring this page's network policy.
    ///
    /// Reusing the client keeps the connection pool and TLS session cache
    /// alive across navigations, subresource loads and iframes. The cache is
    /// cleared by the setters that change the client's identity.
    fn make_client(&mut self) -> Result<HttpClient, PageError> {
        if let Some(client) = &self.client {
            return Ok(client.clone());
        }
        let config = self.net_config.load();
        let mut client = HttpClient::with_session_proxy_and_emulation(
            Arc::clone(&self.session),
            hpx::BrowserProfile::Chrome,
            config.proxy.clone(),
            self.emulation.clone(),
        )
        .map_err(PageError::Net)?;
        client.set_allow_private_network(config.allow_private_network);
        let mut headers = self.extra_headers.clone();
        if let Some(user_agent) = &self.user_agent_override {
            headers.push(("user-agent".to_string(), user_agent.clone()));
        }
        client.set_default_headers(headers);
        self.client = Some(client.clone());
        Ok(client)
    }

    /// Rebuild the V8 runtime's fetch client after a client-identity change.
    ///
    /// The runtime owns a separate `HttpClient`; `ensure_js_runtime` only
    /// installs one when the runtime is created. Setters that change headers,
    /// user agent, proxy, private-network policy, or emulation must refresh it
    /// so JS `fetch()` observes the same policy as navigations.
    #[cfg(feature = "v8")]
    fn refresh_fetch_client(&mut self) {
        if self.js_runtime.is_none() {
            return;
        }
        if let Ok(client) = self.make_client()
            && let Some(rt) = self.js_runtime.as_mut()
        {
            rt.set_fetch_client(client);
        }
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
    let (tag, rest) = match sel.find(['#', '.']) {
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
                crate::dom::DomElement::new(dom, id).is_some_and(|e| e.has_class(class_val))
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
mod tests;
