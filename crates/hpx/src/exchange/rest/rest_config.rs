use super::{
    Arc, Authentication, Bytes, Client, DeserializeOwned, Duration, Future, Instant, Pin,
    RateLimitClass, RateLimitManager, RestLatency, Serialize, SigningContext, TransportError,
    TransportResult, TypedResponse, Url, async_trait, emit_rest_latency, form_urlencoded,
};

/// Configuration for the REST client.
/// Configuration for a REST client.
pub struct RestConfig {
    /// Base URL for all requests
    pub base_url: String,
    /// Request timeout
    pub timeout: Duration,
    /// TCP connect timeout
    pub connect_timeout: Duration,
    /// User agent string
    pub user_agent: String,
    /// Optional rotating proxy pool shared by all REST requests.
    pub proxy_pool: Option<crate::proxy_pool::ProxyPool>,
    /// Force IPv4-only connections (disable IPv6).
    pub prefer_ipv4: bool,
    /// Optional custom certificate store (e.g., for MITM proxy CA certs).
    pub cert_store: Option<crate::tls::CertStore>,
    /// Optional custom DNS resolver.
    pub dns_resolver: Option<Arc<dyn crate::dns::Resolve>>,
    /// DNS overrides: domain -> resolved addresses.
    pub dns_overrides: Vec<(String, Vec<std::net::SocketAddr>)>,
    /// Whether to use system proxy settings (env vars HTTP_PROXY/HTTPS_PROXY).
    pub use_system_proxy: bool,
}

impl std::fmt::Debug for RestConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RestConfig")
            .field("base_url", &self.base_url)
            .field("timeout", &self.timeout)
            .field("connect_timeout", &self.connect_timeout)
            .field("prefer_ipv4", &self.prefer_ipv4)
            .field("has_proxy", &self.proxy_pool.is_some())
            .field("has_cert_store", &self.cert_store.is_some())
            .field("has_dns_resolver", &self.dns_resolver.is_some())
            .field("dns_overrides", &self.dns_overrides)
            .field("use_system_proxy", &self.use_system_proxy)
            .field("user_agent", &self.user_agent)
            .finish()
    }
}

impl Clone for RestConfig {
    fn clone(&self) -> Self {
        Self {
            base_url: self.base_url.clone(),
            timeout: self.timeout,
            connect_timeout: self.connect_timeout,
            user_agent: self.user_agent.clone(),
            proxy_pool: self.proxy_pool.clone(),
            prefer_ipv4: self.prefer_ipv4,
            cert_store: self.cert_store.clone(),
            dns_resolver: self.dns_resolver.clone(),
            dns_overrides: self.dns_overrides.clone(),
            use_system_proxy: self.use_system_proxy,
        }
    }
}

impl RestConfig {
    /// Create a new REST configuration.
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            timeout: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(5),
            user_agent: format!("hpx/{}", env!("CARGO_PKG_VERSION")),
            proxy_pool: None,
            prefer_ipv4: false,
            cert_store: None,
            dns_resolver: None,
            dns_overrides: Vec::new(),
            use_system_proxy: false,
        }
    }

    /// Set the request timeout.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Set the TCP connect timeout.
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// Set the user agent.
    pub fn user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = user_agent.into();
        self
    }

    /// Set a rotating proxy pool for this REST client.
    pub fn proxy_pool(mut self, proxy_pool: crate::proxy_pool::ProxyPool) -> Self {
        self.proxy_pool = Some(proxy_pool);
        self
    }

    /// Enable using system proxy settings (HTTP_PROXY/HTTPS_PROXY env vars).
    pub fn use_system_proxy(mut self, enable: bool) -> Self {
        self.use_system_proxy = enable;
        self
    }

    /// Force IPv4-only connections (disable IPv6).
    pub fn prefer_ipv4(mut self, prefer: bool) -> Self {
        self.prefer_ipv4 = prefer;
        self
    }

    /// Set a custom certificate store (e.g., for MITM proxy CA certs).
    pub fn cert_store(mut self, store: crate::tls::CertStore) -> Self {
        self.cert_store = Some(store);
        self
    }

    /// Set a custom DNS resolver.
    pub fn dns_resolver(mut self, resolver: Arc<dyn crate::dns::Resolve>) -> Self {
        self.dns_resolver = Some(resolver);
        self
    }

    /// Override DNS resolution for a specific domain.
    pub fn dns_override(
        mut self,
        domain: impl Into<String>,
        addrs: Vec<std::net::SocketAddr>,
    ) -> Self {
        self.dns_overrides.push((domain.into(), addrs));
        self
    }
}

/// Trait for exchange clients.
#[async_trait]
pub trait ExchangeClient: Send + Sync {
    /// The authentication type used by this client.
    type Auth: Authentication;

    /// Get the underlying HTTP client.
    fn http(&self) -> &Client;

    /// Get the authentication provider.
    fn auth(&self) -> &Self::Auth;

    /// Get the base URL.
    fn base_url(&self) -> &str;

    /// Send a GET request.
    async fn get<T: DeserializeOwned + Send>(
        &self,
        path: &str,
    ) -> TransportResult<TypedResponse<T>>;

    /// Send a GET request with query parameters.
    async fn get_with_query<Q: Serialize + Send + Sync, T: DeserializeOwned + Send>(
        &self,
        path: &str,
        query: &Q,
    ) -> TransportResult<TypedResponse<T>>;

    /// Send a generic request with optional query parameters and body.
    async fn request<Q, B, T>(
        &self,
        method: http::Method,
        path: &str,
        query: Option<&Q>,
        body: Option<&B>,
    ) -> TransportResult<TypedResponse<T>>
    where
        Q: Serialize + Send + Sync,
        B: Serialize + Send + Sync,
        T: DeserializeOwned + Send;

    /// Send a POST request.
    async fn post<B: Serialize + Send + Sync, T: DeserializeOwned + Send>(
        &self,
        path: &str,
        body: &B,
    ) -> TransportResult<TypedResponse<T>>;

    /// Send a PUT request.
    async fn put<B: Serialize + Send + Sync, T: DeserializeOwned + Send>(
        &self,
        path: &str,
        body: &B,
    ) -> TransportResult<TypedResponse<T>>;

    /// Send a PATCH request.
    async fn patch<B: Serialize + Send + Sync, T: DeserializeOwned + Send>(
        &self,
        path: &str,
        body: &B,
    ) -> TransportResult<TypedResponse<T>>;

    /// Send a DELETE request.
    async fn delete<T: DeserializeOwned + Send>(
        &self,
        path: &str,
    ) -> TransportResult<TypedResponse<T>>;

    /// Send a DELETE request with query parameters.
    async fn delete_with_query<Q: Serialize + Send + Sync, T: DeserializeOwned + Send>(
        &self,
        path: &str,
        query: &Q,
    ) -> TransportResult<TypedResponse<T>>;
}

/// Venue-injectable classifier for "expected miss" REST responses.
///
/// Returns `true` when a non-2xx `(method, path, status)` triple is an
/// expected business outcome (e.g. a cancel-vs-fill race) rather than an
/// operational anomaly, so the latency line logs at `debug` instead of `warn`.
pub type ExpectedMissClassifier =
    Arc<dyn Fn(&http::Method, &str, http::StatusCode) -> bool + Send + Sync>;

/// Venue-injectable classifier deciding which budget a request draws on.
///
/// The built-in derivation bills anonymous reads to `Read`, credentialed
/// reads to `AuthenticatedRead`, and mutating verbs to `Write`. That fits most venues,
/// but not all: a venue that serves public market data over `POST` (e.g.
/// Hyperliquid `/info`) must be able to say so instead of being billed to the
/// scarce trading bucket.
///
/// The default derivation already exempts `POST` paths containing `info` to
/// `AuthenticatedRead` (the Hyperliquid shape). Venues whose read-over-POST paths do
/// not match that heuristic MUST inject their own classifier via
/// [`RestClient::with_rate_limit_classifier`]: the default can only guess from
/// the path, and guessing wrong bills either the scarce trading bucket or an
/// unprotected public one.
pub type RateLimitClassifier = Arc<dyn Fn(&http::Method, &str) -> RateLimitClass + Send + Sync>;

/// A generic REST client implementation.
pub struct RestClient<A: Authentication> {
    pub(crate) client: Client,
    pub(crate) auth: A,
    pub(crate) config: RestConfig,
    /// Base URL with trailing slashes removed, precomputed at construction
    /// so per-request URL assembly is a single capacity-reserved append.
    pub(crate) base_prefix: String,
    /// Venue-specific override for `is_expected_rest_miss`; `None` keeps the
    /// conservative default (GET 404 only).
    pub(crate) expected_miss_classifier: Option<ExpectedMissClassifier>,
    /// Rate-limit budget shared by every request issued through this client.
    /// Replace it with [`RestClient::with_rate_limiter`] to coordinate a
    /// single budget across several clients (e.g. one account's lanes).
    /// Unlimited until a venue declares its budgets: see
    /// [`RateLimitManager::unlimited`].
    pub(crate) limiter: Arc<RateLimitManager>,
    /// Upper bound on how long a request may queue for a rate-limit permit.
    ///
    /// Defaults to 5 seconds: an unbounded queue stalls a lane indefinitely
    /// behind a burst, and a stalled lane looks identical to a hung venue.
    /// Rejection surfaces as [`TransportError::RateLimit`] and the venue is
    /// never called, so the caller may retry. Order-submission paths should
    /// set a tighter bound; reconciliation paths that must never drop may opt
    /// back into unbounded queueing with
    /// [`Self::without_rate_limit_max_wait`].
    pub(crate) rate_limit_max_wait: Option<Duration>,
    /// Venue-specific override for which budget a request draws on.
    pub(crate) rate_limit_classifier: Option<RateLimitClassifier>,
}

impl<A: Authentication> std::fmt::Debug for RestClient<A> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RestClient")
            .field("base_url", &self.config.base_url)
            .field("timeout", &self.config.timeout)
            .field(
                "has_expected_miss_classifier",
                &self.expected_miss_classifier.is_some(),
            )
            .finish_non_exhaustive()
    }
}

impl RestConfig {
    /// Build the hardened hpx client described by this configuration.
    ///
    /// This is the single construction path shared by [`RestClient`] and the
    /// SSE transport, so both use the same keepalive, proxy, DNS and TLS
    /// settings.
    ///
    /// # Errors
    ///
    /// Returns [`TransportError::Config`] when the client builder rejects a
    /// setting.
    pub fn build_client(&self) -> TransportResult<Client> {
        let mut builder = Client::builder()
            .timeout(self.timeout)
            .connect_timeout(self.connect_timeout)
            .user_agent(&self.user_agent)
            // Harden the pooled connections against silent NAT/firewall drops
            // (the source of intermittent ~10s "operation timed out" stalls on
            // otherwise healthy venues):
            // - TCP keepalive probes keep idle sockets alive past the NAT idle timeout so the pool
            //   doesn't hand out dead connections. The egress NAT here drops idle sessions after
            //   ~10s (measured from live logs: pooled connections reused after ~11s idle hang for
            //   the full tcp_retries1 window), so probes must start at 5s — the old 30s keepalive
            //   started too late to save the session;
            // - a short pool idle timeout evicts idle connections before the middlebox would drop
            //   them;
            // - a bounded idle cap prevents stale sockets from accumulating.
            // Transient connect/timeout failures on idempotent requests are
            // retried by hpx's default retry policy (see hpx retry classifier).
            .tcp_keepalive(Duration::from_secs(5))
            .tcp_keepalive_interval(Duration::from_secs(5))
            .tcp_keepalive_retries(3u32)
            .pool_idle_timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(4);

        if let Some(proxy_pool) = self.proxy_pool.clone() {
            builder = builder.proxy_pool(proxy_pool);
        } else if !self.use_system_proxy {
            builder = builder.no_proxy();
        }

        if self.prefer_ipv4 {
            builder = builder.local_addresses(std::net::Ipv4Addr::UNSPECIFIED, None);
        }

        if let Some(store) = self.cert_store.clone() {
            builder = builder.cert_store(store);
        }

        if let Some(resolver) = self.dns_resolver.clone() {
            builder = builder.dns_resolver(resolver);
        }

        for (domain, addrs) in &self.dns_overrides {
            builder = builder.resolve_to_addrs(domain.clone(), addrs.clone());
        }

        builder
            .build()
            .map_err(|e| TransportError::config(e.to_string()))
    }
}

impl<A: Authentication> RestClient<A> {
    /// Create a new REST client.
    pub fn new(config: RestConfig, auth: A) -> TransportResult<Self> {
        let client = config.build_client()?;

        // Pre-parse the base URL once so a malformed base fails fast here
        // instead of on every request, and precompute the trimmed prefix
        // used by per-request URL assembly.
        Url::parse(&config.base_url)
            .map_err(|e| TransportError::config(format!("Invalid base_url: {e}")))?;
        let base_prefix = config.base_url.trim_end_matches('/').to_string();

        Ok(Self {
            client,
            auth,
            config,
            base_prefix,
            expected_miss_classifier: None,
            limiter: Arc::new(RateLimitManager::unlimited()),
            // Bounded by default so a throttled lane degrades to a retryable
            // rejection instead of an unbounded stall.
            rate_limit_max_wait: Some(Duration::from_secs(5)),
            rate_limit_classifier: None,
        })
    }

    /// Get the configuration.
    pub fn config(&self) -> &RestConfig {
        &self.config
    }

    /// Build a low-level `HttpTransport` that shares this client's pool,
    /// TLS configuration and proxy setup.
    ///
    /// # Errors
    ///
    /// Returns [`TransportError::Config`] when the configured base URL is
    /// invalid.
    pub fn http_transport(&self) -> TransportResult<crate::transport::http::HttpTransport> {
        crate::transport::http::HttpTransport::new(self.client.clone(), &self.config.base_url)
    }

    /// Inject a venue-specific expected-miss classifier.
    ///
    /// // ponytail: kept on `RestClient`, not `RestConfig`, so existing
    /// exhaustive `RestConfig { .. }` literals (e.g. edgex) keep compiling.
    pub fn with_expected_miss_classifier(mut self, classifier: ExpectedMissClassifier) -> Self {
        self.expected_miss_classifier = Some(classifier);
        self
    }

    /// Replace this client's rate-limit budget.
    ///
    /// Pass an `Arc` shared by every client that draws on the same venue
    /// account so the budget is enforced fleet-wide instead of per client
    /// instance. Budgets are venue policy — declare them with
    /// [`RateLimitManager::set_limiter`] rather than relying on a global
    /// default.
    #[must_use]
    pub fn with_rate_limiter(mut self, limiter: Arc<RateLimitManager>) -> Self {
        self.limiter = limiter;
        self
    }

    /// Bound how long a request may queue for a rate-limit permit.
    ///
    /// Without a bound a throttled request waits as long as the budget
    /// requires. Order-submission clients set a bound so a burst can never
    /// stall a lane indefinitely; rejection surfaces as
    /// [`TransportError::RateLimit`] and the venue is never called, so the
    /// caller may retry.
    #[must_use]
    pub fn with_rate_limit_max_wait(mut self, max_wait: Duration) -> Self {
        self.rate_limit_max_wait = Some(max_wait);
        self
    }

    /// Opt back into unbounded rate-limit queueing.
    ///
    /// Reconciliation/ack paths that must never drop a request use this to
    /// undo the 5-second default bound. Prefer an explicit bound everywhere
    /// else: unbounded queueing stalls a lane behind a burst and is
    /// indistinguishable from a hung venue.
    #[must_use]
    pub fn without_rate_limit_max_wait(mut self) -> Self {
        self.rate_limit_max_wait = None;
        self
    }

    /// Apply an optional shared budget and an optional wait bound in one step.
    ///
    /// Venue configs carry rate-limit settings as `Option`s: `None` for the
    /// limiter keeps the unlimited transport default, and `None` for the bound
    /// keeps the current client bound (5 seconds by default; see
    /// [`Self::without_rate_limit_max_wait`] to opt out). This is the single
    /// call site that turns those options into transport state without
    /// duplicating the two-branch logic in every venue crate.
    #[must_use]
    pub fn with_optional_rate_limit(
        mut self,
        limiter: Option<Arc<RateLimitManager>>,
        max_wait: Option<Duration>,
    ) -> Self {
        if let Some(limiter) = limiter {
            self.limiter = limiter;
        }
        if let Some(max_wait) = max_wait {
            self.rate_limit_max_wait = Some(max_wait);
        }
        self
    }

    /// Override which budget a request draws on.
    ///
    /// Only needed when the built-in derivation is wrong for a venue (public
    /// data served over POST, weight-based buckets, …).
    #[must_use]
    pub fn with_rate_limit_classifier(mut self, classifier: RateLimitClassifier) -> Self {
        self.rate_limit_classifier = Some(classifier);
        self
    }

    /// Borrow the rate-limit budget this client draws on.
    #[must_use]
    pub fn rate_limiter(&self) -> &Arc<RateLimitManager> {
        &self.limiter
    }

    /// Bucket a request belongs to: mutating verbs are trading traffic,
    /// unauthenticated reads are public, and credentialed reads are private.
    ///
    /// `POST` paths containing `info` are billed `AuthenticatedRead`, not `Write`:
    /// public market data served over `POST` (Hyperliquid `/info`) is
    /// read-only traffic and must not burn the scarce trading quota. Venues
    /// with a different read-over-POST shape must override this via
    /// [`Self::with_rate_limit_classifier`].
    pub(crate) fn rate_limit_class(&self, method: &http::Method, path: &str) -> RateLimitClass {
        if let Some(classify) = &self.rate_limit_classifier {
            return classify(method, path);
        }
        match *method {
            http::Method::GET | http::Method::DELETE if self.auth.is_anonymous() => {
                RateLimitClass::Read
            }
            http::Method::GET | http::Method::DELETE => RateLimitClass::AuthenticatedRead,
            // POST/PUT/PATCH (and any future non-idempotent verb) are order
            // lifecycle traffic: the expensive, quota-scarce bucket — except
            // the read-over-POST exemption above.
            _ if *method == http::Method::POST && path.contains("info") => {
                tracing::debug!(
                    method = %method,
                    path = %path,
                    "billing read-over-POST path to the private bucket (info exemption)"
                );
                RateLimitClass::AuthenticatedRead
            }
            _ => RateLimitClass::Write,
        }
    }

    /// Take one permit for `method`, waiting for the bucket to refill if
    /// throttled. Returns how long the caller waited.
    ///
    /// # Errors
    /// [`TransportError::RateLimit`] when a configured
    /// [`Self::with_rate_limit_max_wait`] bound is exceeded; the request is
    /// never sent in that case.
    pub(crate) async fn acquire_rate_limit_permit(
        &self,
        method: &http::Method,
        path: &str,
    ) -> TransportResult<Duration> {
        let class = self.rate_limit_class(method, path);
        if let Some(max_wait) = self.rate_limit_max_wait {
            self.limiter
                .acquire_timeout(class, 1, max_wait)
                .await
                .map_err(|retry_after| TransportError::RateLimit {
                    retry_after: Some(retry_after),
                })
        } else {
            // No deadline: queue for as long as the budget requires. Warn
            // when the queue actually stalls so an unbounded wait is
            // visible instead of looking like a hung venue.
            let waited = self.limiter.acquire(class, 1).await;
            if waited > Duration::from_millis(100) {
                tracing::warn!(
                    method = %method,
                    path = %path,
                    wait_ms = waited.as_millis() as u64,
                    "REST request queued for a rate-limit permit without a deadline; set with_rate_limit_max_wait to bound queueing"
                );
            }
            Ok(waited)
        }
    }

    /// Check whether a path is already a complete URL.
    #[inline]
    pub(crate) fn is_absolute_url(path: &str) -> bool {
        path.starts_with("http://") || path.starts_with("https://")
    }

    /// Append an already-encoded query string with a raw `?`/`&` join.
    ///
    /// The query comes from `serde_qs` or the signer, both of which emit
    /// percent-encoded output, so no decode/re-encode round trip is needed.
    pub(crate) fn append_raw_query(url: &mut String, query: &str) {
        let query = query.trim_start_matches('?');
        if query.is_empty() {
            return;
        }
        if url.contains('?') {
            url.push('&');
        } else {
            url.push('?');
        }
        url.push_str(query);
    }

    /// Build the request URL and the signer-visible path+query in one pass.
    ///
    /// Fast path (relative path): pure string assembly, no `Url::parse`.
    /// Only absolute-URL inputs fall back to a single `Url::parse`.
    /// The returned signing path is byte-identical to the previous
    /// parse-then-extract flow for the same inputs.
    pub(crate) fn build_url_and_signing_path(
        &self,
        path: &str,
        query: Option<&str>,
    ) -> TransportResult<(String, String)> {
        let business_query = query.unwrap_or("").trim_start_matches('?');
        if Self::is_absolute_url(path) {
            return Self::build_absolute_url_and_signing_path(path, business_query);
        }

        // A relative path may itself embed a query (`/v1/orders?foo=bar`);
        // keep the embedded query first to match the legacy parse-then-merge
        // order byte for byte.
        let (path_part, embedded_query) = match path.find('?') {
            Some(idx) => (&path[..idx], &path[idx + 1..]),
            None => (path, ""),
        };
        let clean = path_part.trim_start_matches('/');
        let has_query = !embedded_query.is_empty() || !business_query.is_empty();
        let separator_len = usize::from(!embedded_query.is_empty() && !business_query.is_empty());
        let query_len = embedded_query.len() + business_query.len() + separator_len;

        let mut signing_path =
            String::with_capacity(1 + clean.len() + usize::from(has_query) * (1 + query_len));
        signing_path.push('/');
        signing_path.push_str(clean);
        if !embedded_query.is_empty() {
            signing_path.push('?');
            signing_path.push_str(embedded_query);
        }
        if !business_query.is_empty() {
            if embedded_query.is_empty() {
                signing_path.push('?');
            } else {
                signing_path.push('&');
            }
            signing_path.push_str(business_query);
        }

        let mut url = String::with_capacity(self.base_prefix.len() + signing_path.len());
        url.push_str(&self.base_prefix);
        url.push_str(&signing_path);
        Ok((url, signing_path))
    }

    /// Absolute-URL fallback: a single `Url::parse` serves both the request
    /// URL and the signing path, preserving legacy behavior byte for byte.
    pub(crate) fn build_absolute_url_and_signing_path(
        path: &str,
        business_query: &str,
    ) -> TransportResult<(String, String)> {
        // Without a business query the legacy flow left the URL untouched and
        // parsed only to extract the signing path, so keep the input as is.
        if business_query.is_empty() {
            let parsed = Url::parse(path)
                .map_err(|e| TransportError::config(format!("Invalid URL: {e}")))?;
            let mut signing_path = parsed.path().to_string();
            if signing_path.is_empty() {
                signing_path.push('/');
            }
            if let Some(query) = parsed.query() {
                signing_path.push('?');
                signing_path.push_str(query);
            }
            return Ok((path.to_string(), signing_path));
        }
        let mut parsed =
            Url::parse(path).map_err(|e| TransportError::config(format!("Invalid URL: {e}")))?;
        {
            let mut pairs = parsed.query_pairs_mut();
            for (key, value) in form_urlencoded::parse(business_query.as_bytes()) {
                pairs.append_pair(&key, &value);
            }
        }
        let mut signing_path = parsed.path().to_string();
        if signing_path.is_empty() {
            signing_path.push('/');
        }
        if let Some(query) = parsed.query() {
            signing_path.push('?');
            signing_path.push_str(query);
        }
        Ok((parsed.into(), signing_path))
    }

    pub(crate) fn serialize_query<Q: Serialize>(query: &Q) -> TransportResult<String> {
        serde_qs::to_string(query).map_err(|e| TransportError::config(e.to_string()))
    }

    /// Parse a successful response body with a single JSON pass.
    ///
    /// Empty bodies decode from one `null` literal. The previous
    /// `from_slice(b"null").or_else(...)` fallback re-parsed the same empty
    /// slice and could never succeed, so it is removed.
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    pub(crate) fn parse_response_body<T: DeserializeOwned>(bytes: &[u8]) -> TransportResult<T> {
        if bytes.is_empty() {
            Ok(serde_json::from_slice(b"null")?)
        } else {
            Ok(serde_json::from_slice(bytes)?)
        }
    }

    /// Send a POST request with an extra `Authorization: Bearer <token>`
    /// header.
    ///
    /// Used for JWT-authenticated endpoints (e.g. RiseX `/v1/auth/logout`)
    /// that sit outside the HMAC signing flow.
    pub async fn post_with_bearer<B: Serialize + Send + Sync, T: DeserializeOwned + Send>(
        &self,
        path: &str,
        bearer_token: &str,
        body: &B,
    ) -> TransportResult<TypedResponse<T>> {
        let t1_start = Instant::now();
        // Move the serialized Vec into Bytes without copying.
        let body_bytes = Bytes::from(serde_json::to_vec(body)?);
        let mut extra = http::HeaderMap::new();
        extra.insert(
            http::header::AUTHORIZATION,
            http::header::HeaderValue::from_str(&format!("Bearer {bearer_token}"))
                .map_err(|e| TransportError::config(e.to_string()))?,
        );
        self.send_request_with_headers(
            http::Method::POST,
            path,
            Some(body_bytes),
            None::<&str>,
            t1_start,
            extra,
        )
        .await
    }

    pub(crate) async fn request<Q, B, T>(
        &self,
        method: http::Method,
        path: &str,
        query: Option<&Q>,
        body: Option<&B>,
    ) -> TransportResult<TypedResponse<T>>
    where
        Q: Serialize + Send + Sync,
        B: Serialize + Send + Sync,
        T: DeserializeOwned + Send,
    {
        // t1 start: JSON serialize + HMAC sign begin here.
        let t1_start = Instant::now();
        let query = match query {
            Some(query) => Some(Self::serialize_query(query)?),
            None => None,
        };
        // Move each serialized Vec into Bytes without copying.
        let body = match body {
            Some(body) => Some(Bytes::from(serde_json::to_vec(body)?)),
            None => None,
        };

        self.send_request_with_headers(
            method,
            path,
            body,
            query.as_deref(),
            t1_start,
            http::HeaderMap::new(),
        )
        .await
    }

    /// Execute a built request through the boxed boundary (see call site).
    pub(crate) fn send_boxed(
        req: crate::RequestBuilder,
    ) -> Pin<Box<dyn Future<Output = crate::Result<crate::Response>> + Send>> {
        Box::pin(req.send())
    }

    pub(crate) async fn send_request_with_headers<T: DeserializeOwned>(
        &self,
        method: http::Method,
        path: &str,
        body: Option<Bytes>,
        query: Option<&str>,
        t1_start: Instant,
        extra_headers: http::HeaderMap,
    ) -> TransportResult<TypedResponse<T>> {
        // Rate-limit admission for every request in the crate: this method is
        // the one place a REST call actually leaves the process.
        let rate_limit_wait = self.acquire_rate_limit_permit(&method, path).await?;
        if rate_limit_wait > Duration::from_millis(1) {
            tracing::debug!(
                target: "rest_latency",
                method = %method,
                path = %path,
                wait_ms = rate_limit_wait.as_millis() as u64,
                "REST_RATE_LIMIT_WAIT"
            );
        }
        // Shift the prep-phase baseline past the admission wait so `prep_us`
        // and `total_ms` keep measuring transport work, not queueing.
        let t1_start = t1_start + rate_limit_wait;

        // Single-pass URL + signing path assembly (no Url::parse on the hot path).
        let (mut url, signing_path) = self.build_url_and_signing_path(path, query)?;

        // Sign request over the exact path+query that will be sent.
        let mut headers = http::header::HeaderMap::new();
        let mut signing_context =
            SigningContext::rest_request(&method, &signing_path, &mut headers, body.as_deref());
        if let Some(auth_query) = self
            .auth
            .sign_with_context(&mut signing_context)
            .await?
            .query
        {
            Self::append_raw_query(&mut url, &auth_query);
        }
        // t1: payload serialized and HMAC-signed.
        let t1 = Instant::now();

        // Build request
        let mut req = match method {
            http::Method::GET => self.client.get(&url),
            http::Method::POST => self.client.post(&url),
            http::Method::PUT => self.client.put(&url),
            http::Method::DELETE => self.client.delete(&url),
            http::Method::PATCH => self.client.patch(&url),
            _ => {
                return Err(TransportError::config(format!(
                    "Unsupported method: {}",
                    method
                )));
            }
        };

        // Add headers
        for (name, value) in &headers {
            req = req.header(name.clone(), value.clone());
        }
        for (name, value) in &extra_headers {
            req = req.header(name.clone(), value.clone());
        }

        // Add body without cloning: Bytes moves into the request zero-copy.
        if let Some(b) = body {
            req = req
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(b);
        }

        // t2: request formally handed to the HTTP client.
        let t2 = Instant::now();

        // Send request — returning from the await yields TTFB (t3).
        //
        // Boxed at this boundary on purpose (same rationale as the WS
        // supervisor's `connect`): the hpx tower stack future is large, and
        // proving `Send` for it inline at every venue await site overflows
        // the trait solver in full-workspace builds. One pointer-sized
        // allocation per REST call is noise next to the request's own
        // allocations and millisecond RTT.
        let resp = Self::send_boxed(req).await?;
        let t3 = Instant::now();
        let status = resp.status();

        // Non-2xx: read the error body and emit the latency line before failing.
        // Order rejections (400/429/500) surface here — the TTFB split tells us
        // whether the delay is network or exchange-side.
        if !status.is_success() {
            // Capture retry-after before `text()` consumes `resp`.
            let retry_after = crate::transport::error::parse_retry_after(resp.headers());
            let body_text = resp.text().await.unwrap_or_default();
            let t_err = Instant::now();
            emit_rest_latency(
                &method,
                path,
                status,
                t1,
                t1_start,
                t2,
                t3,
                t_err,
                None,
                self.expected_miss_classifier.as_ref(),
            );
            // Classify at the construction boundary: 429 becomes RateLimit so
            // retry layers observe the correct signal without post-hoc matching.
            return Err(TransportError::from_http_status(
                status,
                body_text,
                retry_after,
            ));
        }

        // Parse response: success keeps bytes()+from_slice, failure keeps text().
        let bytes = resp.bytes().await?;
        let t_parse_start = Instant::now();
        let data: T = Self::parse_response_body(&bytes)?;
        // t4: response body fully received and parsed.
        let t4 = Instant::now();

        let details = RestLatency {
            prep_us: t1.duration_since(t1_start).as_micros() as u64,
            ttfb_ms: t3.duration_since(t2).as_millis() as u64,
            body_us: t_parse_start.duration_since(t3).as_micros() as u64,
            parse_us: t4.duration_since(t_parse_start).as_micros() as u64,
            total_ms: t4.duration_since(t1_start).as_millis() as u64,
        };
        emit_rest_latency(
            &method,
            path,
            status,
            t1,
            t1_start,
            t2,
            t3,
            t4,
            Some(details),
            self.expected_miss_classifier.as_ref(),
        );

        Ok(
            TypedResponse::new(data, status, t4.duration_since(t1_start))
                .with_latency_details(details)
                .with_raw_body(bytes),
        )
    }
}

/// Conservative default expected-miss classifier: only a GET 404.
///
/// A "resource does not exist" query (e.g. an order-info lookup for an
/// already-terminal order) is an expected outcome of a reconciliation poller,
/// not an anomaly. Venue-specific cancel-vs-fill races that surface as
/// POST/DELETE 400 (previously hardcoded here per exchange) must now be opted
/// in per venue via `RestClient::with_expected_miss_classifier`, keeping
/// exchange business paths out of the shared transport layer.
///
/// `pub` so venues can compose it (`default OR venue rules`) inside their
/// injected classifier.
pub fn is_expected_rest_miss(method: &http::Method, _path: &str, status: http::StatusCode) -> bool {
    *method == http::Method::GET && status == http::StatusCode::NOT_FOUND
}

/// Resolve the effective expected-miss verdict: the injected venue classifier
/// wins when present, otherwise the conservative default applies.
pub(crate) fn classify_expected_miss(
    classifier: Option<&ExpectedMissClassifier>,
    method: &http::Method,
    path: &str,
    status: http::StatusCode,
) -> bool {
    classifier.map_or_else(
        || is_expected_rest_miss(method, path, status),
        |classify| classify(method, path, status),
    )
}
