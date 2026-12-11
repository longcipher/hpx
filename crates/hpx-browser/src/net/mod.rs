//! Stealth HTTP client with cookie management, Accept-CH tracking, and
//! redirect following.
//!
//! Wraps `hpx::Client` as the underlying HTTP/1.1 + HTTP/2 transport with
//! BoringSSL TLS and browser-profile emulation. Higher-level browser
//! session concerns (cookies, Client Hints, H1-only host memory) live here.

pub mod blocklist;
pub mod cookies;
pub mod csp;
pub mod headers;
pub mod robots;
pub mod ssrf;

use std::{collections::HashMap, sync::Arc};

use arc_swap::ArcSwap;
pub use cookies::CookieJar;
use futures_util::StreamExt as _;
use hpx::dns::{Addrs, Name, Resolve, Resolving};
use tokio::sync::Mutex;

/// Hard cap for one browser response body.
///
/// A hostile page must not be able to make the process allocate an unbounded
/// `Vec` by pointing at a multi-gigabyte resource. 64 MiB covers normal HTML,
/// scripts, styles and most images; larger media is rejected and reported as a
/// network error instead of exhausting memory.
const MAX_RESPONSE_BODY_BYTES: usize = 64 * 1024 * 1024;
use url::Url;

/// DNS resolver that drops forbidden addresses before the connector sees
/// them.
///
/// The per-request [`is_forbidden_resolved`](ssrf::is_forbidden_resolved)
/// check produces a friendly `NetError::Ssrf`, but resolving there and then
/// resolving again inside the connector leaves a DNS-rebinding window. This
/// resolver closes it: the connector connects to exactly the addresses that
/// passed the filter.
#[derive(Clone)]
struct SsrfResolver {
    allow_private_network: Arc<std::sync::atomic::AtomicBool>,
}

impl Resolve for SsrfResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name
            .as_str()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        let allow = self
            .allow_private_network
            .load(std::sync::atomic::Ordering::Relaxed);

        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)?;

            let mut safe = Vec::new();
            for addr in addrs {
                if allow || !ssrf::is_forbidden_ip(&addr.ip()) {
                    safe.push(addr);
                }
            }
            if safe.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "SSRF: host resolves only to forbidden addresses",
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            Ok(Box::new(safe.into_iter()) as Addrs)
        })
    }
}

/// Fetch `credentials` mode for JS-originated requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    all(not(feature = "v8"), not(test)),
    expect(
        dead_code,
        reason = "only the V8 fetch extension constructs Omit/SameOrigin; the native request path always uses Include"
    )
)]
pub(crate) enum CredentialsMode {
    /// Never send cookies.
    Omit,
    /// Send cookies only when the target shares the page's origin.
    SameOrigin,
    /// Always send cookies.
    Include,
}

#[cfg_attr(
    all(not(feature = "v8"), not(test)),
    expect(
        dead_code,
        reason = "only the V8 fetch extension parses a Fetch credentials mode"
    )
)]
impl CredentialsMode {
    pub(crate) fn parse(value: &str) -> Self {
        match value {
            "omit" => Self::Omit,
            "include" => Self::Include,
            _ => Self::SameOrigin,
        }
    }

    fn allows(self, page_origin: Option<&Url>, target: &Url) -> bool {
        match self {
            Self::Omit => false,
            Self::Include => true,
            Self::SameOrigin => page_origin.is_some_and(|page| page.origin() == target.origin()),
        }
    }
}

// ---------------------------------------------------------------------------
// Error
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// RedirectPolicy — controls automatic redirect following behaviour.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedirectPolicy {
    Follow(u8),
    Manual,
}

impl RedirectPolicy {
    #[inline]
    pub const fn max_redirects(self) -> u8 {
        match self {
            Self::Follow(n) => n,
            Self::Manual => 0,
        }
    }
}

// ---------------------------------------------------------------------------
// Error
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum NetError {
    #[error("HTTP error: {0}")]
    Http(String),

    #[error("URL parse error: {0}")]
    Url(#[from] url::ParseError),

    #[error("Request failed: {0}")]
    Request(String),

    #[error("hpx client error: {0}")]
    Client(#[from] hpx::Error),

    #[error("SSRF protection: request to {0} is forbidden (use --allow-private-network to bypass)")]
    Ssrf(String),
}

// ---------------------------------------------------------------------------
// TimingStats
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct TimingStats {
    pub dns_start_ms: f64,
    pub dns_end_ms: f64,
    pub connect_start_ms: f64,
    pub connect_end_ms: f64,
    pub tls_start_ms: f64,
    pub tls_end_ms: f64,
    pub request_start_ms: f64,
    pub response_start_ms: f64,
    pub response_end_ms: f64,
}

// ---------------------------------------------------------------------------
// Response
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct Response {
    pub status: u16,
    pub status_text: String,
    pub headers: HashMap<String, String>,
    /// All Set-Cookie header values, preserved separately because HTTP
    /// responses can contain multiple Set-Cookie headers.
    pub set_cookies: Vec<String>,
    pub body: Vec<u8>,
    pub url: String,
    /// Whether this response taught the client Accept-CH for the first time.
    pub accept_ch_upgrade: bool,
    pub timings: TimingStats,
}

/// Extract the `charset` parameter from a Content-Type value.
fn charset_from_content_type(value: &str) -> Option<&str> {
    value.split(';').find_map(|part| {
        let (name, value) = part.trim().split_once('=')?;
        name.trim()
            .eq_ignore_ascii_case("charset")
            .then(|| value.trim().trim_matches('"'))
    })
}

/// Sniff a `charset` declaration from the first few KiB of an HTML document.
fn sniff_meta_charset(body: &[u8]) -> Option<String> {
    let head = &body[..body.len().min(4096)];
    let text = String::from_utf8_lossy(head);
    let lower = text.to_ascii_lowercase();
    let index = lower.find("charset")?;
    let rest = text.get(index + "charset".len()..)?;
    let rest =
        rest.trim_start_matches(|c: char| c == '=' || c == '"' || c == '\'' || c.is_whitespace());
    let end = rest
        .find(|c: char| c == ';' || c == '"' || c == '\'' || c.is_whitespace())
        .unwrap_or(rest.len());
    let label = &rest[..end];
    (!label.is_empty()).then(|| label.to_string())
}

/// Decode a response body using the HTTP charset, an HTML meta declaration,
/// or UTF-8 as the final fallback.
pub(crate) fn decode_body(body: &[u8], content_type: Option<&str>) -> String {
    let label = content_type
        .and_then(charset_from_content_type)
        .map(str::to_string)
        .or_else(|| sniff_meta_charset(body))
        .unwrap_or_else(|| "utf-8".to_string());
    let encoding = encoding_rs::Encoding::for_label(label.as_bytes()).unwrap_or(encoding_rs::UTF_8);
    encoding.decode(body).0.into_owned()
}

impl Response {
    pub fn text(&self) -> String {
        decode_body(
            &self.body,
            self.headers.get("content-type").map(String::as_str),
        )
    }

    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

// ---------------------------------------------------------------------------
// SharedSession — process-wide cookie jar + Accept-CH origins
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct SharedSession {
    pub cookies: Arc<Mutex<CookieJar>>,
    pub accept_ch: scc::HashSet<String>,
    pub h1_only_hosts: scc::HashSet<String>,
}

impl SharedSession {
    pub fn new() -> Self {
        Self {
            cookies: Arc::new(Mutex::new(CookieJar::new())),
            accept_ch: scc::HashSet::new(),
            h1_only_hosts: scc::HashSet::new(),
        }
    }
}

impl Default for SharedSession {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// NetConfig — shared, swappable page network policy (proxy + SSRF opt-out)
// ---------------------------------------------------------------------------

/// Network policy shared by every request a page makes: navigations,
/// subresource loads, and JS `fetch()`.
///
/// Held behind an [`ArcSwap`] so the page can retarget its proxy at runtime
/// (`Page::set_proxy`, `StealthProfile::proxy`) without rebuilding the page or
/// leaking in-flight requests to the old policy.
#[derive(Debug, Clone, Default)]
pub struct NetConfig {
    /// Outbound proxy for every request. `None` means direct connection.
    pub proxy: Option<hpx::Proxy>,
    /// Allow requests to private/special-use addresses (loopback, RFC1918).
    /// Disabled by default so attacker-controlled HTML cannot reach internal
    /// services.
    pub allow_private_network: bool,
}

/// Handle to a [`NetConfig`] that can be swapped atomically at runtime.
pub type SharedNetConfig = Arc<ArcSwap<NetConfig>>;

impl NetConfig {
    /// Create a shared handle initialized with the default (direct, guarded)
    /// policy.
    #[must_use]
    pub fn shared() -> SharedNetConfig {
        Arc::new(ArcSwap::from_pointee(Self::default()))
    }
}

// ---------------------------------------------------------------------------
// HttpClient
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct HttpClient {
    inner: hpx::Client,
    session: Arc<SharedSession>,
    cookies: Arc<Mutex<CookieJar>>,
    accept_ch_origins: scc::HashSet<String>,
    #[expect(
        dead_code,
        reason = "reserved for H1-only host routing; kept in the shared session for that feature"
    )]
    h1_only_hosts: scc::HashSet<String>,
    browser_profile: hpx::BrowserProfile,
    allow_private_network: bool,
    /// Shared with the DNS resolver installed on `inner`; flipping it changes
    /// which addresses subsequent resolutions may return.
    ssrf_policy: Arc<std::sync::atomic::AtomicBool>,
    default_headers: Vec<(String, String)>,
    /// Wire-level emulation (TLS, HTTP/2 SETTINGS, ordered headers) applied to
    /// every client built for this page.
    emulation: Option<hpx::Emulation>,
}

impl HttpClient {
    /// Create a new client with an isolated session and the given browser profile.
    pub fn new(browser_profile: hpx::BrowserProfile) -> Result<Self, NetError> {
        Self::with_proxy(browser_profile, None)
    }

    /// Create a client that routes traffic through `proxy` when set.
    pub fn with_proxy(
        browser_profile: hpx::BrowserProfile,
        proxy: Option<hpx::Proxy>,
    ) -> Result<Self, NetError> {
        let session = SharedSession::new();
        Self::with_session_and_proxy(Arc::new(session), browser_profile, proxy)
    }

    /// Create a client from a shared [`NetConfig`].
    ///
    /// Always uses the Chrome browser profile (per-profile routing happens via
    /// `tls_impersonate`); the proxy and SSRF opt-out come from `config`. The
    /// config is snapshotted at call time — rebuild the client to pick up a
    /// later swap.
    pub fn from_net_config(config: &NetConfig) -> Result<Self, NetError> {
        Self::with_proxy(hpx::BrowserProfile::Chrome, config.proxy.clone())
            .map(|c| c.allow_private_network(config.allow_private_network))
    }

    /// Rebuild the transport for `config` while preserving this client's
    /// cookie/Client-Hints session.
    pub fn with_config(&self, config: &NetConfig) -> Result<Self, NetError> {
        Self::with_session_proxy_and_emulation(
            Arc::clone(&self.session),
            self.browser_profile,
            config.proxy.clone(),
            self.emulation.clone(),
        )
        .map(|mut client| {
            client.default_headers.clone_from(&self.default_headers);
            client.allow_private_network(config.allow_private_network)
        })
    }

    /// Build a client that participates in a provided shared session.
    pub fn with_session(
        session: Arc<SharedSession>,
        browser_profile: hpx::BrowserProfile,
    ) -> Result<Self, NetError> {
        Self::with_session_and_proxy(session, browser_profile, None)
    }

    /// Build a client on a shared session, optionally routed through `proxy`.
    pub fn with_session_and_proxy(
        session: Arc<SharedSession>,
        browser_profile: hpx::BrowserProfile,
        proxy: Option<hpx::Proxy>,
    ) -> Result<Self, NetError> {
        Self::with_session_proxy_and_emulation(session, browser_profile, proxy, None)
    }

    /// Create a client from a shared session with an optional wire-level
    /// emulation (TLS/JA3, HTTP/2 SETTINGS, ordered headers).
    pub fn with_session_proxy_and_emulation(
        session: Arc<SharedSession>,
        browser_profile: hpx::BrowserProfile,
        proxy: Option<hpx::Proxy>,
        emulation: Option<hpx::Emulation>,
    ) -> Result<Self, NetError> {
        let mut builder = hpx::Client::builder();
        let ssrf_policy = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let has_proxy = proxy.is_some();
        // Pinning only applies when the destination is resolved locally. With
        // an HTTP proxy the proxy resolves the destination, so the resolver
        // would only see the proxy host (which may itself be a local address).
        if !has_proxy {
            builder = builder.dns_resolver(SsrfResolver {
                allow_private_network: Arc::clone(&ssrf_policy),
            });
        }
        if let Some(proxy) = proxy {
            builder = builder.proxy(proxy);
        }
        if let Some(emulation) = emulation.clone() {
            builder = builder.emulation(emulation);
        }
        let inner = builder
            .build()
            .map_err(|e| NetError::Http(format!("failed to build hpx client: {e}")))?;

        Ok(Self {
            inner,
            session: Arc::clone(&session),
            cookies: session.cookies.clone(),
            accept_ch_origins: session.accept_ch.clone(),
            h1_only_hosts: session.h1_only_hosts.clone(),
            browser_profile,
            allow_private_network: false,
            ssrf_policy,
            default_headers: Vec::new(),
            emulation,
        })
    }

    pub fn cookies(&self) -> Arc<Mutex<CookieJar>> {
        self.cookies.clone()
    }

    /// Update the private-network policy for subsequent requests.
    ///
    /// The DNS resolver installed on the underlying client shares this flag,
    /// so the change also affects the addresses the connector may use.
    pub fn set_allow_private_network(&mut self, allow: bool) {
        self.allow_private_network = allow;
        self.ssrf_policy
            .store(allow, std::sync::atomic::Ordering::Relaxed);
    }

    /// Set headers attached to every request from this client.
    pub fn set_default_headers(&mut self, headers: Vec<(String, String)>) {
        self.default_headers = headers;
    }

    pub fn browser_profile(&self) -> &hpx::BrowserProfile {
        &self.browser_profile
    }

    /// Allow requests to private/internal IP addresses (disabled by default).
    pub fn allow_private_network(mut self, allow: bool) -> Self {
        self.set_allow_private_network(allow);
        self
    }

    /// Whether `host` has previously sent `Accept-CH`.
    pub fn has_accept_ch(&self, host: &str) -> bool {
        self.accept_ch_origins.contains_sync(host)
    }

    /// Learn Accept-CH from response headers. Returns `true` if this is a
    /// new origin that just opted in.
    fn learn_accept_ch(&self, host: &str, headers: &HashMap<String, String>) -> bool {
        let has_ch = headers.keys().any(|k| {
            let k = k.to_ascii_lowercase();
            k == "accept-ch" || k == "critical-ch"
        });
        if has_ch {
            return self.accept_ch_origins.insert_sync(host.to_string()).is_ok();
        }
        false
    }

    /// Snapshot all cookies for a URL.
    pub async fn cookies_for_url(&self, url: &Url) -> Option<String> {
        let jar = self.cookies.lock().await;
        jar.cookies_for(url)
    }

    /// Inject cookies from external sources (e.g., JS `document.cookie`).
    pub async fn inject_cookies(&self, url: &Url, cookies: &[String]) {
        let mut jar = self.cookies.lock().await;
        jar.set_cookies(url, cookies);
    }

    /// Set a single cookie from a raw Set-Cookie-style string.
    pub async fn set_cookie_str(&self, url: &Url, raw: &str) {
        let mut jar = self.cookies.lock().await;
        jar.set_cookies(url, &[raw.to_string()]);
    }

    /// Drop all cookies matching `target_domain`.
    pub async fn clear_cookies_for_domain(&self, target_domain: &str) {
        let mut jar = self.cookies.lock().await;
        jar.clear_for_domain(target_domain);
    }

    // ----- Request methods -----

    /// Perform a GET request.
    #[deprecated(since = "2.6.1", note = "Use HttpClient::request() instead")]
    pub async fn get(&self, url: &str) -> Result<Response, NetError> {
        self.request("GET", url, None, &[], RedirectPolicy::Manual)
            .await
    }

    /// GET with extra headers.
    #[deprecated(since = "2.6.1", note = "Use HttpClient::request() instead")]
    pub async fn get_with_headers(
        &self,
        url: &str,
        extra_headers: &[(String, String)],
    ) -> Result<Response, NetError> {
        self.request("GET", url, None, extra_headers, RedirectPolicy::Manual)
            .await
    }

    /// Fetch-API-style GET with `accept: */*` semantics.
    #[deprecated(
        since = "2.6.1",
        note = "Use HttpClient::request() with explicit headers instead"
    )]
    pub async fn fetch_get(
        &self,
        url: &str,
        extra_headers: &[(String, String)],
        _origin: Option<&str>,
    ) -> Result<Response, NetError> {
        let mut headers = extra_headers.to_vec();
        headers.push(("accept".to_string(), "*/*".to_string()));
        headers.push(("sec-fetch-mode".to_string(), "cors".to_string()));
        headers.push(("sec-fetch-dest".to_string(), "empty".to_string()));
        headers.push(("sec-fetch-site".to_string(), "same-origin".to_string()));

        self.request("GET", url, None, &headers, RedirectPolicy::Manual)
            .await
    }

    /// Fetch-API-style POST with raw bytes.
    #[deprecated(
        since = "2.6.1",
        note = "Use HttpClient::request() with explicit headers instead"
    )]
    pub async fn fetch_post_bytes(
        &self,
        url: &str,
        body: &[u8],
        extra_headers: &[(String, String)],
        _origin: Option<&str>,
    ) -> Result<Response, NetError> {
        let mut headers = extra_headers.to_vec();
        headers.push(("accept".to_string(), "*/*".to_string()));
        headers.push(("sec-fetch-mode".to_string(), "cors".to_string()));
        headers.push(("sec-fetch-dest".to_string(), "empty".to_string()));
        headers.push(("sec-fetch-site".to_string(), "same-origin".to_string()));

        self.request("POST", url, Some(body), &headers, RedirectPolicy::Manual)
            .await
    }

    /// Perform a POST request with a string body.
    #[deprecated(since = "2.6.1", note = "Use HttpClient::request() instead")]
    pub async fn post(&self, url: &str, body: &str) -> Result<Response, NetError> {
        self.request(
            "POST",
            url,
            Some(body.as_bytes()),
            &[],
            RedirectPolicy::Manual,
        )
        .await
    }

    /// POST with extra headers.
    #[deprecated(since = "2.6.1", note = "Use HttpClient::request() instead")]
    pub async fn post_with_headers(
        &self,
        url: &str,
        body: &str,
        extra_headers: &[(String, String)],
    ) -> Result<Response, NetError> {
        self.request(
            "POST",
            url,
            Some(body.as_bytes()),
            extra_headers,
            RedirectPolicy::Manual,
        )
        .await
    }

    /// POST with raw bytes and extra headers.
    #[deprecated(since = "2.6.1", note = "Use HttpClient::request() instead")]
    pub async fn post_bytes_with_headers(
        &self,
        url: &str,
        body: &[u8],
        extra_headers: &[(String, String)],
    ) -> Result<Response, NetError> {
        self.request(
            "POST",
            url,
            Some(body),
            extra_headers,
            RedirectPolicy::Manual,
        )
        .await
    }

    /// GET with explicit redirect following.
    #[deprecated(
        since = "2.6.1",
        note = "Use HttpClient::request() with RedirectPolicy::Follow(n) instead"
    )]
    pub async fn get_follow(&self, url: &str, max_redirects: u8) -> Result<Response, NetError> {
        self.request("GET", url, None, &[], RedirectPolicy::Follow(max_redirects))
            .await
    }

    /// GET with extra headers and redirect following.
    #[deprecated(
        since = "2.6.1",
        note = "Use HttpClient::request() with RedirectPolicy::Follow(n) instead"
    )]
    pub async fn get_follow_with_headers(
        &self,
        url: &str,
        extra_headers: &[(String, String)],
        max_redirects: u8,
    ) -> Result<Response, NetError> {
        self.request(
            "GET",
            url,
            None,
            extra_headers,
            RedirectPolicy::Follow(max_redirects),
        )
        .await
    }

    /// POST with redirect following. 307/308 preserve the body.
    #[deprecated(
        since = "2.6.1",
        note = "Use HttpClient::request() with RedirectPolicy::Follow(n) instead"
    )]
    pub async fn post_follow(
        &self,
        url: &str,
        body: &str,
        max_redirects: u8,
    ) -> Result<Response, NetError> {
        self.request(
            "POST",
            url,
            Some(body.as_bytes()),
            &[],
            RedirectPolicy::Follow(max_redirects),
        )
        .await
    }

    /// POST with raw bytes and redirect following.
    #[deprecated(
        since = "2.6.1",
        note = "Use HttpClient::request() with RedirectPolicy::Follow(n) instead"
    )]
    pub async fn post_bytes_follow(
        &self,
        url: &str,
        body: &[u8],
        extra_headers: &[(String, String)],
        max_redirects: u8,
    ) -> Result<Response, NetError> {
        self.request(
            "POST",
            url,
            Some(body),
            extra_headers,
            RedirectPolicy::Follow(max_redirects),
        )
        .await
    }

    /// Pre-establish a connection to a host. hpx handles connection pooling
    /// internally, so this is a lightweight GET that warms the pool.
    pub async fn preconnect(&self, url: &str) -> Result<(), NetError> {
        // ponytail: hpx manages its own pool; a HEAD is the cheapest way to
        // establish a connection. If hpx ever exposes a dedicated preconnect,
        // switch to that.
        let _ = self
            .inner
            .head(url)
            .emulation(self.browser_profile)
            .send()
            .await;
        Ok(())
    }

    /// Unified request dispatch — single entry point for all HTTP verbs.
    ///
    /// `method`: HTTP verb string (e.g. "GET", "POST"). `url`: target.
    /// `body`: optional request body. `extra_headers`: appended after cookies.
    /// `policy`: redirect following behaviour.
    pub async fn request(
        &self,
        method: &str,
        url: &str,
        body: Option<&[u8]>,
        extra_headers: &[(String, String)],
        policy: RedirectPolicy,
    ) -> Result<Response, NetError> {
        self.request_with_credentials(
            method,
            url,
            body,
            extra_headers,
            policy,
            CredentialsMode::Include,
            None,
        )
        .await
    }

    /// Like [`Self::request`], with a Fetch `credentials` mode and the page
    /// origin used by `same-origin`.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors `request` plus the Fetch credentials inputs"
    )]
    pub(crate) async fn request_with_credentials(
        &self,
        method: &str,
        url: &str,
        body: Option<&[u8]>,
        extra_headers: &[(String, String)],
        policy: RedirectPolicy,
        credentials: CredentialsMode,
        page_origin: Option<&Url>,
    ) -> Result<Response, NetError> {
        let mut current_url = url.to_string();
        let mut current_method = method.to_string();
        let mut current_body = body.map(<[u8]>::to_vec);
        let max_redirects = policy.max_redirects();
        let mut remaining = max_redirects;

        loop {
            let parsed_current = Url::parse(&current_url)?;
            let send_cookies = credentials.allows(page_origin, &parsed_current);
            let hpx_resp = self
                .execute_single_request(
                    &current_method,
                    &current_url,
                    current_body.as_deref(),
                    extra_headers,
                    send_cookies,
                )
                .await?;

            let resp = self
                .process_response(hpx_resp, &current_url, &parsed_current)
                .await?;

            if !matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
                return Ok(resp);
            }

            match policy {
                RedirectPolicy::Manual => return Ok(resp),
                RedirectPolicy::Follow(_) => {
                    let loc = resp.headers.get("location").ok_or_else(|| {
                        NetError::Request("redirect missing Location header".into())
                    })?;
                    let next_url = resolve_redirect(&current_url, loc)?;

                    // 301/302/303 on POST → switch to GET (no body)
                    if current_method == "POST" && matches!(resp.status, 301..=303) {
                        current_method = "GET".to_string();
                        current_body = None;
                    }

                    if remaining == 0 {
                        return Ok(resp);
                    }
                    remaining -= 1;
                    current_url = next_url;
                }
            }
        }
    }

    /// Execute a single non-redirecting request.
    async fn execute_single_request(
        &self,
        method: &str,
        url: &str,
        body: Option<&[u8]>,
        extra_headers: &[(String, String)],
        send_cookies: bool,
    ) -> Result<hpx::Response, NetError> {
        let parsed = Url::parse(url)?;

        // SSRF check — reject private/special-use IPs unless explicitly allowed.
        // Uses DNS resolution to prevent DNS rebinding attacks.
        if !self.allow_private_network
            && let Some(host) = parsed.host_str()
            && crate::net::ssrf::is_forbidden_resolved(host).await
        {
            return Err(NetError::Ssrf(host.to_string()));
        }

        let builder = match method {
            "GET" | "HEAD" => self.inner.get(url),
            "POST" => self.inner.post(url),
            "PUT" => self.inner.put(url),
            "PATCH" => self.inner.patch(url),
            "DELETE" => self.inner.delete(url),
            _ => {
                return Err(NetError::Request(format!(
                    "unsupported HTTP method: {method}"
                )));
            }
        };
        let builder = match &self.emulation {
            Some(emulation) => builder.emulation(emulation.clone()),
            None => builder.emulation(self.browser_profile),
        };

        let builder = self
            .inject_request_headers(builder, &parsed, extra_headers, send_cookies)
            .await;

        let builder = if let Some(b) = body {
            builder.body(b.to_vec())
        } else {
            builder
        };

        builder.send().await.map_err(|e| e.into())
    }

    // ----- Internal helpers -----

    /// Inject cookies and extra headers into a request builder.
    async fn inject_request_headers(
        &self,
        mut builder: hpx::RequestBuilder,
        parsed: &Url,
        extra_headers: &[(String, String)],
        send_cookies: bool,
    ) -> hpx::RequestBuilder {
        if send_cookies {
            let cookie_str = {
                let jar = self.cookies.lock().await;
                jar.cookies_for(parsed)
            };
            if let Some(cs) = cookie_str {
                builder = builder.header("cookie", cs);
            }
        }

        for (k, v) in self.default_headers.iter().chain(extra_headers) {
            // The jar is authoritative for cookies; ignoring caller-supplied
            // Cookie headers also keeps `credentials: omit` meaningful.
            if k.eq_ignore_ascii_case("host")
                || k.eq_ignore_ascii_case("connection")
                || k.eq_ignore_ascii_case("cookie")
            {
                continue;
            }
            builder = builder.header(k.as_str(), v.as_str());
        }

        builder
    }

    /// Convert an hpx Response into our Response type.
    async fn process_response(
        &self,
        hpx_resp: hpx::Response,
        url: &str,
        parsed: &Url,
    ) -> Result<Response, NetError> {
        let status = hpx_resp.status().as_u16();
        let status_text = hpx_resp
            .status()
            .canonical_reason()
            .unwrap_or("")
            .to_string();

        let mut headers = HashMap::new();
        let mut set_cookies = Vec::new();

        for (key, value) in hpx_resp.headers() {
            if let Ok(v) = value.to_str() {
                if key.as_str().eq_ignore_ascii_case("set-cookie") {
                    set_cookies.push(v.to_string());
                } else {
                    headers.insert(key.to_string(), v.to_string());
                }
            }
        }

        let mut body = Vec::new();
        let mut stream = Box::pin(hpx_resp.bytes_stream());
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| NetError::Http(format!("failed to read body: {e}")))?;
            if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BODY_BYTES {
                return Err(NetError::Http(format!(
                    "response body exceeds the {MAX_RESPONSE_BODY_BYTES}-byte browser limit"
                )));
            }
            body.extend_from_slice(&chunk);
        }

        // Learn Accept-CH
        let host = parsed.host_str().unwrap_or("");
        let upgrade = self.learn_accept_ch(host, &headers);

        // Store Set-Cookie
        if !set_cookies.is_empty() {
            let mut jar = self.cookies.lock().await;
            jar.set_cookies(parsed, &set_cookies);
        }

        Ok(Response {
            status,
            status_text,
            headers,
            set_cookies,
            body,
            url: url.to_string(),
            accept_ch_upgrade: upgrade,
            timings: TimingStats::default(),
        })
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Resolve a redirect Location header to an absolute URL.
fn resolve_redirect(current_url: &str, location: &str) -> Result<String, NetError> {
    let base = Url::parse(current_url).map_err(|e| NetError::Request(e.to_string()))?;
    let resolved = base.join(location).map_err(|e| {
        NetError::Request(format!(
            "redirect resolve: {e} (base={current_url}, loc={location})"
        ))
    })?;
    Ok(resolved.to_string())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[expect(deprecated, reason = "tests exercise deprecated header handling")]
mod tests {
    use super::*;

    #[test]
    fn decode_body_uses_the_content_type_charset() {
        let (encoded, _, _) = encoding_rs::WINDOWS_1252.encode("café");
        assert_eq!(
            decode_body(&encoded, Some("text/html; charset=windows-1252")),
            "café"
        );
    }

    #[test]
    fn decode_body_sniffs_a_meta_charset() {
        let (encoded, _, _) = encoding_rs::WINDOWS_1252
            .encode("<html><head><meta charset=\"windows-1252\"></head><body>café</body></html>");
        assert!(decode_body(&encoded, Some("text/html")).contains("café"));
    }

    #[test]
    fn client_creates_successfully() {
        let client = HttpClient::new(hpx::BrowserProfile::Chrome).expect("client");
        assert!(!client.allow_private_network);
        assert!(client.default_headers.is_empty());
    }

    #[test]
    fn with_session_creates_successfully() {
        let session = Arc::new(SharedSession::new());
        let client = HttpClient::with_session(Arc::clone(&session), hpx::BrowserProfile::Chrome)
            .expect("client");
        assert!(Arc::ptr_eq(&client.session, &session));
        assert!(Arc::ptr_eq(&client.cookies, &session.cookies));
    }

    #[test]
    fn shared_session_new_isolation() {
        let s1 = SharedSession::new();
        let s2 = SharedSession::new();
        assert!(!Arc::ptr_eq(&s1.cookies, &s2.cookies));
    }

    #[test]
    fn shared_session_default() {
        let s: SharedSession = Default::default();
        // Default-constructed session has empty cookie jar
        let rt = tokio::runtime::Runtime::new().unwrap();
        let cookies = rt.block_on(async { s.cookies.lock().await.cookie_count() });
        assert_eq!(cookies, 0);
    }

    #[test]
    fn redirect_resolve_handles_rfc3986_cases() {
        // Absolute
        assert_eq!(
            resolve_redirect("https://a.com/x", "https://b.com/y").unwrap(),
            "https://b.com/y"
        );
        // Root-relative
        assert_eq!(
            resolve_redirect("https://a.com/x/y", "/z").unwrap(),
            "https://a.com/z"
        );
        // Relative
        assert_eq!(
            resolve_redirect("https://a.com/x/y", "z.html").unwrap(),
            "https://a.com/x/z.html"
        );
        // Dot segments
        assert_eq!(
            resolve_redirect("https://a.com/x/y/", "../z.html").unwrap(),
            "https://a.com/x/z.html"
        );
        // Scheme-relative
        assert_eq!(
            resolve_redirect("https://a.com/x", "//b.com/y").unwrap(),
            "https://b.com/y"
        );
        // Query-only
        assert_eq!(
            resolve_redirect("https://a.com/x?old=1", "?new=2").unwrap(),
            "https://a.com/x?new=2"
        );
    }

    #[test]
    fn response_text_and_ok() {
        let resp = Response {
            status: 200,
            status_text: "OK".into(),
            headers: HashMap::new(),
            set_cookies: Vec::new(),
            body: b"Hello world".to_vec(),
            url: "https://example.com".into(),
            accept_ch_upgrade: false,
            timings: TimingStats::default(),
        };
        assert_eq!(resp.text(), "Hello world");
        assert!(resp.ok());
    }

    #[test]
    fn response_not_ok() {
        let resp = Response {
            status: 404,
            status_text: "Not Found".into(),
            headers: HashMap::new(),
            set_cookies: Vec::new(),
            body: vec![],
            url: "https://example.com/missing".into(),
            accept_ch_upgrade: false,
            timings: TimingStats::default(),
        };
        assert!(!resp.ok());
    }

    #[test]
    fn cookie_jar_set_and_get() {
        let mut jar = CookieJar::new();
        let url = Url::parse("https://example.com/path").unwrap();
        jar.set_cookies(&url, &["session=abc123; Path=/; Secure".to_string()]);
        assert_eq!(jar.cookie_count(), 1);
        let cookies = jar.cookies_for(&url);
        assert_eq!(cookies, Some("session=abc123".to_string()));
    }

    #[test]
    fn cookie_jar_domain_scope() {
        let mut jar = CookieJar::new();
        let url = Url::parse("https://sub.example.com").unwrap();
        jar.set_cookies(&url, &["token=xyz; Domain=example.com".to_string()]);
        // Parent domain cookie visible on subdomain
        assert_eq!(jar.cookie_count(), 1);
        let cookies = jar.cookies_for(&url);
        assert!(cookies.is_some());
        assert!(cookies.unwrap().contains("token=xyz"));
    }

    #[test]
    fn cookie_jar_cross_domain_reject() {
        let mut jar = CookieJar::new();
        let url = Url::parse("https://example.com").unwrap();
        jar.set_cookies(&url, &["evil=hack; Domain=evil.com".to_string()]);
        assert_eq!(jar.cookie_count(), 0);
    }

    #[test]
    fn cookie_jar_clear_for_domain() {
        let mut jar = CookieJar::new();
        let url = Url::parse("https://example.com").unwrap();
        jar.set_cookies(&url, &["a=1".to_string(), "b=2".to_string()]);
        assert_eq!(jar.cookie_count(), 2);
        jar.clear_for_domain("example.com");
        assert_eq!(jar.cookie_count(), 0);
    }

    #[test]
    fn accept_ch_starts_false_then_true() {
        let client = HttpClient::new(hpx::BrowserProfile::Chrome).unwrap();
        assert!(!client.has_accept_ch("example.com"));

        let mut headers = HashMap::new();
        headers.insert(
            "accept-ch".to_string(),
            "Sec-CH-UA-Full-Version-List".to_string(),
        );
        client.learn_accept_ch("example.com", &headers);

        assert!(client.has_accept_ch("example.com"));
        assert!(!client.has_accept_ch("other.com"));
    }

    #[test]
    fn accept_ch_case_insensitive() {
        let client = HttpClient::new(hpx::BrowserProfile::Chrome).unwrap();
        let mut headers = HashMap::new();
        headers.insert("Accept-CH".to_string(), "Sec-CH-UA-Arch".to_string());
        client.learn_accept_ch("site.example", &headers);
        assert!(client.has_accept_ch("site.example"));
    }

    #[test]
    fn response_without_accept_ch_does_not_upgrade() {
        let client = HttpClient::new(hpx::BrowserProfile::Chrome).unwrap();
        let mut headers = HashMap::new();
        headers.insert("content-type".to_string(), "text/html".to_string());
        client.learn_accept_ch("boring.example", &headers);
        assert!(!client.has_accept_ch("boring.example"));
    }

    use axum::{
        Router,
        http::{HeaderMap as AxumHeaders, Method, StatusCode, header},
        response::IntoResponse,
        routing::get,
    };

    async fn hello() -> impl IntoResponse {
        let mut headers = AxumHeaders::new();
        headers.insert("x-test", "hello-header".parse().expect("header"));
        (headers, "hello")
    }

    async fn echo(headers: AxumHeaders, body: String) -> String {
        let header = headers
            .get("x-test")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("-");
        let cookie = headers
            .get(header::COOKIE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("-");
        format!("{header}|{cookie}|{body}")
    }

    async fn method_echo(method: Method) -> String {
        method.as_str().to_string()
    }

    async fn set_cookie() -> impl IntoResponse {
        let mut headers = AxumHeaders::new();
        headers.append(header::SET_COOKIE, "a=1; Path=/".parse().expect("cookie"));
        headers.append(header::SET_COOKIE, "b=2; Path=/".parse().expect("cookie"));
        (headers, "cookies")
    }

    async fn accept_ch() -> impl IntoResponse {
        let mut headers = AxumHeaders::new();
        headers.insert("accept-ch", "Sec-CH-UA".parse().expect("header"));
        (headers, "ch")
    }

    async fn redirect_to_hello() -> impl IntoResponse {
        (StatusCode::FOUND, [(header::LOCATION, "/hello")])
    }

    async fn redirect_post_to_get() -> impl IntoResponse {
        (StatusCode::SEE_OTHER, [(header::LOCATION, "/echo-method")])
    }

    async fn redirect_loop() -> impl IntoResponse {
        (StatusCode::FOUND, [(header::LOCATION, "/redirect-loop")])
    }

    async fn redirect_missing() -> impl IntoResponse {
        StatusCode::FOUND
    }

    async fn not_found() -> impl IntoResponse {
        (StatusCode::NOT_FOUND, "missing")
    }

    fn local_app() -> Router {
        Router::new()
            .route("/hello", get(hello))
            .route("/echo", get(echo).post(echo))
            .route("/echo-method", get(method_echo).post(method_echo))
            .route("/set-cookie", get(set_cookie))
            .route("/accept-ch", get(accept_ch))
            .route("/redirect", get(redirect_to_hello))
            .route(
                "/redirect-post",
                get(redirect_post_to_get).post(redirect_post_to_get),
            )
            .route("/redirect-loop", get(redirect_loop))
            .route("/redirect-missing", get(redirect_missing))
            .route("/missing", get(not_found))
    }

    async fn spawn_local_app() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, local_app()).await;
        });
        format!("http://{addr}")
    }

    fn local_client() -> HttpClient {
        HttpClient::new(hpx::BrowserProfile::Chrome)
            .expect("client")
            .allow_private_network(true)
    }

    #[tokio::test]
    async fn local_get_and_post_round_trip() {
        let base = spawn_local_app().await;
        let client = local_client();

        let resp = client.get(&format!("{base}/hello")).await.expect("get");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.status_text, "OK");
        assert_eq!(resp.text(), "hello");
        assert_eq!(
            resp.headers.get("x-test").map(String::as_str),
            Some("hello-header")
        );
        assert_eq!(resp.url, format!("{base}/hello"));
        assert!(resp.ok());

        let resp = client
            .post(&format!("{base}/echo"), "payload")
            .await
            .expect("post");
        assert_eq!(resp.text(), "-|-|payload");

        let resp = client
            .get_with_headers(&format!("{base}/echo"), &[("x-test".into(), "v".into())])
            .await
            .expect("headers");
        assert_eq!(resp.text(), "v|-|");

        let resp = client.get(&format!("{base}/missing")).await.expect("404");
        assert_eq!(resp.status, 404);
        assert_eq!(resp.status_text, "Not Found");
        assert!(!resp.ok());
    }

    #[tokio::test]
    async fn local_fetch_helpers_send_browser_headers() {
        let base = spawn_local_app().await;
        let client = local_client();
        let resp = client
            .fetch_get(&format!("{base}/echo"), &[], Some("http://example.com"))
            .await
            .expect("fetch get");
        // The echo handler only surfaces x-test and cookie, but the request
        // must still succeed with the injected Fetch metadata.
        assert_eq!(resp.text(), "-|-|");

        let resp = client
            .fetch_post_bytes(
                &format!("{base}/echo"),
                b"bytes",
                &[("x-test".into(), "h".into())],
                None,
            )
            .await
            .expect("fetch post");
        assert_eq!(resp.text(), "h|-|bytes");
    }

    #[tokio::test]
    async fn local_cookies_and_accept_ch() {
        let base = spawn_local_app().await;
        let client = local_client();

        let resp = client
            .get(&format!("{base}/set-cookie"))
            .await
            .expect("cookies");
        assert_eq!(resp.set_cookies.len(), 2);
        assert!(!resp.headers.contains_key("set-cookie"));
        assert_eq!(client.cookies().lock().await.cookie_count(), 2);

        let resp = client.get(&format!("{base}/echo")).await.expect("echo");
        assert!(resp.text().contains("a=1"));
        assert!(resp.text().contains("b=2"));

        let resp = client
            .get(&format!("{base}/accept-ch"))
            .await
            .expect("accept-ch");
        assert!(resp.accept_ch_upgrade);
        assert!(client.has_accept_ch("127.0.0.1"));
        let resp = client
            .get(&format!("{base}/accept-ch"))
            .await
            .expect("accept-ch again");
        assert!(!resp.accept_ch_upgrade);

        let url = Url::parse(&base).expect("url");
        client
            .inject_cookies(&url, &["injected=1".to_string()])
            .await;
        assert!(
            client
                .cookies_for_url(&url)
                .await
                .expect("cookies")
                .contains("injected=1")
        );
        client.set_cookie_str(&url, "single=2; Path=/").await;
        assert!(
            client
                .cookies_for_url(&url)
                .await
                .expect("cookies")
                .contains("single=2")
        );
        client.clear_cookies_for_domain("127.0.0.1").await;
        assert_eq!(client.cookies().lock().await.cookie_count(), 0);
    }

    #[tokio::test]
    async fn local_redirect_policies() {
        let base = spawn_local_app().await;
        let client = local_client();
        let url = format!("{base}/redirect");

        let resp = client.get_follow(&url, 3).await.expect("follow");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.text(), "hello");

        let resp = client.get(&url).await.expect("manual");
        assert_eq!(resp.status, 302);
        assert_eq!(
            resp.headers.get("location").map(String::as_str),
            Some("/hello")
        );

        let resp = client
            .get_follow(&format!("{base}/redirect-loop"), 2)
            .await
            .expect("loop");
        assert_eq!(resp.status, 302);

        let err = client
            .get_follow(&format!("{base}/redirect-missing"), 2)
            .await
            .expect_err("missing location");
        assert!(err.to_string().contains("Location"));

        let resp = client
            .post_follow(&format!("{base}/redirect-post"), "body", 2)
            .await
            .expect("post follow");
        assert_eq!(resp.text(), "GET");

        let resp = client
            .post_bytes_follow(
                &format!("{base}/echo"),
                b"raw",
                &[("x-test".into(), "z".into())],
                2,
            )
            .await
            .expect("post bytes follow");
        assert_eq!(resp.text(), "z|-|raw");
    }

    #[tokio::test]
    async fn local_request_validation_errors() {
        let base = spawn_local_app().await;
        let client = local_client();

        let err = client
            .request(
                "TRACE",
                &format!("{base}/hello"),
                None,
                &[],
                RedirectPolicy::Manual,
            )
            .await
            .expect_err("unsupported method");
        assert!(err.to_string().contains("unsupported HTTP method"));

        let err = client.get("not a url").await.expect_err("bad url");
        assert!(matches!(err, NetError::Url(_)));

        // A closed loopback port fails in the transport layer.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);
        let err = client
            .get(&format!("http://127.0.0.1:{port}/"))
            .await
            .expect_err("closed port");
        assert!(matches!(err, NetError::Client(_) | NetError::Request(_)));

        client
            .preconnect(&format!("{base}/hello"))
            .await
            .expect("preconnect");
    }

    #[tokio::test]
    async fn sessions_share_cookies_and_policy() {
        let shared = Arc::new(SharedSession::new());
        let a = HttpClient::with_session(Arc::clone(&shared), hpx::BrowserProfile::Chrome)
            .expect("a")
            .allow_private_network(true);
        let b = HttpClient::with_session(Arc::clone(&shared), hpx::BrowserProfile::Chrome)
            .expect("b")
            .allow_private_network(true);
        let base = spawn_local_app().await;

        let _ = a.get(&format!("{base}/set-cookie")).await.expect("cookies");
        let url = Url::parse(&base).expect("url");
        assert!(
            b.cookies_for_url(&url)
                .await
                .expect("cookies")
                .contains("a=1")
        );
        assert!(Arc::ptr_eq(&a.cookies, &b.cookies));

        let mut b = b;
        b.set_allow_private_network(false);
        let config = NetConfig {
            allow_private_network: true,
            ..Default::default()
        };
        assert!(b.with_config(&config).is_ok());
        assert!(
            HttpClient::with_session_proxy_and_emulation(
                Arc::clone(&shared),
                hpx::BrowserProfile::Chrome,
                None,
                None,
            )
            .is_ok()
        );
    }

    #[test]
    fn redirect_policy_max_redirects() {
        assert_eq!(RedirectPolicy::Follow(5).max_redirects(), 5);
        assert_eq!(RedirectPolicy::Follow(0).max_redirects(), 0);
        assert_eq!(RedirectPolicy::Manual.max_redirects(), 0);
    }

    #[test]
    fn redirect_policy_clone_copy() {
        let p = RedirectPolicy::Follow(3);
        let q = p;
        assert_eq!(p, q); // Copy semantics — both still usable
    }

    // --- SSRF integration tests ---

    #[tokio::test]
    async fn ssrf_blocks_loopback_by_default() {
        let client = HttpClient::new(hpx::BrowserProfile::Chrome).unwrap();
        let result = client
            .execute_single_request("GET", "http://127.0.0.1", None, &[], true)
            .await;
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("127.0.0.1"),
            "error should mention the blocked host, got: {err}"
        );
        assert!(
            err.contains("--allow-private-network"),
            "error should mention --allow-private-network bypass, got: {err}"
        );
    }

    #[tokio::test]
    async fn ssrf_allows_private_network_when_enabled() {
        let client = HttpClient::new(hpx::BrowserProfile::Chrome)
            .unwrap()
            .allow_private_network(true);
        // This will fail with a connection error (no server listening), NOT an SSRF error
        let result = client
            .execute_single_request("GET", "http://127.0.0.1", None, &[], true)
            .await;
        match result {
            Ok(_) => {}
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    !msg.contains("SSRF"),
                    "should not be SSRF rejection, got: {msg}"
                );
            }
        }
    }

    #[tokio::test]
    async fn ssrf_resolver_pins_only_safe_addresses() {
        use std::sync::atomic::{AtomicBool, Ordering};

        use hpx::dns::{Name, Resolve};

        let policy = Arc::new(AtomicBool::new(false));
        let resolver = SsrfResolver {
            allow_private_network: policy.clone(),
        };

        let error = resolver.resolve(Name::from("127.0.0.1")).await;
        assert!(error.is_err(), "loopback must not reach the connector");

        policy.store(true, Ordering::Relaxed);
        let mut addrs = resolver
            .resolve(Name::from("127.0.0.1"))
            .await
            .expect("allowed loopback");
        assert!(addrs.any(|addr| addr.ip().is_loopback()));
    }

    #[tokio::test]
    #[ignore] // requires network: real request to a public IP is slow
    // (≈80s) and flaky in CI. The SSRF allow-list for public IPs is
    // covered deterministically by `ssrf::tests::safe_addresses_pass`,
    // and the execute_single_request→SSRF wiring by
    // `ssrf_blocks_loopback_by_default`.
    async fn ssrf_allows_public_ip() {
        let client = HttpClient::new(hpx::BrowserProfile::Chrome).unwrap();
        // 93.184.216.34 is example.com — real public IP; may fail with
        // connection error in CI but must NOT be SSRF rejection.
        let result = client
            .execute_single_request("GET", "http://93.184.216.34", None, &[], true)
            .await;
        match result {
            Ok(_) => {}
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    !msg.contains("SSRF"),
                    "public IP should not trigger SSRF, got: {msg}"
                );
            }
        }
    }

    #[test]
    fn credentials_mode_compares_origins() {
        let page: url::Url = "https://example.com/page".parse().expect("page");
        let same: url::Url = "https://example.com/other".parse().expect("same");
        let cross: url::Url = "https://cdn.example.com/x".parse().expect("cross");
        assert_eq!(CredentialsMode::Omit, CredentialsMode::parse("omit"));
        assert!(!CredentialsMode::Omit.allows(Some(&page), &same));
        assert!(CredentialsMode::SameOrigin.allows(Some(&page), &same));
        assert!(!CredentialsMode::SameOrigin.allows(Some(&page), &cross));
        assert!(!CredentialsMode::SameOrigin.allows(None, &same));
        assert!(CredentialsMode::Include.allows(None, &cross));
        assert_eq!(CredentialsMode::parse("bogus"), CredentialsMode::SameOrigin);
    }
}
