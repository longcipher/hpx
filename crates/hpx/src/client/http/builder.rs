use std::{
    borrow::Cow,
    convert::TryInto,
    future::Future,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    num::NonZeroU32,
    sync::Arc,
    time::Duration,
};

use futures_util::FutureExt;
use http::{
    HeaderMap,
    header::{HeaderValue, USER_AGENT},
};
use tower::{
    Layer, Service, ServiceBuilder, ServiceExt,
    retry::RetryLayer,
    util::{BoxCloneSyncService, BoxCloneSyncServiceLayer},
};
#[cfg(feature = "cookies")]
use {super::super::layer::cookie::CookieServiceLayer, crate::cookie};

#[cfg(any(
    feature = "gzip",
    feature = "zstd",
    feature = "brotli",
    feature = "deflate"
))]
use super::super::layer::decoder::DecompressionLayer;
use super::{
    super::{
        conn::{BoxedConnectorService, Conn, Connector, TcpTuning, Unnameable},
        core::rt::{TokioExecutor, TokioTimer},
        layer::{
            config::ConfigServiceLayer,
            recovery::ResponseRecoveryLayer,
            redirect::FollowRedirectLayer,
            retry::RetryPolicy,
            timeout::{ResponseBodyTimeoutLayer, TimeoutLayer},
        },
    },
    Body, BoxedClientService, Client, ClientBuilder, ClientRef, HttpClient, HttpVersionPref,
    PoolConfigOptions, ProtocolConfigOptions, ProxyConfigOptions, TlsConfigOptions,
    TransportConfig, TransportConfigOptions,
};
#[cfg(feature = "http3")]
use crate::client::conn::alt_svc::{AltSvcCache, H3FailureTracker};
#[cfg(feature = "hickory-dns")]
use crate::dns::hickory::HickoryDnsResolver;
#[cfg(feature = "http1")]
use crate::http1::Http1Options;
#[cfg(feature = "http2")]
use crate::http2::Http2Options;
#[cfg(feature = "http3")]
use crate::http3::{Http3Options, QuicConfig};
use crate::{
    EmulationFactory, Proxy,
    dns::{DnsResolverWithOverrides, DynResolver, GaiResolver, IntoResolve, Resolve},
    error::{self, BoxError, Error},
    header::OrigHeaderMap,
    proxy::Matcher as ProxyMatcher,
    redirect::{self, FollowRedirectPolicy},
    retry,
    tls::{AlpnProtocol, CertStore, Identity, KeyLog, TlsOptions, TlsVersion},
};

/// The SOCKS5 proxy that should carry the QUIC traffic, if the client's proxy
/// configuration resolves to exactly one such proxy.
///
/// QUIC cannot be tunnelled through an HTTP `CONNECT` tunnel, so the HTTP/3
/// path can only use a SOCKS5 proxy that relays UDP. When the client
/// configuration offers more than one SOCKS5 proxy — or none — the HTTP/3
/// path stays unavailable, and the request fails closed instead of bypassing
/// the proxy.
#[cfg(all(feature = "http3", feature = "socks"))]
fn socks5_quic_proxy(proxies: &[crate::proxy::Matcher]) -> Option<crate::http3::Socks5Proxy> {
    let mut endpoints: Vec<&http::Uri> = Vec::new();
    for proxy in proxies {
        for endpoint in proxy.socks5_endpoints() {
            if !endpoints.contains(&endpoint) {
                endpoints.push(endpoint);
            }
        }
    }

    let endpoint = match endpoints.as_slice() {
        [single] => *single,
        _ => return None,
    };

    let host = endpoint.host()?;
    let port = endpoint.port_u16().unwrap_or(1080);
    let address = match host.parse::<std::net::IpAddr>() {
        Ok(ip) => std::net::SocketAddr::new(ip, port),
        Err(_) => {
            // A host name has to be resolved before the relay can be
            // established, which is not possible while the client is built.
            return None;
        }
    };

    Some(crate::http3::Socks5Proxy {
        address,
        credentials: None,
        uri: endpoint.to_string(),
    })
}

impl ClientBuilder {
    /// Replace the transport-layer configuration as a reusable group.
    #[inline]
    pub fn transport_config(mut self, config: TransportConfigOptions) -> Self {
        let transport_options = self.config.transport.transport_options.clone();
        self.config.transport =
            TransportConfig::from(config).with_transport_options(transport_options);
        self.config.sync_connect_timeout();
        self
    }

    /// Replace the connection-pool configuration as a reusable group.
    #[inline]
    pub fn pool_config(mut self, config: PoolConfigOptions) -> Self {
        self.config.pool = config.into();
        self
    }

    /// Replace the TLS configuration as a reusable group.
    #[inline]
    pub fn tls_config(mut self, config: TlsConfigOptions) -> Self {
        self.config.tls = config.into();
        self
    }

    /// Replace the protocol configuration as a reusable group.
    #[inline]
    pub fn protocol_config(mut self, config: ProtocolConfigOptions) -> Self {
        self.config.protocol = config.into();
        self.config.sync_connect_timeout();
        self
    }

    /// Replace the proxy configuration as a reusable group.
    #[inline]
    pub fn proxy_config(mut self, config: ProxyConfigOptions) -> Self {
        self.config.proxy = config.into();
        self
    }

    /// Use an explicit Tokio runtime for connection tasks and connection
    /// establishment.
    ///
    /// By default, `hpx` uses a lazily created process-wide runtime so a
    /// connection pool can be shared across caller runtimes. Supplying a
    /// handle keeps the client bound to the caller's runtime lifecycle
    /// instead, which is preferable for embedded services and tests.
    ///
    /// It also removes one cross-runtime hand-off per request. On a local
    /// HTTP/1 keep-alive benchmark (8 concurrent workers, 400k requests),
    /// binding to the caller's runtime measured ~13% higher throughput and
    /// ~13% lower p50 latency than the process-wide fallback runtime.
    pub fn runtime_handle(mut self, handle: tokio::runtime::Handle) -> Self {
        self.runtime_handle = Some(handle);
        self
    }

    /// Returns a [`Client`] that uses this [`ClientBuilder`] configuration.
    ///
    /// # Errors
    ///
    /// This method fails if a TLS backend cannot be initialized, or the resolver
    /// cannot load the system configuration.
    pub fn build(self) -> crate::Result<Client> {
        let runtime_handle = self.runtime_handle.clone();
        let mut config = self.config;

        if let Some(raw) = config.pending_user_agent {
            return Err(Error::builder(format!(
                "invalid user-agent header value: {raw}"
            )));
        }

        // Prepare proxies
        if config.proxy.auto_sys_proxy {
            config.proxy.proxies.push(ProxyMatcher::system());
        }

        // HTTP/3 (QUIC) shared state — created outside the `service` block so
        // it can also be stored in `Client` for test inspection.
        #[cfg(feature = "http3")]
        let alt_svc_cache = Arc::new(AltSvcCache::new());
        #[cfg(feature = "http3")]
        let h3_failure_tracker =
            Arc::new(H3FailureTracker::new(std::time::Duration::from_secs(60)));

        // Create base client service
        let service = {
            let tls_options = config.transport.transport_options.tls_options.take();
            // The maximum response header size bounds the header block of
            // every response, so it is applied to the protocol options.
            let max_response_header_size =
                config.protocol.timeout_options.max_response_header_size();

            #[cfg(feature = "http1")]
            let http1_options = {
                let mut options = config
                    .transport
                    .transport_options
                    .http1_options
                    .take()
                    .unwrap_or_default();
                if let Some(limit) = max_response_header_size {
                    options.h1_max_header_size = Some(limit);
                }
                Some(options)
            };

            #[cfg(feature = "http2")]
            let http2_options = {
                let mut options = config
                    .transport
                    .transport_options
                    .http2_options
                    .take()
                    .unwrap_or_default();
                if let Some(limit) = max_response_header_size {
                    options.max_header_list_size = Some(u32::try_from(limit).unwrap_or(u32::MAX));
                }
                Some(options)
            };

            let resolver = {
                let mut resolver: Arc<dyn Resolve> = match config.dns.dns_resolver {
                    Some(dns_resolver) => dns_resolver,
                    #[cfg(feature = "hickory-dns")]
                    None if config.dns.hickory_dns => Arc::new(HickoryDnsResolver::new()?),
                    None => Arc::new(GaiResolver::new()),
                };

                if !config.dns.dns_overrides.is_empty() {
                    resolver = Arc::new(DnsResolverWithOverrides::new(
                        resolver,
                        config.dns.dns_overrides,
                    ));
                }
                resolver
            };
            #[cfg(feature = "http3")]
            let quic_resolver = Arc::clone(&resolver);
            let resolver = DynResolver::new(resolver);

            // Snapshot the client's TLS settings for the QUIC path before the
            // TCP connector's `.with_tls` closure below moves `cert_store`,
            // `identity`, and `keylog` out of `config.tls`.
            #[cfg(feature = "http3")]
            let quic_tls_settings = crate::tls::quic::QuicTlsSettings::new(
                config.tls.cert_store.clone(),
                config.tls.identity.clone(),
                config.tls.cert_verification,
                config.tls.keylog.clone(),
                config.tls.tls_sni,
                config.tls.min_version,
                config.tls.max_version,
            );

            // Build connector
            let connector = Connector::builder(config.proxy.proxies.clone(), resolver)
                .timeout(config.transport.connect_timeout)
                .tls_info(config.tls.tls_info)
                .tls_options(tls_options)
                .verbose(config.transport.connection_verbose)
                .with_tls(|tls| {
                    let alpn_protocol = match config.protocol.http_version_pref {
                        HttpVersionPref::Http1 => Some(AlpnProtocol::HTTP1),
                        HttpVersionPref::Http2 => Some(AlpnProtocol::HTTP2),
                        _ => None,
                    };
                    tls.alpn_protocol(alpn_protocol)
                        .max_version(config.tls.max_version)
                        .min_version(config.tls.min_version)
                        .tls_sni(config.tls.tls_sni)
                        .verify_hostname(config.tls.verify_hostname)
                        .cert_verification(config.tls.cert_verification)
                        .cert_store(config.tls.cert_store)
                        .identity(config.tls.identity)
                        .keylog(config.tls.keylog)
                })
                .with_http(|http| {
                    http.enforce_http(false);
                    http.set_keepalive(config.transport.tcp_keepalive);
                    http.set_keepalive_interval(config.transport.tcp_keepalive_interval);
                    http.set_keepalive_retries(config.transport.tcp_keepalive_retries);
                    http.set_reuse_address(config.transport.tcp_reuse_address);
                    http.set_connect_options(config.transport.tcp_connect_options);
                    http.set_connect_timeout(config.transport.connect_timeout);
                    http.set_nodelay(config.transport.tcp_nodelay);
                    http.set_send_buffer_size(config.transport.tcp_send_buffer_size);
                    http.set_recv_buffer_size(config.transport.tcp_recv_buffer_size);
                    http.set_happy_eyeballs_timeout(config.transport.tcp_happy_eyeballs_timeout);
                    http.set_tcp_low_latency(config.transport.tcp_low_latency);
                    #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
                    http.set_tcp_user_timeout(config.transport.tcp_user_timeout);
                })
                .build(config.middleware.connector_layers)?;

            // Build client
            let executor = match runtime_handle {
                Some(handle) => TokioExecutor::from_handle(handle),
                None => TokioExecutor::new(),
            };
            let mut builder =
                HttpClient::builder(executor).connect_timeout(config.transport.connect_timeout);

            #[cfg(feature = "http1")]
            {
                builder = builder.http1_options(http1_options);
            }

            #[cfg(feature = "http2")]
            {
                builder = builder
                    .http2_options(http2_options)
                    .http2_only(matches!(
                        config.protocol.http_version_pref,
                        HttpVersionPref::Http2
                    ))
                    .http2_timer(TokioTimer::new());
            }

            // HTTP/3 (QUIC) connector wiring.
            //
            // When the caller supplies a `QuicConnector` via the
            // `__test_with_quic_connector` escape hatch (e.g., integration
            // tests with a custom root store trusting a self-signed cert),
            // pass it through to `HttpClient::Builder::h3_connector` verbatim.
            //
            // When `http_version_pref == HttpVersionPref::Http3`, set
            // `Ver::Http3` on the `HttpClient::Builder` so `connect_to`
            // routes through the `QuicConnector` instead of the TCP
            // connector. If no connector is wired in (neither test escape
            // hatch nor the production construction path), h3 requests fail
            // at runtime with `ErrorKind::UserUnsupportedVersion` ("HTTP/3
            // requested but no QuicConnector wired in") from the
            // `Ver::Http3` branch of `connect_to`.
            #[cfg(feature = "http3")]
            {
                if matches!(config.protocol.http_version_pref, HttpVersionPref::Http3) {
                    builder = builder.http3_only(true);
                }
                if let Some(quic_connector) = config.test_quic_connector.take() {
                    builder = builder.h3_connector(quic_connector);
                } else {
                    // Production construction path: always wire a QuicConnector
                    // when the `http3` feature is enabled so both `http3_only()`
                    // and `prefer_http3()` (Alt-Svc upgrade) can open QUIC.
                    // The QUIC path shares the client's TLS trust configuration
                    // (custom CAs, disabled verification, client auth, keylog,
                    // SNI) instead of silently using webpki roots.
                    let h3_opts = config.http3_options.clone().unwrap_or_default();
                    let transport_override = config.quic_config.take();
                    // QUIC runs over UDP, so it can only be carried by a
                    // SOCKS5 proxy that relays UDP. When the client's proxy
                    // configuration resolves to exactly one such proxy, the
                    // QUIC endpoint is built on top of its UDP relay.
                    #[cfg(all(feature = "socks", feature = "http3"))]
                    let socks5 = socks5_quic_proxy(&config.proxy.proxies);
                    #[cfg(all(feature = "socks", feature = "http3"))]
                    match crate::tls::quic::default_quic_connector_with_resolver(
                        &h3_opts,
                        quic_tls_settings,
                        transport_override,
                        socks5,
                        Some(quic_resolver.clone()),
                    ) {
                        Ok(conn) => builder = builder.h3_connector(conn),
                        Err(err) => {
                            tracing::warn!("failed to build QuicConnector: {err}");
                        }
                    }
                    #[cfg(all(feature = "http3", not(feature = "socks")))]
                    match crate::tls::quic::default_quic_connector_with_resolver(
                        &h3_opts,
                        quic_tls_settings,
                        transport_override,
                        Some(quic_resolver.clone()),
                    ) {
                        Ok(conn) => builder = builder.h3_connector(conn),
                        Err(err) => {
                            tracing::warn!("failed to build QuicConnector: {err}");
                        }
                    }
                }
                builder = builder.alt_svc_cache(alt_svc_cache.clone());
                builder = builder.h3_failure_tracker(h3_failure_tracker.clone());
                // The HTTP/3 path needs the proxy rules to detect requests
                // that would be proxied: QUIC has no proxy support, so those
                // requests must not be upgraded to h3.
                builder = builder.proxies(Arc::new(config.proxy.proxies.clone()));
            }

            builder
                .pool_timer(TokioTimer::new())
                .pool_idle_timeout(config.pool.idle_timeout)
                .pool_stale_after(config.pool.stale_after)
                .pool_max_idle_per_host(config.pool.max_idle_per_host)
                .pool_max_size(config.pool.max_size)
                .build(connector)
        };

        // Retain a clone of the underlying `HttpClient` so `Client::warm_up`
        // can prime the connection pool. The pool is shared (Arc) with the
        // service stack below, so warming here populates the same pool that
        // serves real requests.
        let warmup_client = Arc::new(service.clone());

        // Wire the pool's background prewarm.
        //
        // When an idle connection enters its prewarm window (the last tenth of
        // the configured stale-after window), the pool asks the client to
        // establish a replacement in the background. The replacement lands in
        // the idle list, so the next request to that origin never pays for a
        // cold connect.
        warmup_client.enable_prewarm();

        let service = service.map_err(Into::into as _);

        // Configured client service with layers
        let client = {
            #[cfg(feature = "cookies")]
            let service = ServiceBuilder::new()
                .layer(CookieServiceLayer::new(config.middleware.cookie_store))
                .service(service);

            let service = ServiceBuilder::new()
                .layer({
                    let policy = FollowRedirectPolicy::new(config.protocol.redirect_policy)
                        .with_referer(config.protocol.referer)
                        .with_https_only(config.protocol.https_only);
                    FollowRedirectLayer::with_policy(policy)
                })
                .service(service);

            #[cfg(any(
                feature = "gzip",
                feature = "zstd",
                feature = "brotli",
                feature = "deflate",
            ))]
            let service = ServiceBuilder::new()
                .layer(DecompressionLayer::new(config.middleware.accept_encoding))
                .service(service);

            let service = ServiceBuilder::new()
                .layer(ResponseRecoveryLayer::new(config.protocol.recoveries))
                .layer(ResponseBodyTimeoutLayer::new(
                    config.protocol.timeout_options,
                ))
                .layer(ConfigServiceLayer::new(
                    config.protocol.https_only,
                    config.headers,
                    config.orig_headers,
                ))
                .service(service);

            if config.middleware.layers.is_empty() {
                // The retry layer must wrap the request `Timeout` layer (and
                // the hooks) so that a timed-out attempt is visible to the
                // retry classifier and retried with a fresh timeout budget.
                if let Some(hooks) = config.middleware.hooks
                    && !hooks.is_empty()
                {
                    let service = ServiceBuilder::new()
                        .layer(RetryLayer::new(RetryPolicy::new(
                            config.protocol.retry_policy,
                        )))
                        .layer(TimeoutLayer::new(config.protocol.timeout_options))
                        .layer(super::super::layer::hooks::HooksLayer::new(hooks))
                        .service(service)
                        .map_err(error::map_timeout_to_request_error as fn(BoxError) -> BoxError);

                    ClientRef::Hooked(service)
                } else {
                    let service = ServiceBuilder::new()
                        .layer(RetryLayer::new(RetryPolicy::new(
                            config.protocol.retry_policy,
                        )))
                        .layer(TimeoutLayer::new(config.protocol.timeout_options))
                        .service(service)
                        .map_err(error::map_timeout_to_request_error as fn(BoxError) -> BoxError);

                    ClientRef::Standard(service)
                }
            } else {
                // Start with boxed service
                let mut service = BoxCloneSyncService::new(service);

                // Add hooks layer if present
                if let Some(hooks) = config.middleware.hooks
                    && !hooks.is_empty()
                {
                    let hooks_layer = super::super::layer::hooks::HooksLayer::new(hooks);
                    service = ServiceBuilder::new()
                        .layer(BoxCloneSyncServiceLayer::new(hooks_layer))
                        .service(service);
                }

                // Add custom layers
                let service = config
                    .middleware
                    .layers
                    .into_iter()
                    .fold(service, |service, layer| {
                        ServiceBuilder::new().layer(layer).service(service)
                    });

                let service = ServiceBuilder::new()
                    .layer(RetryLayer::new(RetryPolicy::new(
                        config.protocol.retry_policy,
                    )))
                    .layer(TimeoutLayer::new(config.protocol.timeout_options))
                    .service(service)
                    .map_err(error::map_timeout_to_request_error);

                ClientRef::Boxed(BoxCloneSyncService::new(service))
            }
        };

        Ok(Client {
            inner: Arc::new(client),
            http_pool: warmup_client,
            #[cfg(feature = "http3")]
            alt_svc_cache,
            #[cfg(feature = "http3")]
            h3_failure_tracker,
        })
    }

    // Higher-level options

    /// Sets the `User-Agent` header to be used by this client.
    ///
    /// # Example
    ///
    /// ```rust
    /// # async fn doc() -> hpx::Result<()> {
    /// // Name your user agent after your app?
    /// static APP_USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"),);
    ///
    /// let client = hpx::Client::builder().user_agent(APP_USER_AGENT).build()?;
    /// let res = client.get("https://www.rust-lang.org").send().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn user_agent<V>(mut self, value: V) -> Self
    where
        V: TryInto<HeaderValue>,
        V::Error: Into<http::Error>,
    {
        match value.try_into() {
            Ok(value) => {
                self.config.headers.insert(USER_AGENT, value);
            }
            Err(err) => {
                // Store the raw string so we can report the error at build()
                // time without polluting CoreConfig with an error field.
                self.config.pending_user_agent = Some(Cow::Owned(err.into().to_string()));
            }
        }
        self
    }

    /// Sets the default headers for every request.
    ///
    /// # Example
    ///
    /// ```rust
    /// use hpx::header;
    /// # async fn doc() -> hpx::Result<()> {
    /// let mut headers = header::HeaderMap::new();
    /// headers.insert("X-MY-HEADER", header::HeaderValue::from_static("value"));
    ///
    /// // Consider marking security-sensitive headers with `set_sensitive`.
    /// let mut auth_value = header::HeaderValue::from_static("secret");
    /// auth_value.set_sensitive(true);
    /// headers.insert(header::AUTHORIZATION, auth_value);
    ///
    /// // get a client builder
    /// let client = hpx::Client::builder().default_headers(headers).build()?;
    /// let res = client.get("https://www.rust-lang.org").send().await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Override the default headers:
    ///
    /// ```rust
    /// use hpx::header;
    /// # async fn doc() -> hpx::Result<()> {
    /// let mut headers = header::HeaderMap::new();
    /// headers.insert("X-MY-HEADER", header::HeaderValue::from_static("value"));
    ///
    /// // get a client builder
    /// let client = hpx::Client::builder().default_headers(headers).build()?;
    /// let res = client
    ///     .get("https://www.rust-lang.org")
    ///     .header("X-MY-HEADER", "new_value")
    ///     .send()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    #[inline]
    pub fn default_headers(mut self, headers: HeaderMap) -> Self {
        crate::util::replace_headers(&mut self.config.headers, headers);
        self
    }

    /// Sets the original headers for every request.
    #[inline]
    pub fn orig_headers(mut self, orig_headers: OrigHeaderMap) -> Self {
        self.config.orig_headers.extend(orig_headers);
        self
    }

    /// Enable a persistent cookie store for the client.
    ///
    /// Cookies received in responses will be preserved and included in
    /// additional requests.
    ///
    /// By default, no cookie store is used.
    ///
    /// # Optional
    ///
    /// This requires the optional `cookies` feature to be enabled.
    #[inline]
    #[cfg(feature = "cookies")]
    #[cfg_attr(docsrs, doc(cfg(feature = "cookies")))]
    pub fn cookie_store(mut self, enable: bool) -> Self {
        if enable {
            self.cookie_provider(Arc::new(cookie::Jar::default()))
        } else {
            self.config.middleware.cookie_store = None;
            self
        }
    }

    /// Set the persistent cookie store for the client.
    ///
    /// Cookies received in responses will be passed to this store, and
    /// additional requests will query this store for cookies.
    ///
    /// By default, no cookie store is used.
    ///
    /// # Optional
    ///
    /// This requires the optional `cookies` feature to be enabled.
    #[inline]
    #[cfg(feature = "cookies")]
    #[cfg_attr(docsrs, doc(cfg(feature = "cookies")))]
    pub fn cookie_provider<C>(mut self, cookie_store: C) -> Self
    where
        C: cookie::IntoCookieStore,
    {
        self.config.middleware.cookie_store = Some(cookie_store.into_cookie_store());
        self
    }

    /// Enable auto gzip decompression by checking the `Content-Encoding` response header.
    ///
    /// If auto gzip decompression is turned on:
    ///
    /// - When sending a request and if the request's headers do not already contain an
    ///   `Accept-Encoding` **and** `Range` values, the `Accept-Encoding` header is set to `gzip`.
    ///   The request body is **not** automatically compressed.
    /// - When receiving a response, if its headers contain a `Content-Encoding` value of `gzip`,
    ///   both `Content-Encoding` and `Content-Length` are removed from the headers' set. The
    ///   response body is automatically decompressed.
    ///
    /// If the `gzip` feature is turned on, the default option is enabled.
    ///
    /// # Optional
    ///
    /// This requires the optional `gzip` feature to be enabled
    #[inline]
    #[cfg(feature = "gzip")]
    #[cfg_attr(docsrs, doc(cfg(feature = "gzip")))]
    pub const fn gzip(mut self, enable: bool) -> Self {
        self.config.middleware.accept_encoding.gzip = enable;
        self
    }

    /// Enable auto brotli decompression by checking the `Content-Encoding` response header.
    ///
    /// If auto brotli decompression is turned on:
    ///
    /// - When sending a request and if the request's headers do not already contain an
    ///   `Accept-Encoding` **and** `Range` values, the `Accept-Encoding` header is set to `br`. The
    ///   request body is **not** automatically compressed.
    /// - When receiving a response, if its headers contain a `Content-Encoding` value of `br`, both
    ///   `Content-Encoding` and `Content-Length` are removed from the headers' set. The response
    ///   body is automatically decompressed.
    ///
    /// If the `brotli` feature is turned on, the default option is enabled.
    ///
    /// # Optional
    ///
    /// This requires the optional `brotli` feature to be enabled
    #[inline]
    #[cfg(feature = "brotli")]
    #[cfg_attr(docsrs, doc(cfg(feature = "brotli")))]
    pub const fn brotli(mut self, enable: bool) -> Self {
        self.config.middleware.accept_encoding.brotli = enable;
        self
    }

    /// Enable auto zstd decompression by checking the `Content-Encoding` response header.
    ///
    /// If auto zstd decompression is turned on:
    ///
    /// - When sending a request and if the request's headers do not already contain an
    ///   `Accept-Encoding` **and** `Range` values, the `Accept-Encoding` header is set to `zstd`.
    ///   The request body is **not** automatically compressed.
    /// - When receiving a response, if its headers contain a `Content-Encoding` value of `zstd`,
    ///   both `Content-Encoding` and `Content-Length` are removed from the headers' set. The
    ///   response body is automatically decompressed.
    ///
    /// If the `zstd` feature is turned on, the default option is enabled.
    ///
    /// # Optional
    ///
    /// This requires the optional `zstd` feature to be enabled
    #[inline]
    #[cfg(feature = "zstd")]
    #[cfg_attr(docsrs, doc(cfg(feature = "zstd")))]
    pub const fn zstd(mut self, enable: bool) -> Self {
        self.config.middleware.accept_encoding.zstd = enable;
        self
    }

    /// Enable auto deflate decompression by checking the `Content-Encoding` response header.
    ///
    /// If auto deflate decompression is turned on:
    ///
    /// - When sending a request and if the request's headers do not already contain an
    ///   `Accept-Encoding` **and** `Range` values, the `Accept-Encoding` header is set to
    ///   `deflate`. The request body is **not** automatically compressed.
    /// - When receiving a response, if it's headers contain a `Content-Encoding` value that equals
    ///   to `deflate`, both values `Content-Encoding` and `Content-Length` are removed from the
    ///   headers' set. The response body is automatically decompressed.
    ///
    /// If the `deflate` feature is turned on, the default option is enabled.
    ///
    /// # Optional
    ///
    /// This requires the optional `deflate` feature to be enabled
    #[inline]
    #[cfg(feature = "deflate")]
    #[cfg_attr(docsrs, doc(cfg(feature = "deflate")))]
    pub const fn deflate(mut self, enable: bool) -> Self {
        self.config.middleware.accept_encoding.deflate = enable;
        self
    }

    /// Disable auto response body zstd decompression.
    ///
    /// This method exists even if the optional `zstd` feature is not enabled.
    /// This can be used to ensure a `Client` doesn't use zstd decompression
    /// even if another dependency were to enable the optional `zstd` feature.
    #[inline]
    pub const fn no_zstd(self) -> Self {
        #[cfg(feature = "zstd")]
        {
            self.zstd(false)
        }

        #[cfg(not(feature = "zstd"))]
        {
            self
        }
    }

    /// Disable auto response body gzip decompression.
    ///
    /// This method exists even if the optional `gzip` feature is not enabled.
    /// This can be used to ensure a `Client` doesn't use gzip decompression
    /// even if another dependency were to enable the optional `gzip` feature.
    #[inline]
    pub const fn no_gzip(self) -> Self {
        #[cfg(feature = "gzip")]
        {
            self.gzip(false)
        }

        #[cfg(not(feature = "gzip"))]
        {
            self
        }
    }

    /// Disable auto response body brotli decompression.
    ///
    /// This method exists even if the optional `brotli` feature is not enabled.
    /// This can be used to ensure a `Client` doesn't use brotli decompression
    /// even if another dependency were to enable the optional `brotli` feature.
    #[inline]
    pub const fn no_brotli(self) -> Self {
        #[cfg(feature = "brotli")]
        {
            self.brotli(false)
        }

        #[cfg(not(feature = "brotli"))]
        {
            self
        }
    }

    /// Disable auto response body deflate decompression.
    ///
    /// This method exists even if the optional `deflate` feature is not enabled.
    /// This can be used to ensure a `Client` doesn't use deflate decompression
    /// even if another dependency were to enable the optional `deflate` feature.
    #[inline]
    pub const fn no_deflate(self) -> Self {
        #[cfg(feature = "deflate")]
        {
            self.deflate(false)
        }

        #[cfg(not(feature = "deflate"))]
        {
            self
        }
    }

    // Redirect options

    /// Set a `RedirectPolicy` for this client.
    ///
    /// Default will follow redirects up to a maximum of 10.
    ///
    /// This is a convenience method. For batch protocol configuration, see
    /// [`ProtocolConfigOptions`].
    #[inline]
    pub fn redirect(mut self, policy: redirect::Policy) -> Self {
        self.config.protocol.redirect_policy = policy;
        self
    }

    /// Enable or disable automatic setting of the `Referer` header.
    ///
    /// Default is `true`.
    ///
    /// This is a convenience method. For batch protocol configuration, see
    /// [`ProtocolConfigOptions`].
    #[inline]
    pub const fn referer(mut self, enable: bool) -> Self {
        self.config.protocol.referer = enable;
        self
    }

    // Retry options

    /// Set a request retry policy.
    ///
    /// This is a convenience method. For batch protocol configuration, see
    /// [`ProtocolConfigOptions`].
    pub fn retry(mut self, policy: retry::Policy) -> Self {
        self.config.protocol.retry_policy = policy;
        self
    }

    /// Set the maximum number of retries allowed for a single logical request.
    ///
    /// This is a convenience wrapper around
    /// [`retry::Policy::max_retries_per_request`] that preserves the rest of
    /// the currently configured retry policy.
    ///
    /// This is a convenience method. For batch protocol configuration, see
    /// [`ProtocolConfigOptions`].
    pub fn max_retries_per_request(mut self, max: u32) -> Self {
        self.config.protocol.retry_policy = self
            .config
            .protocol
            .retry_policy
            .max_retries_per_request(max);
        self
    }

    // Proxy options

    /// Enable automatic detection of system proxy settings from environment
    /// variables (`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`) and,
    /// when the `system-proxy` feature is active, OS-level proxy configuration.
    ///
    /// System proxy detection is **enabled by default**. Call this method to
    /// explicitly opt in (no-op if already enabled).
    ///
    /// This is a convenience method. For batch proxy configuration, see
    /// [`ProxyConfigOptions`].
    ///
    /// # Example
    /// ```
    /// let client = hpx::Client::builder().system_proxy().build().unwrap();
    /// ```
    #[inline]
    pub const fn system_proxy(mut self) -> Self {
        self.config.proxy.auto_sys_proxy = true;
        self
    }

    /// Add a `Proxy` to the list of proxies the `Client` will use.
    ///
    /// # Note
    ///
    /// Adding a proxy will disable the automatic usage of the "system" proxy.
    ///
    /// This is a convenience method. For batch proxy configuration, see
    /// [`ProxyConfigOptions`].
    ///
    /// # Example
    /// ```
    /// use hpx::{Client, Proxy};
    ///
    /// let proxy = Proxy::http("http://proxy:8080").unwrap();
    /// let client = Client::builder().proxy(proxy).build().unwrap();
    /// ```
    #[inline]
    pub fn proxy(mut self, proxy: Proxy) -> Self {
        self.config.proxy.proxies.push(proxy.into_matcher());
        self.config.proxy.auto_sys_proxy = false;
        self
    }

    /// Add every proxy rule described by the standard environment variables.
    ///
    /// The `HTTP_PROXY` / `http_proxy`, `HTTPS_PROXY` / `https_proxy` and
    /// `ALL_PROXY` / `all_proxy` variables are honoured with the usual
    /// precedence: plain HTTP goes through `HTTP_PROXY`, HTTPS goes through
    /// `HTTPS_PROXY`, and anything left over falls back to `ALL_PROXY`.
    /// `NO_PROXY` / `no_proxy` is applied as the exclusion list of every
    /// rule.
    ///
    /// # Note
    ///
    /// This disables the automatic usage of the "system" proxy, because the
    /// environment variables are already the source of truth here.
    ///
    /// # Example
    /// ```
    /// use hpx::Client;
    ///
    /// let client = Client::builder().proxies_from_env().build().unwrap();
    /// ```
    #[inline]
    pub fn proxies_from_env(mut self) -> Self {
        for proxy in crate::proxy::Proxy::from_env_all() {
            self.config.proxy.proxies.push(proxy.into_matcher());
        }
        self.config.proxy.auto_sys_proxy = false;
        self
    }

    /// Configure a proxy pool middleware for request-level proxy rotation.
    ///
    /// This middleware selects a proxy for each request based on the configured
    /// [`crate::proxy_pool::ProxyPoolStrategy`]. When this is set, automatic
    /// system proxy detection is disabled.
    #[inline]
    pub fn proxy_pool(mut self, pool: crate::proxy_pool::ProxyPool) -> Self {
        self.config
            .middleware
            .layers
            .push(BoxCloneSyncServiceLayer::new(pool.layer()));
        self.config.proxy.auto_sys_proxy = false;
        self
    }

    /// Clear all `Proxies`, so `Client` will use no proxy anymore.
    ///
    /// # Note
    /// To add a proxy exclusion list, use [crate::proxy::Proxy::no_proxy()]
    /// on all desired proxies instead.
    ///
    /// This also disables the automatic usage of the "system" proxy.
    ///
    /// This is a convenience method. For batch proxy configuration, see
    /// [`ProxyConfigOptions`].
    #[inline]
    pub fn no_proxy(mut self) -> Self {
        self.config.proxy.proxies.clear();
        self.config.proxy.auto_sys_proxy = false;
        self
    }

    // Timeout options

    /// Enables a request timeout.
    ///
    /// The timeout is applied from when the request starts connecting until the
    /// response body has finished.
    ///
    /// Default is no timeout.
    #[inline]
    pub const fn timeout(mut self, timeout: Duration) -> Self {
        self.config.protocol.timeout_options.total_timeout(timeout);
        self
    }

    /// Set a timeout for only the read phase of a `Client`.
    ///
    /// Default is `None`.
    #[inline]
    pub const fn read_timeout(mut self, timeout: Duration) -> Self {
        self.config.protocol.timeout_options.read_timeout(timeout);
        self
    }

    /// Set a timeout for only the connect phase of a `Client`.
    ///
    /// Default is `None`.
    ///
    /// This is a convenience method. For batch transport configuration, see
    /// [`TransportConfigOptions`].
    ///
    /// # Note
    ///
    /// This **requires** the futures be executed in a tokio runtime with
    /// a tokio timer enabled.
    #[inline]
    pub const fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.config.transport.connect_timeout = Some(timeout);
        self.config.sync_connect_timeout();
        self
    }

    /// Timeout for the entire request lifecycle (end-to-end).
    ///
    /// This is the global timeout covering all phases: DNS resolution,
    /// connection, request sending, and response body reading.
    ///
    /// Default is `None`.
    #[inline]
    pub const fn timeout_global(mut self, timeout: Option<Duration>) -> Self {
        self.config.protocol.timeout_options.timeout_global(timeout);
        self
    }

    /// Timeout for a single call attempt when following redirects.
    ///
    /// Resets after each redirect.
    ///
    /// Default is `None`.
    #[inline]
    pub const fn timeout_per_call(mut self, timeout: Option<Duration>) -> Self {
        self.config
            .protocol
            .timeout_options
            .timeout_per_call(timeout);
        self
    }

    /// Timeout for DNS resolution.
    ///
    /// Default is `None`.
    #[inline]
    pub const fn timeout_resolve(mut self, timeout: Option<Duration>) -> Self {
        self.config
            .protocol
            .timeout_options
            .timeout_resolve(timeout);
        self
    }

    /// Timeout for sending request headers (not the body).
    ///
    /// Default is `None`.
    #[inline]
    pub const fn timeout_send_request(mut self, timeout: Option<Duration>) -> Self {
        self.config
            .protocol
            .timeout_options
            .timeout_send_request(timeout);
        self
    }

    /// Timeout for awaiting a `100 Continue` response.
    ///
    /// Default is 1 second.
    #[inline]
    pub const fn timeout_await_100(mut self, timeout: Option<Duration>) -> Self {
        self.config
            .protocol
            .timeout_options
            .timeout_await_100(timeout);
        self
    }

    /// Timeout for sending the request body.
    ///
    /// Default is `None`.
    #[inline]
    pub const fn timeout_send_body(mut self, timeout: Option<Duration>) -> Self {
        self.config
            .protocol
            .timeout_options
            .timeout_send_body(timeout);
        self
    }

    /// Timeout for receiving response headers (not the body).
    ///
    /// Default is `None`.
    #[inline]
    pub const fn timeout_recv_response(mut self, timeout: Option<Duration>) -> Self {
        self.config
            .protocol
            .timeout_options
            .timeout_recv_response(timeout);
        self
    }

    /// Timeout for receiving the response body.
    ///
    /// Default is `None`.
    #[inline]
    pub const fn timeout_recv_body(mut self, timeout: Option<Duration>) -> Self {
        self.config
            .protocol
            .timeout_options
            .timeout_recv_body(timeout);
        self
    }

    /// Set the maximum size of HTTP response headers in bytes.
    ///
    /// This protects against servers sending unreasonably large response
    /// headers: a response whose header block exceeds the limit is rejected
    /// instead of being buffered.
    ///
    /// Default is no limit, which leaves the header block bounded by the
    /// protocol's own read buffer. Set to `Some(size)` to enable the limit.
    #[inline]
    pub const fn max_response_header_size(mut self, size: Option<usize>) -> Self {
        self.config
            .protocol
            .timeout_options
            .set_max_response_header_size(size);
        self
    }

    /// Set whether connections should emit verbose logs.
    ///
    /// Enabling this option will emit [log][] messages at the `TRACE` level
    /// for read and write operations on connections.
    ///
    /// This is a convenience method. For batch transport configuration, see
    /// [`TransportConfigOptions`].
    ///
    /// [log]: https://crates.io/crates/log
    #[inline]
    pub const fn connection_verbose(mut self, verbose: bool) -> Self {
        self.config.transport.connection_verbose = verbose;
        self
    }

    // HTTP options

    /// Set an optional timeout for idle sockets being kept-alive.
    ///
    /// Pass `None` to disable timeout.
    ///
    /// Default is 90 seconds.
    ///
    /// This is a convenience method. For batch pool configuration, see
    /// [`PoolConfigOptions`].
    #[inline]
    pub fn pool_idle_timeout<D>(mut self, val: D) -> Self
    where
        D: Into<Option<Duration>>,
    {
        self.config.pool.idle_timeout = val.into();
        self
    }

    /// Reject idle connections older than `stale_after` at checkout time.
    ///
    /// A server or NAT can silently drop an idle socket long before the pool's
    /// idle timeout, and `is_open()` cannot detect that without a probe. Setting
    /// this bound makes the pool retire those half-open connections instead of
    /// handing them to a request that would then fail or stall. Pass `None`
    /// (the default) to keep the legacy `idle_timeout`-only behaviour.
    ///
    /// A configured bound also enables background prewarming: when an idle
    /// connection enters the last tenth of its retirement window, the client
    /// establishes a replacement so the next request does not pay for a cold
    /// connect.
    ///
    /// This is not part of the `hft` or `stealth` presets: those are
    /// compile-time feature bundles, whereas this is a per-client runtime
    /// setting.
    #[inline]
    pub fn pool_stale_after<D>(mut self, val: D) -> Self
    where
        D: Into<Option<Duration>>,
    {
        self.config.pool.stale_after = val.into();
        self
    }

    /// Sets the maximum idle connection per host allowed in the pool.
    ///
    /// This is a convenience method. For batch pool configuration, see
    /// [`PoolConfigOptions`].
    #[inline]
    pub const fn pool_max_idle_per_host(mut self, max: usize) -> Self {
        self.config.pool.max_idle_per_host = max;
        self
    }

    /// Sets the maximum number of connections in the pool.
    ///
    /// This is a convenience method. For batch pool configuration, see
    /// [`PoolConfigOptions`].
    #[inline]
    pub const fn pool_max_size(mut self, max: u32) -> Self {
        self.config.pool.max_size = NonZeroU32::new(max);
        self
    }

    /// Restrict the Client to be used with HTTPS only requests.
    ///
    /// Defaults to false.
    ///
    /// This is a convenience method. For batch protocol configuration, see
    /// [`ProtocolConfigOptions`].
    #[inline]
    pub const fn https_only(mut self, enabled: bool) -> Self {
        self.config.protocol.https_only = enabled;
        self
    }

    /// Only use HTTP/1.
    #[inline]
    pub const fn http1_only(mut self) -> Self {
        self.config.protocol.http_version_pref = HttpVersionPref::Http1;
        self
    }

    /// Only use HTTP/2.
    #[inline]
    pub const fn http2_only(mut self) -> Self {
        self.config.protocol.http_version_pref = HttpVersionPref::Http2;
        self
    }

    /// Sets the HTTP/1 options for the client.
    #[cfg(feature = "http1")]
    #[inline]
    pub const fn http1_options(mut self, options: Http1Options) -> Self {
        *self.config.transport.transport_options.http1_options_mut() = Some(options);
        self
    }

    /// Set the maximum number of HTTP/1 dispatcher iterations per poll cycle.
    ///
    /// This bounds how many pipelined HTTP/1 exchanges are processed before the
    /// task yields back to the runtime scheduler.
    #[cfg(feature = "http1")]
    #[inline]
    pub fn max_poll_iterations(mut self, max_iterations: usize) -> Self {
        assert!(
            max_iterations > 0,
            "max_poll_iterations must be greater than zero"
        );

        let mut options = self
            .config
            .transport
            .transport_options
            .http1_options
            .take()
            .unwrap_or_default();
        options.h1_max_poll_iterations = Some(max_iterations);
        *self.config.transport.transport_options.http1_options_mut() = Some(options);
        self
    }

    /// Sets the HTTP/2 options for the client.
    #[cfg(feature = "http2")]
    #[inline]
    pub fn http2_options(mut self, options: Http2Options) -> Self {
        *self.config.transport.transport_options.http2_options_mut() = Some(options);
        self
    }

    // TCP options

    /// Set whether sockets have `TCP_NODELAY` enabled.
    ///
    /// Default is `true`.
    ///
    /// This is a convenience method. For batch transport configuration, see
    /// [`TransportConfigOptions`].
    #[inline]
    pub const fn tcp_nodelay(mut self, enabled: bool) -> Self {
        self.config.transport.tcp_nodelay = enabled;
        self
    }

    /// Set whether sockets have `SO_KEEPALIVE` set with the supplied duration.
    ///
    /// If `None`, the option will not be set.
    ///
    /// Default is 15 seconds.
    ///
    /// This is a convenience method. For batch transport configuration, see
    /// [`TransportConfigOptions`].
    #[inline]
    pub fn tcp_keepalive<D>(mut self, val: D) -> Self
    where
        D: Into<Option<Duration>>,
    {
        self.config.transport.tcp_keepalive = val.into();
        self
    }

    /// Set that all sockets have `SO_KEEPALIVE` set with the supplied interval.
    ///
    /// If `None`, the option will not be set.
    ///
    /// Default is 15 seconds.
    ///
    /// This is a convenience method. For batch transport configuration, see
    /// [`TransportConfigOptions`].
    #[inline]
    pub fn tcp_keepalive_interval<D>(mut self, val: D) -> Self
    where
        D: Into<Option<Duration>>,
    {
        self.config.transport.tcp_keepalive_interval = val.into();
        self
    }

    /// Set that all sockets have `SO_KEEPALIVE` set with the supplied retry count.
    ///
    /// If `None`, the option will not be set.
    ///
    /// Default is 3 retries.
    ///
    /// This is a convenience method. For batch transport configuration, see
    /// [`TransportConfigOptions`].
    #[inline]
    pub fn tcp_keepalive_retries<C>(mut self, retries: C) -> Self
    where
        C: Into<Option<u32>>,
    {
        self.config.transport.tcp_keepalive_retries = retries.into();
        self
    }

    /// Set that all sockets have `TCP_USER_TIMEOUT` set with the supplied duration.
    ///
    /// This option controls how long transmitted data may remain unacknowledged before
    /// the connection is force-closed.
    ///
    /// If `None`, the option will not be set.
    ///
    /// Default is 30 seconds.
    ///
    /// This is a convenience method. For batch transport configuration, see
    /// [`TransportConfigOptions`].
    #[inline]
    #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
    #[cfg_attr(
        docsrs,
        doc(cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux")))
    )]
    pub fn tcp_user_timeout<D>(mut self, val: D) -> Self
    where
        D: Into<Option<Duration>>,
    {
        self.config.transport.tcp_user_timeout = val.into();
        self
    }

    /// Set whether sockets have `SO_REUSEADDR` enabled.
    ///
    /// This is a convenience method. For batch transport configuration, see
    /// [`TransportConfigOptions`].
    #[inline]
    pub const fn tcp_reuse_address(mut self, enabled: bool) -> Self {
        self.config.transport.tcp_reuse_address = enabled;
        self
    }

    /// Enable Linux low-latency socket tuning for HFT-style clients.
    ///
    /// Configures `SO_BUSY_POLL`, `SO_INCOMING_CPU`, `SO_PRIORITY` and
    /// `TCP_QUICKACK` on the TCP socket before `connect(2)`. All options are
    /// opt-in and validated on connect; on non-Linux targets the profile is a
    /// portable no-op. To re-arm `TCP_QUICKACK` after every read, wrap the raw
    /// stream in [`crate::QuickAckRead`] in a custom connector layer.
    ///
    /// This is not part of the `hft` or `stealth` presets: those are compile-time
    /// feature bundles, whereas this is a per-client runtime setting.
    ///
    /// # Example
    ///
    /// ```rust
    /// use hpx::{Client, TcpTuning};
    ///
    /// let tuning = TcpTuning::new().with_busy_poll_us(50).with_quickack(true);
    /// let client = Client::builder().tcp_low_latency(tuning).build()?;
    /// # Ok::<(), hpx::Error>(())
    /// ```
    #[inline]
    pub const fn tcp_low_latency(mut self, tuning: TcpTuning) -> Self {
        self.config.transport.tcp_low_latency = tuning;
        self
    }

    /// Sets the size of the TCP send buffer on this client socket.
    ///
    /// On most operating systems, this sets the `SO_SNDBUF` socket option.
    ///
    /// This is a convenience method. For batch transport configuration, see
    /// [`TransportConfigOptions`].
    #[inline]
    pub fn tcp_send_buffer_size<S>(mut self, size: S) -> Self
    where
        S: Into<Option<usize>>,
    {
        self.config.transport.tcp_send_buffer_size = size.into();
        self
    }

    /// Sets the size of the TCP receive buffer on this client socket.
    ///
    /// On most operating systems, this sets the `SO_RCVBUF` socket option.
    ///
    /// This is a convenience method. For batch transport configuration, see
    /// [`TransportConfigOptions`].
    #[inline]
    pub fn tcp_recv_buffer_size<S>(mut self, size: S) -> Self
    where
        S: Into<Option<usize>>,
    {
        self.config.transport.tcp_recv_buffer_size = size.into();
        self
    }

    /// Set timeout for [RFC 6555 (Happy Eyeballs)][RFC 6555] algorithm.
    ///
    /// If hostname resolves to both IPv4 and IPv6 addresses and connection
    /// cannot be established using preferred address family before timeout
    /// elapses, then connector will in parallel attempt connection using other
    /// address family.
    ///
    /// If `None`, parallel connection attempts are disabled.
    ///
    /// Default is 300 milliseconds.
    ///
    /// This is a convenience method. For batch transport configuration, see
    /// [`TransportConfigOptions`].
    ///
    /// [RFC 6555]: https://tools.ietf.org/html/rfc6555
    #[inline]
    pub fn tcp_happy_eyeballs_timeout<D>(mut self, val: D) -> Self
    where
        D: Into<Option<Duration>>,
    {
        self.config.transport.tcp_happy_eyeballs_timeout = val.into();
        self
    }

    /// Bind to a local IP Address.
    ///
    /// # Example
    ///
    /// ```
    /// use std::net::IpAddr;
    /// let local_addr = IpAddr::from([12, 4, 1, 8]);
    /// let client = hpx::Client::builder()
    ///     .local_address(local_addr)
    ///     .build()
    ///     .unwrap();
    /// ```
    #[inline]
    pub fn local_address<T>(mut self, addr: T) -> Self
    where
        T: Into<Option<IpAddr>>,
    {
        self.config
            .transport
            .tcp_connect_options
            .set_local_address(addr.into());
        self
    }

    /// Set that all sockets are bound to the configured IPv4 or IPv6 address (depending on host's
    /// preferences) before connection.
    ///
    ///  # Example
    /// ///
    /// ```
    /// use std::net::{Ipv4Addr, Ipv6Addr};
    /// let ipv4 = Ipv4Addr::new(127, 0, 0, 1);
    /// let ipv6 = Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 1);
    /// let client = hpx::Client::builder()
    ///     .local_addresses(ipv4, ipv6)
    ///     .build()
    ///     .unwrap();
    /// ```
    #[inline]
    pub fn local_addresses<V4, V6>(mut self, ipv4: V4, ipv6: V6) -> Self
    where
        V4: Into<Option<Ipv4Addr>>,
        V6: Into<Option<Ipv6Addr>>,
    {
        self.config
            .transport
            .tcp_connect_options
            .set_local_addresses(ipv4, ipv6);
        self
    }

    /// Bind connections only on the specified network interface.
    ///
    /// This option is only available on the following operating systems:
    ///
    /// - Android
    /// - Fuchsia
    /// - Linux,
    /// - macOS and macOS-like systems (iOS, tvOS, watchOS and visionOS)
    /// - Solaris and illumos
    ///
    /// On Android, Linux, and Fuchsia, this uses the
    /// [`SO_BINDTODEVICE`][man-7-socket] socket option. On macOS and macOS-like
    /// systems, Solaris, and illumos, this instead uses the [`IP_BOUND_IF` and
    /// `IPV6_BOUND_IF`][man-7p-ip] socket options (as appropriate).
    ///
    /// Note that connections will fail if the provided interface name is not a
    /// network interface that currently exists when a connection is established.
    ///
    /// # Example
    ///
    /// ```
    /// # fn doc() -> Result<(), hpx::Error> {
    /// let interface = "lo";
    /// let client = hpx::Client::builder().interface(interface).build()?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// [man-7-socket]: https://man7.org/linux/man-pages/man7/socket.7.html
    /// [man-7p-ip]: https://docs.oracle.com/cd/E86824_01/html/E54777/ip-7p.html
    #[inline]
    #[cfg(any(
        target_os = "android",
        target_os = "fuchsia",
        target_os = "illumos",
        target_os = "ios",
        target_os = "linux",
        target_os = "macos",
        target_os = "solaris",
        target_os = "tvos",
        target_os = "visionos",
        target_os = "watchos",
    ))]
    #[cfg_attr(
        docsrs,
        doc(cfg(any(
            target_os = "android",
            target_os = "fuchsia",
            target_os = "illumos",
            target_os = "ios",
            target_os = "linux",
            target_os = "macos",
            target_os = "solaris",
            target_os = "tvos",
            target_os = "visionos",
            target_os = "watchos",
        )))
    )]
    pub fn interface<T>(mut self, interface: T) -> Self
    where
        T: Into<std::borrow::Cow<'static, str>>,
    {
        self.config
            .transport
            .tcp_connect_options
            .set_interface(interface);
        self
    }

    // TLS options

    /// Sets the identity to be used for client certificate authentication.
    ///
    /// This is a convenience method. For batch TLS configuration, see
    /// [`TlsConfigOptions`].
    #[inline]
    pub fn identity(mut self, identity: Identity) -> Self {
        self.config.tls.identity = Some(identity);
        self
    }

    /// Sets the verify certificate store for the client.
    ///
    /// This method allows you to specify a custom verify certificate store to be used
    /// for TLS connections. By default, the system's verify certificate store is used.
    ///
    /// This is a convenience method. For batch TLS configuration, see
    /// [`TlsConfigOptions`].
    #[inline]
    pub fn cert_store(mut self, store: CertStore) -> Self {
        self.config.tls.cert_store = store;
        self
    }

    /// Controls the use of certificate validation.
    ///
    /// Defaults to `true`.
    ///
    /// # Warning
    ///
    /// You should think very carefully before using this method. If
    /// invalid certificates are trusted, *any* certificate for *any* site
    /// will be trusted for use. This includes expired certificates. This
    /// introduces significant vulnerabilities, and should only be used
    /// as a last resort.
    ///
    /// This is a convenience method. For batch TLS configuration, see
    /// [`TlsConfigOptions`].
    #[inline]
    pub const fn cert_verification(mut self, cert_verification: bool) -> Self {
        self.config.tls.cert_verification = cert_verification;
        self
    }

    /// Configures the use of hostname verification when connecting.
    ///
    /// Defaults to `true`.
    /// # Warning
    ///
    /// You should think very carefully before you use this method. If hostname verification is not
    /// used, *any* valid certificate for *any* site will be trusted for use from any other. This
    /// introduces a significant vulnerability to man-in-the-middle attacks.
    ///
    /// This is a convenience method. For batch TLS configuration, see
    /// [`TlsConfigOptions`].
    #[inline]
    pub const fn verify_hostname(mut self, verify_hostname: bool) -> Self {
        self.config.tls.verify_hostname = verify_hostname;
        self
    }

    /// Configures the use of Server Name Indication (SNI) when connecting.
    ///
    /// Defaults to `true`.
    ///
    /// This is a convenience method. For batch TLS configuration, see
    /// [`TlsConfigOptions`].
    #[inline]
    pub const fn tls_sni(mut self, tls_sni: bool) -> Self {
        self.config.tls.tls_sni = tls_sni;
        self
    }

    /// Configures TLS key logging for the client.
    ///
    /// This is a convenience method. For batch TLS configuration, see
    /// [`TlsConfigOptions`].
    #[inline]
    pub fn keylog(mut self, keylog: KeyLog) -> Self {
        self.config.tls.keylog = Some(keylog);
        self
    }

    /// Set the minimum required TLS version for connections.
    ///
    /// By default the TLS backend's own default is used.
    ///
    /// This is a convenience method. For batch TLS configuration, see
    /// [`TlsConfigOptions`].
    #[inline]
    pub const fn min_tls_version(mut self, version: TlsVersion) -> Self {
        self.config.tls.min_version = Some(version);
        self
    }

    /// Set the maximum allowed TLS version for connections.
    ///
    /// By default there's no maximum.
    ///
    /// This is a convenience method. For batch TLS configuration, see
    /// [`TlsConfigOptions`].
    #[inline]
    pub const fn max_tls_version(mut self, version: TlsVersion) -> Self {
        self.config.tls.max_version = Some(version);
        self
    }

    /// Add TLS information as `TlsInfo` extension to responses.
    ///
    /// # Optional
    ///
    /// feature to be enabled.
    ///
    /// This is a convenience method. For batch TLS configuration, see
    /// [`TlsConfigOptions`].
    #[inline]
    pub const fn tls_info(mut self, tls_info: bool) -> Self {
        self.config.tls.tls_info = tls_info;
        self
    }

    /// Sets the TLS options for the client.
    #[inline]
    pub fn tls_options(mut self, options: TlsOptions) -> Self {
        *self.config.transport.transport_options.tls_options_mut() = Some(options);
        self
    }

    // DNS options

    /// Disables the hickory-dns async resolver.
    ///
    /// This method exists even if the optional `hickory-dns` feature is not enabled.
    /// This can be used to ensure a `Client` doesn't use the hickory-dns async resolver
    /// even if another dependency were to enable the optional `hickory-dns` feature.
    #[inline]
    #[cfg(feature = "hickory-dns")]
    #[cfg_attr(docsrs, doc(cfg(feature = "hickory-dns")))]
    pub const fn no_hickory_dns(mut self) -> Self {
        self.config.dns.hickory_dns = false;
        self
    }

    /// Override DNS resolution for specific domains to a particular IP address.
    ///
    /// Warning
    ///
    /// Since the DNS protocol has no notion of ports, if you wish to send
    /// traffic to a particular port you must include this port in the URI
    /// itself, any port in the overridden addr will be ignored and traffic sent
    /// to the conventional port for the given scheme (e.g. 80 for http).
    #[inline]
    pub fn resolve<D>(self, domain: D, addr: SocketAddr) -> Self
    where
        D: Into<Cow<'static, str>>,
    {
        self.resolve_to_addrs(domain, std::iter::once(addr))
    }

    /// Override DNS resolution for specific domains to particular IP addresses.
    ///
    /// Warning
    ///
    /// Since the DNS protocol has no notion of ports, if you wish to send
    /// traffic to a particular port you must include this port in the URI
    /// itself, any port in the overridden addresses will be ignored and traffic sent
    /// to the conventional port for the given scheme (e.g. 80 for http).
    #[inline]
    pub fn resolve_to_addrs<D, A>(mut self, domain: D, addrs: A) -> Self
    where
        D: Into<Cow<'static, str>>,
        A: IntoIterator<Item = SocketAddr>,
    {
        self.config
            .dns
            .dns_overrides
            .insert(domain.into(), addrs.into_iter().collect());
        self
    }

    /// Override the DNS resolver implementation.
    ///
    /// Pass any type implementing `IntoResolve`.
    /// Overrides for specific names passed to `resolve` and `resolve_to_addrs` will
    /// still be applied on top of this resolver.
    #[inline]
    pub fn dns_resolver<R>(mut self, resolver: R) -> Self
    where
        R: IntoResolve,
    {
        self.config.dns.dns_resolver = Some(resolver.into_resolve());
        self
    }

    // Hooks options

    /// Adds lifecycle hooks to the client.
    ///
    /// Hooks allow you to execute custom logic at different stages of the
    /// request lifecycle, such as before sending a request or after receiving
    /// a response.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use std::sync::Arc;
    ///
    /// use hpx::hooks::{Hooks, LoggingHook};
    ///
    /// let hooks = Hooks::builder()
    ///     .before_request(Arc::new(LoggingHook::new()))
    ///     .build();
    ///
    /// let client = hpx::Client::builder().hooks(hooks).build().unwrap();
    /// ```
    #[inline]
    pub fn hooks(mut self, hooks: super::super::layer::hooks::Hooks) -> Self {
        self.config.middleware.hooks = Some(hooks);
        self
    }

    /// Adds response recovery hooks to the client.
    #[inline]
    pub fn recoveries(mut self, recoveries: super::super::layer::recovery::Recoveries) -> Self {
        self.config.protocol.recoveries = recoveries;
        self
    }

    /// Adds a before-request hook using a closure.
    ///
    /// This is a convenience method for adding simple request hooks without
    /// implementing the `BeforeRequestHook` trait manually.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use hpx::header;
    ///
    /// let client = hpx::Client::builder()
    ///     .on_request(|req| {
    ///         req.headers_mut().insert(
    ///             header::HeaderName::from_static("x-custom"),
    ///             header::HeaderValue::from_static("value"),
    ///         );
    ///         Ok(())
    ///     })
    ///     .build()
    ///     .unwrap();
    /// ```
    #[inline]
    pub fn on_request<F>(mut self, hook: F) -> Self
    where
        F: Fn(&mut http::Request<Body>) -> Result<(), Error> + Send + Sync + 'static,
    {
        let hooks = self
            .config
            .middleware
            .hooks
            .get_or_insert_with(super::super::layer::hooks::Hooks::new);

        // Create a wrapper struct to implement BeforeRequestHook
        struct ClosureHook<F>(F);

        impl<F> super::super::layer::hooks::BeforeRequestHook for ClosureHook<F>
        where
            F: Fn(&mut http::Request<Body>) -> Result<(), Error> + Send + Sync,
        {
            fn on_request(&self, request: &mut http::Request<Body>) -> Result<(), Error> {
                (self.0)(request)
            }
        }

        hooks.before_request.push(Arc::new(ClosureHook(hook)));
        self
    }

    /// Adds an after-response hook using a closure.
    ///
    /// This is a convenience method for adding simple response hooks without
    /// implementing the `AfterResponseHook` trait manually.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use http::StatusCode;
    ///
    /// let client = hpx::Client::builder()
    ///     .on_response(|status, _headers| {
    ///         println!("Response status: {}", status);
    ///         Ok(())
    ///     })
    ///     .build()
    ///     .unwrap();
    /// ```
    #[inline]
    pub fn on_response<F>(mut self, hook: F) -> Self
    where
        F: Fn(http::StatusCode, &http::HeaderMap) -> Result<(), Error> + Send + Sync + 'static,
    {
        let hooks = self
            .config
            .middleware
            .hooks
            .get_or_insert_with(super::super::layer::hooks::Hooks::new);

        // Create a wrapper struct to implement AfterResponseHook
        struct ClosureHook<F>(F);

        impl<F> super::super::layer::hooks::AfterResponseHook for ClosureHook<F>
        where
            F: Fn(http::StatusCode, &http::HeaderMap) -> Result<(), Error> + Send + Sync,
        {
            fn on_response(
                &self,
                status: http::StatusCode,
                headers: &http::HeaderMap,
            ) -> Result<(), Error> {
                (self.0)(status, headers)
            }
        }

        hooks.after_response.push(Arc::new(ClosureHook(hook)));
        self
    }

    /// Adds a status-based response recovery hook using a closure.
    #[inline]
    pub fn on_status<F, Fut>(mut self, status: http::StatusCode, hook: F) -> Self
    where
        F: Fn(super::super::layer::recovery::StatusRecoveryContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<http::Request<Body>>, Error>> + Send + 'static,
    {
        struct ClosureHook<F>(F);

        impl<F, Fut> super::super::layer::recovery::OnStatusHook for ClosureHook<F>
        where
            F: Fn(super::super::layer::recovery::StatusRecoveryContext) -> Fut
                + Send
                + Sync
                + 'static,
            Fut: Future<Output = Result<Option<http::Request<Body>>, Error>> + Send + 'static,
        {
            fn on_status(
                &self,
                context: super::super::layer::recovery::StatusRecoveryContext,
            ) -> futures_util::future::BoxFuture<'static, Result<Option<http::Request<Body>>, Error>>
            {
                (self.0)(context).boxed()
            }
        }

        self.config
            .protocol
            .recoveries
            .push_hook(status, Arc::new(ClosureHook(hook)));
        self
    }

    // Tower middleware options

    /// Adds a new Tower [`Layer`](https://docs.rs/tower/latest/tower/trait.Layer.html) to the
    /// request [`Service`](https://docs.rs/tower/latest/tower/trait.Service.html) which is responsible
    /// for request processing.
    ///
    /// Each subsequent invocation of this function will wrap previous layers.
    ///
    /// If configured, the `timeout` will be the outermost layer.
    ///
    /// Example usage:
    /// ```
    /// use std::time::Duration;
    ///
    /// let client = hpx::Client::builder()
    ///     .timeout(Duration::from_millis(200))
    ///     .layer(tower::timeout::TimeoutLayer::new(Duration::from_millis(50)))
    ///     .build()
    ///     .unwrap();
    /// ```
    #[inline]
    pub fn layer<L>(mut self, layer: L) -> Self
    where
        L: Layer<BoxedClientService> + Clone + Send + Sync + 'static,
        L::Service: Service<
                http::Request<Body>,
                Response = http::Response<super::super::ClientResponseBody>,
                Error = BoxError,
            > + Clone
            + Send
            + Sync
            + 'static,
        <L::Service as Service<http::Request<Body>>>::Future: Send + 'static,
    {
        let layer = BoxCloneSyncServiceLayer::new(layer);
        self.config.middleware.layers.push(layer);
        self
    }

    /// Adds a new Tower [`Layer`](https://docs.rs/tower/latest/tower/trait.Layer.html) to the
    /// base connector [`Service`](https://docs.rs/tower/latest/tower/trait.Service.html) which
    /// is responsible for connection establishment.a
    ///
    /// Each subsequent invocation of this function will wrap previous layers.
    ///
    /// If configured, the `connect_timeout` will be the outermost layer.
    ///
    /// Example usage:
    /// ```
    /// use std::time::Duration;
    ///
    /// let client = hpx::Client::builder()
    ///     // resolved to outermost layer, meaning while we are waiting on concurrency limit
    ///     .connect_timeout(Duration::from_millis(200))
    ///     // underneath the concurrency check, so only after concurrency limit lets us through
    ///     .connector_layer(tower::timeout::TimeoutLayer::new(Duration::from_millis(50)))
    ///     .connector_layer(tower::limit::concurrency::ConcurrencyLimitLayer::new(2))
    ///     .build()
    ///     .unwrap();
    /// ```
    #[inline]
    pub fn connector_layer<L>(mut self, layer: L) -> Self
    where
        L: Layer<BoxedConnectorService> + Clone + Send + Sync + 'static,
        L::Service:
            Service<Unnameable, Response = Conn, Error = BoxError> + Clone + Send + Sync + 'static,
        <L::Service as Service<Unnameable>>::Future: Send + 'static,
    {
        let layer = BoxCloneSyncServiceLayer::new(layer);
        self.config.middleware.connector_layers.push(layer);
        self
    }

    // Auth options

    /// Adds authentication to the client using the specified method.
    ///
    /// The auth layer is added as a Tower middleware that automatically
    /// injects authentication headers into every request.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use hpx::auth::AuthMethod;
    ///
    /// let client = hpx::Client::builder()
    ///     .auth(AuthMethod::bearer("my-secret-token"))
    ///     .build()
    ///     .unwrap();
    /// ```
    #[inline]
    #[cfg(feature = "auth")]
    #[cfg_attr(docsrs, doc(cfg(feature = "auth")))]
    pub fn auth(mut self, auth: super::super::layer::auth::AuthMethod) -> Self {
        self.config
            .middleware
            .layers
            .push(BoxCloneSyncServiceLayer::new(
                super::super::layer::auth::AuthLayer::new(auth),
            ));
        self
    }

    // Circuit Breaker options

    /// Adds a circuit breaker middleware to the client.
    ///
    /// When the circuit is open (after `failure_threshold` consecutive failures),
    /// all requests fail fast without making network calls.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use std::time::Duration;
    ///
    /// use hpx::circuit_breaker::CircuitBreakerConfig;
    ///
    /// let client = hpx::Client::builder()
    ///     .circuit_breaker(CircuitBreakerConfig::new(5).recovery_timeout(Duration::from_secs(30)))
    ///     .build()
    ///     .unwrap();
    /// ```
    #[inline]
    pub fn circuit_breaker(
        mut self,
        config: super::super::layer::circuit_breaker::CircuitBreakerConfig,
    ) -> Self {
        self.config
            .middleware
            .layers
            .push(BoxCloneSyncServiceLayer::new(
                super::super::layer::circuit_breaker::CircuitBreakerLayer::new(config),
            ));
        self
    }

    // TLS/HTTP2 emulation options

    /// Configures the client builder to emulate the specified HTTP context.
    ///
    /// This method sets the necessary headers, HTTP/1 and HTTP/2 options configurations, and  TLS
    /// options config to use the specified HTTP context. It allows the client to mimic the
    /// behavior of different versions or setups, which can be useful for testing or ensuring
    /// compatibility with various environments.
    ///
    /// # Note
    /// This will overwrite the existing configuration.
    /// You must set emulation before you can perform subsequent HTTP1/HTTP2/TLS fine-tuning.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use hpx::{BrowserProfile, Client};
    ///
    /// let client = Client::builder()
    ///     .emulation(BrowserProfile::Firefox)
    ///     .build()
    ///     .unwrap();
    /// ```
    #[inline]
    pub fn emulation<P>(mut self, factory: P) -> Self
    where
        P: EmulationFactory,
    {
        let emulation = factory.emulation();

        // Extract HTTP/3 options before `into_parts` consumes `emulation`.
        #[cfg(feature = "http3")]
        let http3_opts = emulation.http3_options().cloned();
        #[cfg(feature = "http3")]
        if let Some(opts) = http3_opts {
            self.config.http3_options = Some(opts);
        }

        let (transport_opts, headers, orig_headers) = emulation.into_parts();

        self.config
            .transport
            .transport_options
            .apply_transport_options(transport_opts);

        self.default_headers(headers).orig_headers(orig_headers)
    }

    // HTTP/3 (QUIC) options

    /// Only use HTTP/3 over QUIC for this client.
    ///
    /// When set, the client routes requests through a `QuicConnector`
    /// instead of the TCP connector. The TCP ALPN list is empty (h3 is
    /// QUIC-only per constraint C-06).
    ///
    /// Requests against servers that do not support HTTP/3 will fail at
    /// runtime.
    #[cfg(feature = "http3")]
    #[inline]
    pub const fn http3_only(mut self) -> Self {
        self.config.protocol.http_version_pref = HttpVersionPref::Http3;
        self
    }

    /// Alias of [`http3_only()`](Self::http3_only) for reqwest API parity.
    ///
    /// Forces the client to use HTTP/3 (QUIC) exclusively. Equivalent to
    /// calling `http3_only()`.
    #[cfg(feature = "http3")]
    #[inline]
    pub const fn http3_prior_knowledge(self) -> Self {
        self.http3_only()
    }

    /// Returns `true` if the client is configured to use HTTP/3 exclusively
    /// (i.e., [`http3_only()`](Self::http3_only) or
    /// [`http3_prior_knowledge()`](Self::http3_prior_knowledge) was called).
    ///
    /// `#[doc(hidden)]` — exposed for integration tests under
    /// `crates/hpx/tests/http3.rs` to verify builder state without spinning
    /// up a real h3 server.
    #[cfg(feature = "http3")]
    #[doc(hidden)]
    #[inline]
    pub const fn is_http3_only(&self) -> bool {
        matches!(
            self.config.protocol.http_version_pref,
            HttpVersionPref::Http3
        )
    }

    /// Prefer HTTP/3 over HTTP/2 with graceful fallback.
    ///
    /// Sets `HttpVersionPref::All`, which allows the client to negotiate
    /// h2/h1 over TCP while also enabling Alt-Svc (RFC 7838) discovery for
    /// opportunistic h3 upgrades. When an h3 endpoint is discovered via
    /// `Alt-Svc` and the QUIC handshake succeeds, subsequent requests are
    /// routed over h3; otherwise, the client falls back to h2/h1. A request
    /// that enforces HTTP/1.x or HTTP/2 with
    /// [`RequestBuilder::version`](crate::RequestBuilder::version) is never
    /// upgraded.
    ///
    /// Unlike [`http3_only()`](Self::http3_only), this mode tolerates
    /// servers that do not support h3 by falling back to h2/h1.
    ///
    /// Per constraint C-06, the TCP ALPN list does NOT include `h3` — h3 is
    /// only reachable via QUIC, discovered through Alt-Svc headers on h2/h1
    /// responses.
    #[cfg(feature = "http3")]
    #[inline]
    pub const fn prefer_http3(mut self) -> Self {
        self.config.protocol.http_version_pref = HttpVersionPref::All;
        self
    }

    /// Set HTTP/3 (QUIC) protocol options.
    ///
    /// When `Some`, the supplied [`Http3Options`] overrides the default
    /// Chrome 143 baseline used by `Client::build` when constructing the
    /// `QuicConnector`. When `None`, the default is used.
    #[cfg(feature = "http3")]
    #[inline]
    pub fn http3_options(mut self, options: Http3Options) -> Self {
        self.config.http3_options = Some(options);
        self
    }

    /// Returns the stored [`Http3Options`], or `None` if
    /// [`http3_options()`](Self::http3_options) was not called.
    #[cfg(feature = "http3")]
    #[inline]
    pub const fn http3_options_ref(&self) -> Option<&Http3Options> {
        self.config.http3_options.as_ref()
    }

    /// Set a low-level [`QuicConfig`] override (a type alias for
    /// `quinn::TransportConfig`). When `Some`, the override takes
    /// precedence over the transport config derived from `http3_options`.
    #[cfg(feature = "http3")]
    #[inline]
    pub fn quic_config(mut self, config: QuicConfig) -> Self {
        self.config.quic_config = Some(config);
        self
    }

    /// Returns the stored [`QuicConfig`] override, or `None` if not set.
    #[cfg(feature = "http3")]
    #[inline]
    pub const fn quic_config_ref(&self) -> Option<&QuicConfig> {
        self.config.quic_config.as_ref()
    }

    /// Test-only escape hatch for injecting a pre-constructed `QuicConnector`
    /// (e.g., with a custom root store trusting a self-signed cert). When
    /// `Some`, `Client::build` passes it through to
    /// [`HttpClient::Builder::h3_connector`] verbatim, bypassing the normal
    /// `QuicConnector` construction path. This lets integration tests
    /// hit local h3 endpoints without having to materialize a real
    /// publicly-trusted cert.
    ///
    /// `#[doc(hidden)]` — not part of the stable public API; exposed for
    /// integration tests under `crates/hpx/tests/http3.rs`.
    #[cfg(feature = "http3")]
    #[doc(hidden)]
    pub fn __test_with_quic_connector(
        mut self,
        connector: crate::client::conn::quic::QuicConnector,
    ) -> Self {
        self.config.test_quic_connector = Some(connector);
        self
    }
}

#[cfg(all(test, feature = "http3"))]
mod emulation_http3_tests {
    use super::*;
    use crate::client::emulation::Emulation;

    #[test]
    fn emulation_applies_http3_options() {
        let emulation = Emulation::builder()
            .http3_options(Http3Options::default())
            .build();
        let builder = Client::builder().emulation(emulation);
        let opts = builder
            .http3_options_ref()
            .expect("http3_options should be set");
        let expected = Http3Options::default();
        assert_eq!(opts, &expected);
    }

    #[test]
    fn emulation_applies_custom_http3_options() {
        let custom_opts = Http3Options::customize(|opts| {
            opts.max_idle_timeout = Some(std::time::Duration::from_secs(30));
            opts.max_concurrent_bidi_streams = Some(100);
            opts.congestion_bbr = false;
            opts.initial_max_data = Some(2 * 1024 * 1024);
            opts.qpack_max_table_capacity = Some(65536);
            opts.qpack_blocked_streams = Some(20);
            opts.initial_packet_padding = Some(1232);
        });
        let emulation = Emulation::builder()
            .http3_options(custom_opts.clone())
            .build();
        let builder = Client::builder().emulation(emulation);
        let opts = builder
            .http3_options_ref()
            .expect("http3_options should be set");
        assert_eq!(opts, &custom_opts);
    }

    #[test]
    fn emulation_without_http3_options_leaves_none() {
        let emulation = Emulation::builder().build();
        let builder = Client::builder().emulation(emulation);
        assert!(builder.http3_options_ref().is_none());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "cookies")]
    #[test]
    fn builder_setters_apply_and_build() {
        use std::{
            net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
            time::Duration,
        };

        use crate::{
            TcpTuning,
            client::layer::{
                circuit_breaker::CircuitBreakerConfig, hooks::Hooks, recovery::Recoveries,
            },
        };

        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static("test-agent"));

        let mut builder = Client::builder()
            .transport_config(TransportConfigOptions::new())
            .pool_config(PoolConfigOptions::new())
            .tls_config(TlsConfigOptions::new())
            .protocol_config(ProtocolConfigOptions::new())
            .proxy_config(ProxyConfigOptions::new())
            .user_agent("test-agent")
            .default_headers(headers)
            .orig_headers(OrigHeaderMap::new())
            .cookie_store(true)
            .no_gzip()
            .no_brotli()
            .no_zstd()
            .no_deflate()
            .redirect(redirect::Policy::limited(2))
            .referer(false)
            .retry(retry::Policy::default())
            .max_retries_per_request(2)
            .system_proxy()
            .proxy(Proxy::all("http://127.0.0.1:8080").expect("proxy"))
            .proxy_pool(
                crate::proxy_pool::ProxyPool::new(vec![
                    Proxy::all("http://127.0.0.1:8081").expect("pool proxy"),
                ])
                .expect("proxy pool"),
            )
            .timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(5))
            .connect_timeout(Duration::from_secs(2))
            .timeout_global(Some(Duration::from_secs(30)))
            .timeout_per_call(Some(Duration::from_secs(10)))
            .timeout_resolve(Some(Duration::from_secs(1)))
            .timeout_send_request(Some(Duration::from_secs(2)))
            .timeout_await_100(Some(Duration::from_secs(1)))
            .timeout_send_body(Some(Duration::from_secs(3)))
            .timeout_recv_response(Some(Duration::from_secs(4)))
            .timeout_recv_body(Some(Duration::from_secs(5)))
            .max_response_header_size(Some(64 * 1024))
            .connection_verbose(true)
            .pool_idle_timeout(Some(Duration::from_secs(30)))
            .pool_stale_after(Some(Duration::from_secs(60)))
            .pool_max_idle_per_host(4)
            .pool_max_size(8)
            .https_only(false)
            .http1_only()
            .http2_only()
            .max_poll_iterations(32)
            .tcp_nodelay(true)
            .tcp_keepalive(Some(Duration::from_secs(15)))
            .tcp_keepalive_interval(Some(Duration::from_secs(15)))
            .tcp_keepalive_retries(Some(3))
            .tcp_reuse_address(true)
            .tcp_low_latency(TcpTuning::new().with_quickack(true))
            .tcp_send_buffer_size(Some(64 * 1024))
            .tcp_recv_buffer_size(Some(64 * 1024))
            .tcp_happy_eyeballs_timeout(Some(Duration::from_millis(200)))
            .local_address(Some(IpAddr::V4(Ipv4Addr::LOCALHOST)))
            .local_addresses(Some(Ipv4Addr::LOCALHOST), Some(Ipv6Addr::LOCALHOST))
            .resolve(
                "example.com",
                "127.0.0.1:80".parse::<SocketAddr>().expect("addr"),
            )
            .resolve_to_addrs(
                "example.org",
                vec!["127.0.0.1:80".parse::<SocketAddr>().expect("addr")],
            )
            .keylog(KeyLog::from_file(
                std::env::temp_dir().join("hpx-builder-keylog.log"),
            ))
            .cert_store(CertStore::default())
            .cert_verification(false)
            .verify_hostname(false)
            .tls_sni(false)
            .min_tls_version(TlsVersion::TLS_1_2)
            .max_tls_version(TlsVersion::TLS_1_3)
            .tls_info(true)
            .tls_options(TlsOptions::default())
            .no_hickory_dns()
            .hooks(Hooks::new())
            .recoveries(Recoveries::new())
            .on_request(|_request| Ok(()))
            .on_response(|_status, _headers| Ok(()))
            .circuit_breaker(CircuitBreakerConfig::new(2).recovery_timeout(Duration::from_secs(1)))
            .emulation(crate::BrowserProfile::Chrome);

        #[cfg(feature = "auth")]
        {
            builder = builder.auth(crate::client::layer::auth::AuthMethod::bearer("token"));
        }

        #[cfg(feature = "http3")]
        {
            builder = builder
                .http3_only()
                .http3_prior_knowledge()
                .prefer_http3()
                .http3_options(Http3Options::default())
                .quic_config(quinn::TransportConfig::default());
            assert!(builder.http3_options_ref().is_some());
            assert!(builder.quic_config_ref().is_some());
        }

        // Clear any environment proxy rules so the test is hermetic.
        let client = builder.no_proxy().build().expect("client");
        drop(client);
    }

    #[cfg(all(feature = "http3", target_os = "macos"))]
    #[test]
    fn http3_only_is_reported() {
        let builder = Client::builder().no_proxy().http3_only();
        assert!(builder.is_http3_only());
    }

    #[cfg(all(feature = "http1", target_os = "macos"))]
    #[test]
    fn http1_and_http2_options() {
        let _ = Client::builder()
            .no_proxy()
            .http1_options(Http1Options::default())
            .build()
            .expect("client");
    }

    #[cfg(all(feature = "http2", target_os = "macos"))]
    #[test]
    fn http2_configuration_builds() {
        let _ = Client::builder()
            .no_proxy()
            .http2_options(Http2Options::default())
            .build()
            .expect("client");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn interface_and_platform_socket_options() {
        let _ = Client::builder()
            .no_proxy()
            .interface("lo0")
            .build()
            .expect("client");
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_os = "fuchsia"))]
    #[test]
    fn platform_socket_options() {
        let _ = Client::builder()
            .no_proxy()
            .tcp_user_timeout(Some(Duration::from_secs(5)))
            .interface("lo")
            .build()
            .expect("client");
    }
}
