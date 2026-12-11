#[macro_use]
pub(crate) mod error;
mod exec;
pub(crate) mod extra;
mod lazy;
mod pool;
mod util;

use std::{
    fmt,
    future::Future,
    num::NonZeroU32,
    pin::Pin,
    sync::Arc,
    task::{self, Poll},
    time::Duration,
};

use bytes::Bytes;
use futures_util::future::{Either, FutureExt, TryFutureExt};
use http::{
    HeaderMap, HeaderValue, Method, Request, Response, StatusCode, Uri, Version,
    header::{HOST, PROXY_AUTHENTICATE, PROXY_AUTHORIZATION},
};
use http_body::Body;
use pool::Ver;
use tokio::io::{AsyncRead, AsyncWrite};
use tower::util::Oneshot;

pub(crate) use self::extra::ConnectIdentity;
use self::{
    error::{ClientConnectError, Error, ErrorKind, TrySendError},
    exec::Exec,
    extra::ConnectExtra,
    lazy::{Started as Lazy, lazy},
};
#[cfg(feature = "http3")]
use crate::client::conn::alt_svc::{AltSvcCache, H3FailureTracker, origin_key, parse_alt_svc};
#[cfg(feature = "http3")]
use crate::client::conn::quic::H3Connection;
#[cfg(feature = "http1")]
use crate::client::core::http1::Http1Options;
#[cfg(feature = "http2")]
use crate::client::core::http2::Http2Options;
use crate::{
    client::{
        body::ReplayBody,
        conn::{Connected, Connection, PoisonPillHandle},
        core::{
            body::Incoming,
            conn::{self, TrySendError as ConnTrySendError},
            rt::{ArcTimer, Executor, Timer, run_on},
        },
        layer::config::RequestOptions,
    },
    config::RequestConfig,
    error::BoxError,
    hash::{HASHER, HashMemo},
    proxy::auth::{Authenticator, Challenge, parse_challenges},
    tls::AlpnProtocol,
};

type BoxSendFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

/// A boxed future that primes a replacement connection for the pool.
pub(super) type PrewarmFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// Callback that primes a replacement connection for a pooled key.
///
/// The pool invokes the hook when an idle connection enters its prewarm
/// window. The hook must return quickly: the pool spawns the returned future
/// on the pool's executor, so the hook only *starts* the replacement.
pub(super) type PrewarmHook<K> = Arc<dyn Fn(&K) -> PrewarmFuture + Send + Sync>;

/// Collects the `Proxy-Authenticate` challenges from the response headers.
fn collect_proxy_challenges(headers: &HeaderMap) -> Vec<Challenge> {
    let values: Vec<&HeaderValue> = headers.get_all(PROXY_AUTHENTICATE).iter().collect();
    parse_challenges(&values)
}

/// Drains a response body so the connection can carry another request.
async fn drain_body(mut body: Incoming) -> Result<(), BoxError> {
    use http_body_util::BodyExt as _;

    while let Some(frame) = body.frame().await {
        frame?;
    }
    Ok(())
}

/// Returns true if the connection that just failed a send is genuinely dead
/// and must not be returned to the pool.
///
/// "Dead" means the underlying transport is gone: a closed dispatch channel,
/// an incomplete message (EOF mid-frame), or a socket-level `io::Error`
/// (reset/broken pipe/EOF — e.g. a keep-alive connection silently dropped by
/// a NAT idle timeout). Stream-level refusals such as HTTP/2 REFUSED_STREAM
/// (server backpressure) leave the connection healthy and reusable, so they
/// return false.
fn connection_is_dead(err: &crate::client::core::Error) -> bool {
    err.is_closed() || err.is_incomplete_message() || err.find_source::<std::io::Error>().is_some()
}

/// RAII guard that poisons the pooled connection if the enclosing request
/// future is dropped before completion.
///
/// Covers the NAT idle-timeout case: a middlebox silently drops a keep-alive
/// socket while the local socket still reports "open". The write succeeds into
/// the kernel buffer and the request then hangs until the outer request
/// `Timeout` fires and drops this future. Poisoning on cancel makes the pool
/// discard the stale connection instead of reusing it — which would otherwise
/// hang the next request for the full timeout again.
///
/// It holds only the connection's poison pill and a plain flag: the guard is
/// created for every request, and a `Connected` clone costs two boxed copies.
struct PoisonOnCancel {
    pill: PoisonPillHandle,
    completed: bool,
}

impl PoisonOnCancel {
    /// Marks the request as finished, so dropping the guard leaves the
    /// connection reusable.
    fn complete(&mut self) {
        self.completed = true;
    }
}

impl Drop for PoisonOnCancel {
    fn drop(&mut self) {
        if !self.completed {
            self.pill.poison();
            debug!("request canceled mid-flight; its connection will not be reused");
        }
    }
}

/// Parameters required to initiate a new connection.
///
/// [`ConnectRequest`] holds the target URI and all connection-specific options
/// (protocol, proxy, TCP/TLS settings) needed to establish a new network connection.
/// Used by connectors to drive the connection setup process.
#[must_use]
#[derive(Clone)]
pub struct ConnectRequest {
    uri: Uri,
    identifier: ConnectIdentity,
    /// Whether the request that triggered this connection is idempotent and
    /// may therefore use 0-RTT early data.
    #[cfg(feature = "http3")]
    allow_0rtt: bool,
}

impl fmt::Debug for ConnectRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectRequest")
            .field("uri", &self.uri)
            .finish_non_exhaustive()
    }
}

// ===== impl ConnectRequest =====

impl ConnectRequest {
    /// Create a new [`ConnectRequest`] with the given URI and identifier.
    ///
    /// `pub(crate)` so that connector-level tests (e.g. `QuicConnector` under
    /// `client/conn/quic.rs`) can synthesize a request without going through
    /// the full `HttpClient` pipeline.
    #[inline]
    pub(crate) fn new<T>(uri: Uri, identifier: T) -> Self
    where
        T: Into<Option<RequestOptions>>,
    {
        Self {
            uri: uri.clone(),
            identifier: Arc::new(HashMemo::with_hasher(
                ConnectExtra::new(uri, identifier),
                HASHER,
            )),
            #[cfg(feature = "http3")]
            allow_0rtt: false,
        }
    }

    /// Returns a reference to the [`Uri`].
    #[inline]
    pub const fn uri(&self) -> &Uri {
        &self.uri
    }

    /// Returns a mutable reference to the [`Uri`].
    #[inline]
    pub const fn uri_mut(&mut self) -> &mut Uri {
        &mut self.uri
    }

    /// Returns a unique [`ConnectIdentity`].
    #[inline]
    pub(crate) fn identify(&self) -> ConnectIdentity {
        self.identifier.clone()
    }

    /// Returns the [`ConnectExtra`] connection extra.
    #[inline]
    pub(crate) fn extra(&self) -> &ConnectExtra {
        self.identifier.as_ref().as_ref()
    }

    /// Rebuild a connect request from a pooled connection identity.
    ///
    /// The pool key carries the normalized URI and the connection options, so
    /// a replacement connection can be established for an idle entry without
    /// replaying the original request.
    #[inline]
    pub(crate) fn from_identity(identity: &ConnectIdentity) -> Option<Self> {
        let extra = identity.as_ref().as_ref();
        Some(Self::new(extra.uri().clone(), extra.options().cloned()))
    }

    /// Allow 0-RTT only for idempotent requests.
    #[cfg(feature = "http3")]
    pub(crate) fn set_allow_0rtt(&mut self, allow: bool) {
        self.allow_0rtt = allow;
    }

    /// Whether this connection may use 0-RTT early data.
    #[cfg(feature = "http3")]
    pub(crate) const fn allow_0rtt(&self) -> bool {
        self.allow_0rtt
    }
}

/// Methods that may be replayed safely under 0-RTT.
#[cfg(feature = "http3")]
fn method_is_idempotent(method: &http::Method) -> bool {
    method == http::Method::GET
        || method == http::Method::HEAD
        || method == http::Method::OPTIONS
        || method == http::Method::TRACE
        || method == http::Method::PUT
        || method == http::Method::DELETE
}

/// A HttpClient to make outgoing HTTP requests.
///
/// `HttpClient` is cheap to clone and cloning is the recommended way to share a `HttpClient`. The
/// underlying connection pool will be reused.
#[must_use]
pub struct HttpClient<C, B> {
    config: Config,
    /// The connector, shared through an `Arc`.
    ///
    /// `request` clones the client and `connect_to` clones the connector into
    /// its lazy connect closure for *every* request, including the ones a
    /// pooled connection serves. Behind the `Arc` both are one refcount bump;
    /// the connector itself is cloned only when a new connection is opened.
    connector: Arc<C>,
    exec: Exec,
    /// HTTP/1 and HTTP/2 connection builders, shared through an `Arc`.
    ///
    /// These two builders are large, and both are cloned on *every* request:
    /// `HttpClient::request` clones the client, and `connect_to` clones each
    /// builder into the `Lazy` closure that becomes part of the per-request
    /// future. Sharing them turns those clones into refcount bumps, which cut
    /// `HttpClient` from 696 to 184 bytes and the future boxed by each request
    /// from 8824 to 4728 bytes. They are only detached (`Arc::make_mut`) for
    /// requests that carry per-request transport overrides.
    #[cfg(feature = "http1")]
    h1_builder: Arc<conn::http1::Builder>,
    #[cfg(feature = "http2")]
    h2_builder: Arc<conn::http2::Builder<Exec>>,
    /// HTTP/3 (QUIC) connector. `Some` when the `http3` Cargo feature is
    /// enabled AND the caller (typically `Client::build` or a test escape
    /// hatch) supplied a `QuicConnector`. When `Some` and the request's
    /// version resolves to `Ver::Http3`, `connect_to` routes through this
    /// connector instead of the TCP connector (`C`). When `None`, h3
    /// requests fail with `ErrorKind::UserUnsupportedVersion`.
    #[cfg(feature = "http3")]
    h3_connector: Option<crate::client::conn::quic::QuicConnector>,
    /// RFC 7838 Alt-Svc cache. Populated from `alt-svc` response headers
    /// on h2 (and later h1) responses. Used by the HTTP/3 upgrade path
    /// to discover QUIC endpoints for origins that advertise h3 support.
    #[cfg(feature = "http3")]
    alt_svc_cache: Arc<AltSvcCache>,
    /// Circuit breaker for HTTP/3 connection failures. Tracks per-authority
    /// QUIC handshake failures and blocks h3 retries for a cooldown period
    /// (default 60s). Shared across `HttpClient` clones via `Arc`.
    #[cfg(feature = "http3")]
    h3_failure_tracker: Arc<H3FailureTracker>,
    /// The client-level proxy rules.
    ///
    /// The TCP connector applies these when it opens a connection. The
    /// HTTP/3 path keeps its own copy so it can tell whether a request would
    /// be proxied: QUIC has no proxy support, so an h3 attempt for a proxied
    /// destination must not silently bypass the proxy.
    #[cfg(feature = "http3")]
    proxies: Arc<Vec<crate::proxy::Matcher>>,
    pool: pool::Pool<PoolClient<B>, ConnectIdentity>,
}

impl<C, B> fmt::Debug for HttpClient<C, B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpClient").finish_non_exhaustive()
    }
}

#[derive(Clone, Copy)]
struct Config {
    retry_canceled_requests: bool,
    set_host: bool,
    ver: Ver,
    /// Client-level connection timeout. Also enforced around the pooled
    /// connect future so the client stops waiting when a platform connect
    /// blocks past the deadline and aborts the connect task.
    connect_timeout: Option<Duration>,
}

/// Outcome of an HTTP/3 Alt-Svc upgrade attempt.
///
/// Returned by [`HttpClient::try_h3_upgrade`] to communicate whether the h3
/// path produced a response, should fall through to h2/h1, or failed
/// irrecoverably.
#[cfg(feature = "http3")]
enum H3UpgradeOutcome<B> {
    /// h3 succeeded; the caller should return this response.
    Success(Response<Incoming>),
    /// h3 was not attempted or failed with a retryable error; the
    /// caller should fall through to h2/h1 with the returned request.
    FallThrough(Request<B>),
    /// h3 failed irrecoverably; the caller should return this error.
    Failed(Error),
}

// ===== impl HttpClient =====

impl HttpClient<(), ()> {
    /// Create a builder to configure a new `HttpClient`.
    pub fn builder<E>(executor: E) -> Builder
    where
        E: Executor<BoxSendFuture> + Send + Sync + Clone + 'static,
    {
        Builder::new(executor)
    }
}

impl<C, B> HttpClient<C, B>
where
    C: tower::Service<ConnectRequest> + Clone + Send + Sync + 'static,
    C::Response: AsyncRead + AsyncWrite + Connection + Unpin + Send + 'static,
    C::Error: Into<BoxError>,
    C::Future: Unpin + Send + 'static,
    B: Body + ReplayBody + Send + 'static + Unpin,
    B::Data: Send + Into<Bytes>,
    B::Error: Into<BoxError>,
{
    /// Send a constructed `Request` using this `HttpClient`.
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    fn request(&self, mut req: Request<B>) -> ResponseFuture {
        let is_http_connect = req.method() == Method::CONNECT;
        // Validate HTTP version early
        match req.version() {
            Version::HTTP_10 if is_http_connect => {
                warn!("CONNECT is not allowed for HTTP/1.0");
                return ResponseFuture::new(futures_util::future::err(Error::new_kind(
                    ErrorKind::UserUnsupportedRequestMethod,
                )));
            }
            Version::HTTP_10 | Version::HTTP_11 | Version::HTTP_2 => {}
            // HTTP/3 is allowed when the `http3` Cargo feature is enabled.
            // The actual routing to the QUIC connector happens in
            // `connect_to` (Ver::Http3 branch); if no `QuicConnector` is
            // wired in, `try_send_request` returns
            // `ErrorKind::UserUnsupportedVersion`.
            #[cfg(feature = "http3")]
            Version::HTTP_3 => {}
            // completely unsupported HTTP version (like HTTP/0.9)!
            _unsupported => {
                warn!("Request has unsupported version: {:?}", _unsupported);
                return ResponseFuture::new(futures_util::future::err(Error::new_kind(
                    ErrorKind::UserUnsupportedVersion,
                )));
            }
        }

        // Extract and normalize URI
        let uri = match util::normalize_uri(&mut req, is_http_connect) {
            Ok(uri) => uri,
            Err(err) => return ResponseFuture::new(futures_util::future::err(err)),
        };

        let mut this = self.clone();

        // Extract per-request options from the request extensions and apply them to the client
        // builder. This allows each request to override HTTP/1 and HTTP/2 options as
        // needed.
        let options = RequestConfig::<RequestOptions>::remove(req.extensions_mut());

        // Apply HTTP/1 and HTTP/2 options if provided. `Arc::make_mut` clones the
        // builder only for requests that actually carry per-request overrides.
        if let Some(opts) = options.as_ref().map(RequestOptions::transport_opts) {
            #[cfg(feature = "http1")]
            if let Some(opts) = opts.http1_options() {
                Arc::make_mut(&mut this.h1_builder).options(opts.clone());
            }

            #[cfg(feature = "http2")]
            if let Some(opts) = opts.http2_options() {
                Arc::make_mut(&mut this.h2_builder).options(opts.clone());
            }
        }

        #[cfg(feature = "http3")]
        let mut connect_req = ConnectRequest::new(uri, options);
        #[cfg(not(feature = "http3"))]
        let connect_req = ConnectRequest::new(uri, options);
        #[cfg(feature = "http3")]
        connect_req.set_allow_0rtt(method_is_idempotent(req.method()));
        ResponseFuture::new(this.send_request(req, connect_req))
    }

    // NOTE: deliberately not annotated with `#[hotpath::measure]`.
    // `hotpath`'s async `measure` re-wraps the body in a nested `async` block,
    // which duplicates the whole async state machine (measured: 50 KB -> 150 KB
    // per level). Annotating this chain (`send_request` -> `try_send_request`
    // -> `connection_for` -> `one_connection_for`) therefore compound: the boxed
    // `ResponseFuture` grew from ~9 KB to 907 KB and cost ~13% throughput.
    // Only the leaf (`one_connection_for`) is measured.
    async fn send_request(
        self,
        mut req: Request<B>,
        connect_req: ConnectRequest,
    ) -> Result<Response<Incoming>, Error> {
        let uri = req.uri().clone();

        // Track whether we've already attempted the h3 alt-svc upgrade
        // so we don't retry it on every loop iteration.
        #[cfg(feature = "http3")]
        let mut h3_attempted = false;

        loop {
            // Attempt an HTTP/3 upgrade via the Alt-Svc cache on the
            // first loop iteration. `try_h3_upgrade` handles the circuit
            // breaker check, cache lookup, h3 connect, and alt-svc header
            // capture; it returns the outcome (success, fall-through, or
            // irrecoverable failure).
            #[cfg(feature = "http3")]
            {
                if !h3_attempted && self.config.ver == Ver::Auto && self.h3_connector.is_some() {
                    h3_attempted = true;
                    match self.try_h3_upgrade(&connect_req, req, &uri).await {
                        H3UpgradeOutcome::Success(resp) => return Ok(resp),
                        H3UpgradeOutcome::FallThrough(retry_req) => {
                            req = retry_req;
                        }
                        H3UpgradeOutcome::Failed(err) => return Err(err),
                    }
                }
            }

            req = match self.try_send_request(req, connect_req.clone()).await {
                Ok(resp) => {
                    // Capture Alt-Svc headers for HTTP/3 upgrade discovery.
                    #[cfg(feature = "http3")]
                    {
                        // Keyed by scheme too: see `origin_key`.
                        if let Some(origin) = origin_key(connect_req.uri())
                            && let Some(alt_svc_value) = resp
                                .headers()
                                .get(http::header::HeaderName::from_static("alt-svc"))
                            && let Some(entries) = parse_alt_svc(alt_svc_value)
                        {
                            self.alt_svc_cache.insert(origin, entries);
                        }
                    }
                    return Ok(resp);
                }
                Err(TrySendError::Nope(err)) => return Err(err),
                Err(TrySendError::Retryable {
                    mut req,
                    error,
                    connection_reused,
                }) => {
                    if !self.config.retry_canceled_requests || !connection_reused {
                        // if client disabled, don't retry
                        // a fresh connection means we definitely can't retry
                        return Err(error);
                    }

                    trace!(
                        "unstarted request canceled, trying again (reason={:?})",
                        error
                    );
                    *req.uri_mut() = uri.clone();
                    req
                }
            }
        }
    }

    /// Attempt an HTTP/3 (QUIC) upgrade for the request via the Alt-Svc cache.
    ///
    /// Called on the first iteration of `send_request`'s loop when `Ver::Auto`
    /// is configured and an `h3_connector` is available. Looks up the origin
    /// authority in the `alt_svc_cache`; if a fresh `h3` entry exists and the
    /// circuit breaker is not open, connects via QUIC and sends the request.
    ///
    /// On success, any `alt-svc` header in the h3 response is folded back into
    /// the cache, and the circuit breaker is cleared for the authority.
    /// On failure, the circuit breaker records the failure so subsequent
    /// requests skip h3 for the cooldown period.
    ///
    /// The origin `authority` (host, port) is computed once and reused across
    /// cache lookups, circuit-breaker checks, and failure recording — avoiding
    /// repeated `host.to_string()` allocations on the h3 hot path.
    #[cfg(feature = "http3")]
    async fn try_h3_upgrade(
        &self,
        connect_req: &ConnectRequest,
        req: Request<B>,
        original_uri: &Uri,
    ) -> H3UpgradeOutcome<B> {
        // A request that enforces HTTP/1.x or HTTP/2 (`RequestBuilder::version`)
        // must keep that version. Every `hpx::ws` handshake is one: an HTTP/1.1
        // upgrade, or an HTTP/2 extended CONNECT with `force_http2`. An enforced
        // HTTP/3 has no ALPN here, so it still takes the upgrade.
        if connect_req.extra().alpn_protocol().is_some() {
            trace!("h3 upgrade skipped: the request enforces HTTP/1.x or HTTP/2");
            return H3UpgradeOutcome::FallThrough(req);
        }

        // QUIC has no proxy support. When the request would be sent through
        // a proxy, upgrading to HTTP/3 would bypass it and expose the
        // client's IP to the origin. Fall back to TCP, which honours the
        // proxy.
        if self.h3_bypasses_proxy(connect_req) {
            trace!("h3 upgrade skipped: the request would bypass the proxy");
            return H3UpgradeOutcome::FallThrough(req);
        }

        let Some(host) = connect_req.uri().host() else {
            return H3UpgradeOutcome::FallThrough(req);
        };
        // Compute the origin key once and reuse it for cache lookups,
        // circuit-breaker checks, and failure recording. It includes the
        // scheme, so a plaintext origin's alternatives never apply here to
        // an https request (see `origin_key`).
        let Some(authority) = origin_key(connect_req.uri()) else {
            return H3UpgradeOutcome::FallThrough(req);
        };

        // Circuit breaker: skip h3 if this authority had a recent QUIC
        // failure (still in cooldown).
        if self.h3_failure_tracker.is_blocked(&authority) {
            trace!(
                "h3 circuit breaker: skipping h3 for {:?} (in cooldown)",
                authority
            );
            return H3UpgradeOutcome::FallThrough(req);
        }

        // Look up alt-svc entries for this authority.
        let Some(entries) = self.alt_svc_cache.get(&authority) else {
            return H3UpgradeOutcome::FallThrough(req);
        };
        let Some(h3_entry) = entries.iter().find(|e| e.protocol == "h3") else {
            return H3UpgradeOutcome::FallThrough(req);
        };

        // Build the alt-svc target URI. When the entry's host is empty,
        // reuse the origin host.
        let mut h3_connect_req = connect_req.clone();
        let alt_svc_host = if h3_entry.host.is_empty() {
            host.to_string()
        } else {
            h3_entry.host.clone()
        };
        let alt_svc_port = h3_entry.port;
        // Build the URI from parts via `Uri::builder` rather than allocating
        // and parsing a `format!("https://{}:{}", ...)` string.
        let alt_svc_host = if alt_svc_host.contains(':') && !alt_svc_host.starts_with('[') {
            format!("[{alt_svc_host}]")
        } else {
            alt_svc_host
        };
        let alt_svc_authority = format!("{alt_svc_host}:{alt_svc_port}");
        if let Ok(new_uri) = Uri::builder()
            .scheme("https")
            .authority(alt_svc_authority.as_str())
            .path_and_query("/")
            .build()
        {
            *h3_connect_req.uri_mut() = new_uri;
        }

        // Bypass the connection pool: call `connect_h3` directly to create a
        // fresh h3 connection instead of going through `try_send_request`
        // which could return a cached h2 connection.
        let Some(h3_connector) = self.h3_connector.clone() else {
            return H3UpgradeOutcome::FallThrough(req);
        };
        let pool = self.pool.clone();
        let lazy_conn = Self::connect_h3(Some(h3_connector), pool, h3_connect_req);
        match lazy_conn.await {
            Ok(mut pool_client) => match pool_client.try_send_request(req).await {
                Ok(resp) => {
                    // Fold any alt-svc header from the h3 response back into
                    // the cache for the origin authority. Clone the authority
                    // here since we still need it for the circuit-breaker
                    // clear below.
                    if let Some(alt_svc_value) = resp
                        .headers()
                        .get(http::header::HeaderName::from_static("alt-svc"))
                        && let Some(new_entries) = parse_alt_svc(alt_svc_value)
                    {
                        self.alt_svc_cache.insert(authority.clone(), new_entries);
                    }
                    // Clear the circuit breaker on successful h3.
                    self.h3_failure_tracker.clear(&authority);
                    H3UpgradeOutcome::Success(resp)
                }
                Err(mut err) => {
                    if let Some(mut retry_req) = err.take_message() {
                        trace!("h3 alt-svc upgrade retryable, falling back to h2/h1");
                        // Record the failure so subsequent requests skip h3
                        // for this authority.
                        self.h3_failure_tracker.record_failure(authority);
                        *retry_req.uri_mut() = original_uri.clone();
                        H3UpgradeOutcome::FallThrough(retry_req)
                    } else {
                        let err = err.into_error();
                        trace!("h3 alt-svc upgrade failed irrecoverably (reason={:?})", err);
                        self.h3_failure_tracker.record_failure(authority);
                        H3UpgradeOutcome::Failed(Error::new(ErrorKind::SendRequest, err))
                    }
                }
            },
            Err(_err) => {
                trace!("h3 alt-svc upgrade failed (reason={:?})", _err);
                // Record the failure so subsequent requests skip h3 for
                // this authority.
                self.h3_failure_tracker.record_failure(authority);
                H3UpgradeOutcome::FallThrough(req)
            }
        }
    }

    #[expect(clippy::result_large_err)]
    #[expect(
        clippy::expect_used,
        reason = "set_host: uri.host() is Some for absolute URIs; host string is valid HeaderValue"
    )]
    async fn try_send_request(
        &self,
        mut req: Request<B>,
        connect_req: ConnectRequest,
    ) -> Result<Response<Incoming>, TrySendError<B>> {
        let mut pooled = self
            .connection_for(connect_req)
            .await
            // `connection_for` already retries checkout errors, so if
            // it returns an error, there's not much else to retry
            .map_err(TrySendError::Nope)?;

        if pooled.is_http1() {
            if req.version() == Version::HTTP_2 {
                warn!("Connection is HTTP/1, but request requires HTTP/2");
                return Err(TrySendError::Nope(
                    Error::new_kind(ErrorKind::UserUnsupportedVersion)
                        .with_connect_info(pooled.conn_info.clone()),
                ));
            }

            // Checked before building the value so the URI is borrowed, not
            // cloned, on every HTTP/1 request.
            if self.config.set_host && !req.headers().contains_key(HOST) {
                let uri = req.uri();
                let hostname = uri.host().expect("authority implies host");
                let host = if let Some(port) = util::get_non_default_port(uri) {
                    let s = format!("{hostname}:{port}");
                    HeaderValue::from_maybe_shared(Bytes::from(s))
                } else {
                    HeaderValue::from_str(hostname)
                }
                .expect("uri host is valid header value");
                req.headers_mut().insert(HOST, host);
            }

            // CONNECT always sends authority-form, so check it first...
            if req.method() == Method::CONNECT {
                util::authority_form(req.uri_mut());
            } else if pooled.conn_info.is_proxied() {
                if let Some(auth) = pooled.conn_info.proxy_auth() {
                    req.headers_mut()
                        .entry(PROXY_AUTHORIZATION)
                        .or_insert_with(|| auth.clone());
                }

                if let Some(headers) = pooled.conn_info.proxy_headers() {
                    crate::util::replace_headers(req.headers_mut(), headers.clone());
                }

                util::absolute_form(req.uri());
            } else {
                util::origin_form(req.uri_mut());
            }
        } else if req.method() == Method::CONNECT && !pooled.is_http2() {
            util::authority_form(req.uri_mut());
        }

        // If this future is dropped before the request completes (e.g. the
        // outer request `Timeout` fired), the pooled connection may have been
        // silently dropped by a NAT idle timeout while the local socket still
        // looks open. `PoisonOnCancel` poisons it so the pool discards the
        // stale socket instead of reusing it on the next request.
        //
        // Only an HTTP/1 connection is left mid-message by a cancelled request.
        // On HTTP/2 and HTTP/3 the drop resets just this request's stream, and
        // the connection is shared with every other request to the origin, so
        // the guard starts disarmed there.
        let mut poison_guard = PoisonOnCancel {
            pill: pooled.conn_info.poison_pill_handle(),
            completed: !pooled.is_http1(),
        };

        // A proxy that requires authentication answers with `407`. When the
        // body can be replayed, the request is sent again with the computed
        // `Proxy-Authorization` header. Only a connection that carries proxy
        // credentials can answer the challenge, so the copy of the request
        // (its headers and extensions) is made for those connections only.
        // Boxed because the replay copy is only needed for a proxy-auth
        // challenge; keeping it inline in the request future would charge
        // every request for the cold path's storage.
        let replay = pooled
            .conn_info
            .proxy_credentials()
            .and_then(|_| req.body().try_replay())
            .map(|body| {
                let mut replay = http::Request::new(body);
                *replay.method_mut() = req.method().clone();
                *replay.uri_mut() = req.uri().clone();
                *replay.version_mut() = req.version();
                *replay.headers_mut() = req.headers().clone();
                *replay.extensions_mut() = req.extensions().clone();
                Box::new(replay)
            });

        let mut res = match pooled.try_send_request(req).await {
            Ok(res) => res,
            Err(mut err) => {
                // Poison the connection only when it is genuinely dead.
                // Stream-level refusals such as HTTP/2 REFUSED_STREAM leave
                // the connection healthy and reusable — poisoning there would
                // churn the pool and burn the retry budget under high
                // concurrency (low max_concurrent_streams servers).
                if connection_is_dead(&err.error) {
                    pooled.conn_info.poison();
                }
                poison_guard.complete();
                return if let Some(req) = err.take_message() {
                    Err(TrySendError::Retryable {
                        connection_reused: pooled.is_reused(),
                        error: Error::new(ErrorKind::Canceled, err.into_error())
                            .with_connect_info(pooled.conn_info.clone()),
                        req,
                    })
                } else {
                    Err(TrySendError::Nope(
                        Error::new(ErrorKind::SendRequest, err.into_error())
                            .with_connect_info(pooled.conn_info.clone()),
                    ))
                };
            }
        };

        // Answer a proxy authentication challenge.
        if res.status() == StatusCode::PROXY_AUTHENTICATION_REQUIRED
            && let Some(mut replay) = replay
            && let Some(credentials) = pooled.conn_info.proxy_credentials()
        {
            let challenges = collect_proxy_challenges(res.headers());
            let uri = replay.uri().to_string();
            let method = replay.method().as_str().to_owned();

            let mut authenticator = Authenticator::new(credentials.clone());
            let authorization = authenticator.respond(&challenges, &method, &uri);

            if let Some(authorization) = authorization {
                // The challenge body must be consumed before the connection
                // can carry another request.
                let body = res.into_body();
                match drain_body(body).await {
                    Ok(()) => {
                        replay
                            .headers_mut()
                            .insert(http::header::PROXY_AUTHORIZATION, authorization);

                        match pooled.try_send_request(*replay).await {
                            Ok(retried) => {
                                res = retried;
                            }
                            Err(mut err) => {
                                if connection_is_dead(&err.error) {
                                    pooled.conn_info.poison();
                                }
                                poison_guard.complete();
                                return if let Some(req) = err.take_message() {
                                    Err(TrySendError::Retryable {
                                        connection_reused: pooled.is_reused(),
                                        error: Error::new(ErrorKind::Canceled, err.into_error())
                                            .with_connect_info(pooled.conn_info.clone()),
                                        req,
                                    })
                                } else {
                                    Err(TrySendError::Nope(
                                        Error::new(ErrorKind::SendRequest, err.into_error())
                                            .with_connect_info(pooled.conn_info.clone()),
                                    ))
                                };
                            }
                        }
                    }
                    Err(err) => {
                        poison_guard.complete();
                        return Err(TrySendError::Nope(
                            Error::new(ErrorKind::SendRequest, err)
                                .with_connect_info(pooled.conn_info.clone()),
                        ));
                    }
                }
            }
        }

        poison_guard.complete();

        // If the Connector included 'extra' info, add to Response...
        pooled.conn_info.set_extras(res.extensions_mut());

        // If pooled is HTTP/2, we can toss this reference immediately.
        //
        // when pooled is dropped, it will try to insert back into the
        // pool. To delay that, spawn a future that completes once the
        // sender is ready again.
        //
        // This *should* only be once the related `Connection` has polled
        // for a new request to start.
        //
        // It won't be ready if there is a body to stream.
        if pooled.is_http2() || !pooled.is_pool_enabled() || pooled.is_ready() {
            drop(pooled);
        } else {
            let on_idle = std::future::poll_fn(move |cx| pooled.poll_ready(cx)).map(|_| ());
            self.exec.execute(on_idle);
        }

        Ok(res)
    }

    async fn connection_for(
        &self,
        req: ConnectRequest,
    ) -> Result<pool::Pooled<PoolClient<B>, ConnectIdentity>, Error> {
        loop {
            match self.one_connection_for(req.clone()).await {
                Ok(pooled) => return Ok(pooled),
                Err(ClientConnectError::Normal(err)) => return Err(err),
                Err(ClientConnectError::CheckoutIsClosed(reason)) => {
                    if !self.config.retry_canceled_requests {
                        return Err(Error::new(ErrorKind::Connect, reason));
                    }

                    trace!(
                        "unstarted request canceled, trying again (reason={:?})",
                        reason,
                    );
                }
            }
        }
    }

    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "HttpClient"))]
    async fn one_connection_for(
        &self,
        req: ConnectRequest,
    ) -> Result<pool::Pooled<PoolClient<B>, ConnectIdentity>, ClientConnectError> {
        // Return a single connection if pooling is not enabled
        if !self.pool.is_enabled() {
            return self
                .connect_to(req)
                .await
                .map_err(ClientConnectError::Normal);
        }

        // This actually races 2 different futures to try to get a ready
        // connection the fastest, and to reduce connection churn.
        //
        // - If the pool has an idle connection waiting, that's used immediately.
        // - Otherwise, the Connector is asked to start connecting to the destination Uri.
        // - Meanwhile, the pool Checkout is watching to see if any other request finishes and tries
        //   to insert an idle connection.
        // - If a new connection is started, but the Checkout wins after (an idle connection became
        //   available first), the started connection future is spawned into the runtime to
        //   complete, and then be inserted into the pool as an idle connection.
        let checkout = self.pool.checkout(req.identify());
        let connect = self.connect_to(req);
        let is_ver_h2 = self.config.ver == Ver::Http2;

        // The order of the `select` is depended on below...

        match futures_util::future::select(checkout, connect).await {
            // Checkout won, connect future may have been started or not.
            //
            // If it has, let it finish and insert back into the pool,
            // so as to not waste the socket...
            Either::Left((Ok(checked_out), connecting)) => {
                // This depends on the `select` above having the correct
                // order, such that if the checkout future were ready
                // immediately, the connect future will never have been
                // started.
                //
                // If it *wasn't* ready yet, then the connect future will
                // have been started...
                if connecting.started() {
                    let bg = connecting
                        .map_err(|_err| {
                            trace!("background connect error: {}", _err);
                        })
                        .map(|_pooled| {
                            // dropping here should just place it in
                            // the Pool for us...
                        });
                    // An execute error here isn't important, we're just trying
                    // to prevent a waste of a socket...
                    self.exec.execute(bg);
                }
                Ok(checked_out)
            }
            // Connect won, checkout can just be dropped.
            Either::Right((Ok(connected), _checkout)) => Ok(connected),
            // Either checkout or connect could get canceled:
            //
            // 1. Connect is canceled if this is HTTP/2 and there is an outstanding HTTP/2
            //    connecting task.
            // 2. Checkout is canceled if the pool cannot deliver an idle connection reliably.
            //
            // In both cases, we should just wait for the other future.
            Either::Left((Err(err), connecting)) => {
                if err.is_canceled() {
                    connecting.await.map_err(ClientConnectError::Normal)
                } else {
                    Err(ClientConnectError::Normal(Error::new(
                        ErrorKind::Connect,
                        err,
                    )))
                }
            }
            Either::Right((Err(err), checkout)) => {
                if err.is_canceled() {
                    checkout.await.map_err(move |err| {
                        if is_ver_h2 && err.is_canceled() {
                            ClientConnectError::CheckoutIsClosed(err)
                        } else {
                            ClientConnectError::Normal(Error::new(ErrorKind::Connect, err))
                        }
                    })
                } else {
                    Err(ClientConnectError::Normal(err))
                }
            }
        }
    }

    fn connect_to(
        &self,
        req: ConnectRequest,
    ) -> impl Lazy<Output = Result<pool::Pooled<PoolClient<B>, ConnectIdentity>, Error>>
    + Send
    + Unpin
    + 'static {
        let executor = self.exec.clone();
        let pool = self.pool.clone();

        // Share the `Arc` rather than deep-cloning the builders: the closure
        // below is built for *every* request but its body only runs when this
        // request actually has to open a new connection. `handshake` takes the
        // builder by value, so it gets its own copy at that point.
        #[cfg(feature = "http1")]
        let h1_builder = Arc::clone(&self.h1_builder);
        #[cfg(feature = "http2")]
        let h2_builder = Arc::clone(&self.h2_builder);
        let ver = match req.extra().alpn_protocol() {
            Some(AlpnProtocol::HTTP2) => Ver::Http2,
            _ => self.config.ver,
        };
        let is_ver_h2 = ver == Ver::Http2;
        let connect_timeout = self.config.connect_timeout;
        let connector = Arc::clone(&self.connector);
        // Capture the optional `QuicConnector` for the Ver::Http3 branch.
        // When `None` (no connector wired in) and `ver == Ver::Http3`, the
        // request fails with `ErrorKind::UserUnsupportedVersion` from the
        // h3 branch below.
        #[cfg(feature = "http3")]
        let h3_connector = self.h3_connector.clone();
        // Whether the request would be sent through a proxy. Computed before
        // the closure is built because the closure must be `'static`.
        #[cfg(feature = "http3")]
        let is_proxied = self.h3_bypasses_proxy(&req);
        lazy(move || {
            // ===== HTTP/3 (QUIC) branch =====
            //
            // When `Ver::Http3` is selected, route through the QUIC
            // connector instead of the TCP connector. The QUIC handshake
            // produces an `H3Connection` carrier that is stored in the
            // pool as `PoolTx::Http3`. Subsequent `try_send_request` calls
            // on the pooled connection drive the h3 request lifecycle via
            // `proto::h3::drive_request`.
            //
            // The h3 routing decision (including the
            // `UserUnsupportedVersion` fallback when no `QuicConnector` is
            // wired in) is encapsulated in [`Self::connect_h3`], which
            // returns a type-erased boxed future matching the closure's
            // return type. The TCP branch below produces the same boxed
            // future type, so the closure has a single concrete return
            // type without needing a per-branch cast at the call site.
            #[cfg(feature = "http3")]
            if ver == Ver::Http3 {
                // QUIC cannot be tunnelled through an HTTP or SOCKS proxy.
                // Fail closed instead of connecting directly and leaking the
                // client's IP to the origin.
                if is_proxied {
                    return Box::pin(futures_util::future::err(Error::new_kind(
                        ErrorKind::UserUnsupportedVersion,
                    )))
                        as Pin<Box<dyn Future<Output = _> + Send + 'static>>;
                }

                return Self::connect_h3(h3_connector, pool, req);
            }

            // ===== TCP (HTTP/1 + HTTP/2) branch =====
            //
            // Try to take a "connecting lock".
            //
            // If the pool_key is for HTTP/2, and there is already a
            // connection being established, then this can't take a
            // second lock. The "connect_to" future is Canceled.
            let connecting = if let Some(lock) = pool.connecting(req.identify(), ver) {
                lock
            } else {
                let canceled = Error::new_kind(ErrorKind::Canceled);
                // HTTP/2 connection in progress.
                return Box::pin(futures_util::future::err(canceled))
                    as Pin<
                        Box<
                            dyn Future<
                                    Output = Result<
                                        pool::Pooled<PoolClient<B>, ConnectIdentity>,
                                        Error,
                                    >,
                                > + Send
                                + 'static,
                        >,
                    >;
            };
            // Establish the connection on the executor-captured runtime so
            // the socket's I/O-driver registration (and any timers created
            // during setup) bind to the same runtime that drives the
            // connection tasks. A connection established inside a caller runtime
            // that is only driven periodically (e.g. a background thread that
            // block_on's its own current-thread runtime every 60s) stalls on
            // the first read after that runtime goes idle: write readiness is
            // satisfiable locally, but read-ready events are dispatched only
            // by the dormant creating runtime's I/O driver.
            let runtime = executor.handle();
            let establish = async move {
                let io = Oneshot::new(C::clone(&connector), req)
                    .await
                    .map_err(|src| Error::new(ErrorKind::Connect, src))?;

                let connected = io.connected();
                // If ALPN is h2 and we aren't http2_only already,
                // then we need to convert our pool checkout into
                let connecting = if connected.is_negotiated_h2() && !is_ver_h2 {
                    if let Some(lock) = connecting.alpn_h2(&pool) {
                        trace!("ALPN negotiated h2, updating pool");
                        lock
                    } else {
                        // Another connection has already upgraded,
                        // the pool checkout should finish up for us.
                        return Err(Error::new(ErrorKind::Canceled, "ALPN upgraded to HTTP/2"));
                    }
                } else {
                    connecting
                };

                let is_h2 = is_ver_h2 || connected.is_negotiated_h2();

                let tx = if is_h2 {
                    #[cfg(feature = "http2")]
                    {
                        let builder = h2_builder.as_ref().clone();
                        let (tx, conn) = builder.handshake(io).await.map_err(Error::tx)?;

                        trace!("http2 handshake complete, spawning background dispatcher task");
                        executor.execute(
                            conn.map_err(|_e| debug!("client connection error: {}", _e))
                                .map(|_| ()),
                        );

                        // Wait for 'conn' to ready up before we
                        // declare this tx as usable
                        tx.ready().await.map_err(Error::tx)?;
                        PoolTx::Http2(tx)
                    }
                    #[cfg(not(feature = "http2"))]
                    {
                        return Err(Error::new(
                            ErrorKind::UserUnsupportedVersion,
                            "HTTP/2 not supported",
                        ));
                    }
                } else {
                    #[cfg(feature = "http1")]
                    {
                        // Perform the HTTP/1.1 handshake on the provided I/O stream. More actions
                        // Uses the h1_builder to establish a connection, returning a sender (tx) for requests
                        // and a connection task (conn) that manages the connection lifecycle.
                        let builder = h1_builder.as_ref().clone();
                        let (mut tx, conn) = builder.handshake(io).await.map_err(Error::tx)?;

                        // Log that the HTTP/1.1 handshake has completed successfully.
                        // This indicates the connection is established and ready for request processing.
                        trace!("http1 handshake complete, spawning background dispatcher task");

                        // Create a oneshot channel to communicate errors from the connection task.
                        // err_tx sends errors from the connection task, and err_rx receives them
                        // to correlate connection failures with request readiness errors.
                        let (err_tx, err_rx) = tokio::sync::oneshot::channel();
                        // Spawn the connection task in the background using the executor.
                        // The task manages the HTTP/1.1 connection, including upgrades (e.g., WebSocket).
                        // Errors are sent via err_tx to ensure they can be checked if the sender (tx) fails.
                        executor.execute(
                            conn.with_upgrades()
                                .map_err(|e| {
                                    // Log the connection error at debug level for diagnostic purposes.
                                    debug!("client connection error: {:?}", e);
                                    // Log that the error is being sent to the error channel.
                                    trace!("sending connection error to error channel");
                                    // Send the error via the oneshot channel, ignoring send failures
                                    // (e.g., if the receiver is dropped, which is handled later).
                                    let _ = err_tx.send(e);
                                })
                                .map(|_| ()),
                        );

                        // Log that the client is waiting for the connection to be ready.
                        // Readiness indicates the sender (tx) can accept a request without blocking. More actions
                        trace!("waiting for connection to be ready");

                        // Check if the sender is ready to accept a request.
                        // This ensures the connection is fully established before proceeding.
                        // Wait for 'conn' to ready up before we
                        // declare this tx as usable
                        match tx.ready().await {
                            // If ready, the connection is usable for sending requests.
                            Ok(()) => {
                                // Log that the connection is ready for use.
                                trace!("connection is ready");
                                // Drop the error receiver, as it’s no longer needed since the sender is ready.
                                // This prevents waiting for errors that won’t occur in a successful case.
                                drop(err_rx);
                                // Wrap the sender in PoolTx::Http1 for use in the connection pool.
                                PoolTx::Http1(tx)
                            }
                            // If the sender fails with a closed channel error, check for a specific connection error.
                            // This distinguishes between a vague ChannelClosed error and an actual connection failure.
                            Err(e) if e.is_closed() => {
                                // Log that the channel is closed, indicating a potential connection issue.
                                trace!("connection channel closed, checking for connection error");
                                // Check the oneshot channel for a specific error from the connection task.
                                if let Ok(err) = err_rx.await {
                                    // Log the specific connection error for diagnostics.
                                    trace!("received connection error: {:?}", err);
                                    // Return the error wrapped in Error::tx to propagate it.
                                    return Err(Error::tx(err));
                                }
                                // If the error channel is closed, no specific error was sent.
                                // Fall back to the vague ChannelClosed error.
                                trace!(
                                    "error channel closed, returning the vague ChannelClosed error"
                                );
                                return Err(Error::tx(e));
                            }
                            // For other errors (e.g., timeout, I/O issues), propagate them directly.
                            // These are not ChannelClosed errors and don’t require error channel checks.
                            Err(e) => {
                                // Log the specific readiness failure for diagnostics.
                                trace!("connection readiness failed: {:?}", e);
                                // Return the error wrapped in Error::tx to propagate it.
                                return Err(Error::tx(e));
                            }
                        }
                    }
                    #[cfg(not(feature = "http1"))]
                    {
                        return Err(Error::new(
                            ErrorKind::UserUnsupportedVersion,
                            "HTTP/1 not supported",
                        ));
                    }
                };

                Ok(pool.pooled(
                    connecting,
                    PoolClient {
                        conn_info: connected,
                        tx,
                        _marker: std::marker::PhantomData,
                    },
                ))
            };

            Box::pin(async move {
                let connect = async {
                    match runtime {
                        Some(handle) => run_on(handle, establish)
                            .await
                            .map_err(|join_err| Error::new(ErrorKind::Connect, join_err))?,
                        None => establish.await,
                    }
                };
                match connect_timeout {
                    Some(timeout) => match tokio::time::timeout(timeout, connect).await {
                        Ok(result) => result,
                        Err(_) => Err(Error::new(
                            ErrorKind::Connect,
                            std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "connection timed out",
                            ),
                        )),
                    },
                    None => connect.await,
                }
            })
                as Pin<
                    Box<
                        dyn Future<
                                Output = Result<
                                    pool::Pooled<PoolClient<B>, ConnectIdentity>,
                                    Error,
                                >,
                            > + Send
                            + 'static,
                    >,
                >
        })
    }

    /// Register the callback that primes replacement connections.
    ///
    /// The pool invokes the hook when an idle connection enters its prewarm
    /// window, i.e. shortly before the connection would be rejected as stale.
    /// The hook establishes a fresh connection in the background so that the
    /// next request never pays for a cold connect.
    ///
    /// The hook is only invoked when a stale-after window is configured; see
    /// [`crate::ClientBuilder::pool_stale_after`].
    pub(crate) fn enable_prewarm(self: &Arc<Self>) {
        // The hook holds a weak reference to the client, so the pool never
        // keeps the client alive.
        let weak_client = Arc::downgrade(self);
        self.pool
            .set_prewarm_hook(Arc::new(move |key: &ConnectIdentity| {
                let weak_client = weak_client.clone();
                // The request is rebuilt from the pool key, so it must be owned by
                // the future: the hook is called with a borrowed key.
                let request = ConnectRequest::from_identity(key);
                let future: PrewarmFuture = Box::pin(async move {
                    let Some(client) = weak_client.upgrade() else {
                        return;
                    };
                    let Some(request) = request else {
                        return;
                    };
                    let connect = client.connect_to(request);
                    if let Err(err) = connect.await {
                        tracing::trace!("pool prewarm failed: {err}");
                    }
                    // `connect` is dropped here: the `Pooled`'s `Drop` reinserts
                    // the fresh connection into the idle list.
                });
                future
            }));
    }

    /// Pre-establish and pool connections to the given authorities so that
    /// subsequent requests hit an already-warm connection (no connect/TLS/handshake
    /// latency on the critical path).
    ///
    /// Each authority is connected in the background; the resulting pooled
    /// connection is kept alive by the pool (subject to the idle-timeout
    /// configured via [`crate::ClientBuilder::pool_idle_timeout`]) and reused by
    /// later requests. Failures are logged and ignored —
    /// warm-up is best-effort and never blocks the caller.
    ///
    /// This is a low-latency optimization: it trades a small amount of
    /// upfront connection traffic for dramatically lower tail latency on the
    /// first real request to each host.
    pub fn warm_up<I>(&self, authorities: I)
    where
        I: IntoIterator<Item = Uri>,
        I::IntoIter: Send + 'static,
    {
        for uri in authorities {
            let req = ConnectRequest::new(uri, None::<RequestOptions>);
            // `connect_to` returns a `Lazy` future that owns everything it
            // needs; driving it to completion establishes the connection and
            // (via `Pooled`'s `Drop`) reinserts it into the idle pool.
            let connect = self.connect_to(req);
            let executor = self.exec.clone();
            executor.execute(Box::pin(async move {
                if let Err(err) = connect.await {
                    trace!("warm_up connection failed: {err}");
                }
            }));
        }
    }

    /// Drive the HTTP/3 (QUIC) connect path and return a pooled connection.
    ///
    /// This is the h3 routing helper extracted from [`Self::connect_to`].
    /// It is invoked when the request's resolved version is `Ver::Http3`.
    ///
    /// Behavior:
    /// - If `h3_connector` is `Some`, acquire the pool's "connecting" lock
    ///   for `Ver::Http3` (dedups concurrent connect attempts per C-05),
    ///   drive the [`crate::client::conn::quic::QuicConnector`] via [`Oneshot`] to obtain an
    ///   [`H3Connection`], wrap it as `PoolTx::Http3`, and insert into the
    ///   pool.
    /// - If `h3_connector` is `None`, fail fast with
    ///   `ErrorKind::UserUnsupportedVersion`. This is the same error
    ///   returned by the request-validation match in [`Self::request`] when
    ///   the `http3` feature is disabled, so callers see a consistent error
    ///   regardless of which guard fires first.
    ///
    /// The returned boxed future's type matches the TCP branch's boxed
    /// future type in [`Self::connect_to`], so the `lazy` closure has a
    /// single concrete return type without a per-branch cast at the call
    /// site.
    #[cfg(feature = "http3")]
    #[expect(clippy::type_complexity)]
    fn connect_h3(
        h3_connector: Option<crate::client::conn::quic::QuicConnector>,
        pool: pool::Pool<PoolClient<B>, ConnectIdentity>,
        req: ConnectRequest,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<pool::Pooled<PoolClient<B>, ConnectIdentity>, Error>>
                + Send
                + 'static,
        >,
    > {
        match h3_connector {
            Some(h3_connector) => Box::pin(async move {
                // Acquire the pool's "connecting" lock for Ver::Http3.
                // The pool's `connecting` method dedups concurrent connect
                // attempts for HTTP/2 and HTTP/3 (C-05).
                let connecting = match pool.connecting(req.identify(), Ver::Http3) {
                    Some(lock) => lock,
                    None => {
                        return Err(Error::new_kind(ErrorKind::Canceled));
                    }
                };
                // Drive the QuicConnector to obtain an H3Connection.
                // `Oneshot::new` consumes the connector and request and
                // resolves to `Result<H3Connection, H3Error>`.
                let h3_conn = Oneshot::new(h3_connector, req)
                    .await
                    .map_err(|src| Error::new(ErrorKind::Connect, src))?;
                // Wrap in a PoolClient and insert into the pool.
                // `Connected::new()` is sufficient for h3 — the response
                // version is set by h3 itself (HTTP_3), not derived from
                // `Connected::alpn` (which has no H3 variant).
                Ok(pool.pooled(
                    connecting,
                    PoolClient {
                        conn_info: Connected::new(),
                        tx: PoolTx::Http3(h3_conn),
                        _marker: std::marker::PhantomData,
                    },
                ))
            }),
            None => Box::pin(futures_util::future::err(Error::new(
                ErrorKind::UserUnsupportedVersion,
                "HTTP/3 requested but no QuicConnector wired in",
            ))),
        }
    }
}

// ===== Alt-Svc cache accessors =====

impl<C, B> HttpClient<C, B> {
    /// Returns a reference to the [`AltSvcCache`].
    #[cfg(feature = "http3")]
    #[expect(dead_code)] // HTTP/3 Alt-Svc accessor; wired in by future tasks.
    pub(crate) const fn alt_svc_cache(&self) -> &Arc<AltSvcCache> {
        &self.alt_svc_cache
    }

    /// Returns true when the HTTP/3 path would bypass the proxy.
    ///
    /// QUIC runs over UDP, so it cannot be tunnelled through an HTTP
    /// `CONNECT` tunnel. The only proxy that can carry it is a SOCKS5 proxy
    /// that relays UDP, which the QUIC endpoint uses when the client's proxy
    /// configuration resolves to exactly one such proxy.
    ///
    /// When the request would be proxied by a proxy the QUIC endpoint
    /// cannot use, the HTTP/3 path must not be taken: connecting directly
    /// would expose the client's IP to the origin.
    #[cfg(feature = "http3")]
    fn h3_bypasses_proxy(&self, req: &ConnectRequest) -> bool {
        // The proxy that would handle the request.
        let proxy = match req.extra().proxy_selection() {
            crate::client::layer::config::ProxySelection::Inherit => self
                .proxies
                .iter()
                .find_map(|prox| prox.intercept(req.uri())),
            crate::client::layer::config::ProxySelection::Direct => None,
            crate::client::layer::config::ProxySelection::Rule(matcher) => {
                matcher.intercept(req.uri())
            }
        };

        let Some(proxy) = proxy else {
            // The request is not proxied at all.
            return false;
        };

        #[cfg(all(feature = "socks", feature = "http3"))]
        let crate::proxy::Intercepted::Proxy(intercept) = proxy else {
            // A Unix socket proxy cannot carry QUIC either.
            return true;
        };
        #[cfg(not(all(feature = "socks", feature = "http3")))]
        let crate::proxy::Intercepted::Proxy(_) = proxy else {
            // A Unix socket proxy cannot carry QUIC either.
            return true;
        };

        // The QUIC endpoint tunnels through this very SOCKS5 proxy, so the
        // traffic is proxied as well. Without the `socks` feature no proxy
        // can carry QUIC, so any proxied request bypasses the HTTP/3 path.
        #[cfg(all(feature = "socks", feature = "http3"))]
        if let Some(relay) = self
            .h3_connector
            .as_ref()
            .and_then(crate::client::conn::quic::QuicConnector::socks5_proxy)
            && relay.uri == intercept.uri().to_string()
        {
            return false;
        }

        true
    }

    /// Test helper: checks whether the Alt-Svc cache has a non-expired
    /// entry for the given authority `(host, port)`.
    ///
    /// `#[doc(hidden)]` — exposed for integration tests only
    /// (`crates/hpx/tests/http3.rs`). Not part of the stable public API.
    #[cfg(feature = "http3")]
    #[doc(hidden)]
    /// Cache keys include the scheme; this checks both `http` and `https`.
    pub fn __test_alt_svc_cache_has_entry(&self, host: &str, port: u16) -> bool {
        ["http", "https"].iter().any(|scheme| {
            self.alt_svc_cache
                .get(&(format!("{scheme}://{host}"), port))
                .is_some()
        })
    }

    /// Test helper: checks whether the H3 failure tracker has blocked
    /// the given authority `(host, port)`.
    ///
    /// `#[doc(hidden)]` — exposed for integration tests only
    /// (`crates/hpx/tests/http3.rs`). Not part of the stable public API.
    #[cfg(feature = "http3")]
    #[doc(hidden)]
    /// Tracker keys include the scheme; this checks both `http` and `https`.
    pub fn __test_h3_failure_tracker_is_blocked(&self, host: &str, port: u16) -> bool {
        ["http", "https"].iter().any(|scheme| {
            self.h3_failure_tracker
                .is_blocked(&(format!("{scheme}://{host}"), port))
        })
    }
}

impl<C, B> tower::Service<Request<B>> for HttpClient<C, B>
where
    C: tower::Service<ConnectRequest> + Clone + Send + Sync + 'static,
    C::Response: AsyncRead + AsyncWrite + Connection + Unpin + Send + 'static,
    C::Error: Into<BoxError>,
    C::Future: Unpin + Send + 'static,
    B: Body + ReplayBody + Send + 'static + Unpin,
    B::Data: Send + Into<Bytes>,
    B::Error: Into<BoxError>,
{
    type Response = Response<Incoming>;
    type Error = Error;
    type Future = ResponseFuture;

    fn poll_ready(&mut self, _: &mut task::Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: Request<B>) -> Self::Future {
        self.request(req)
    }
}

impl<C, B> tower::Service<Request<B>> for &'_ HttpClient<C, B>
where
    C: tower::Service<ConnectRequest> + Clone + Send + Sync + 'static,
    C::Response: AsyncRead + AsyncWrite + Connection + Unpin + Send + 'static,
    C::Error: Into<BoxError>,
    C::Future: Unpin + Send + 'static,
    B: Body + ReplayBody + Send + 'static + Unpin,
    B::Data: Send + Into<Bytes>,
    B::Error: Into<BoxError>,
{
    type Response = Response<Incoming>;
    type Error = Error;
    type Future = ResponseFuture;

    fn poll_ready(&mut self, _: &mut task::Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: Request<B>) -> Self::Future {
        self.request(req)
    }
}

impl<C: Clone, B> Clone for HttpClient<C, B> {
    fn clone(&self) -> Self {
        // Optimization: The connection builders are behind an `Arc` (see their
        // field docs), so cloning them here is a refcount bump rather than the
        // ~500 byte deep copy it used to be. They are only detached on requests
        // that apply per-request overrides, via `Arc::make_mut`.
        Self {
            config: self.config,
            exec: self.exec.clone(),
            #[cfg(feature = "http1")]
            h1_builder: self.h1_builder.clone(),
            #[cfg(feature = "http2")]
            h2_builder: self.h2_builder.clone(),
            connector: Arc::clone(&self.connector),
            #[cfg(feature = "http3")]
            h3_connector: self.h3_connector.clone(),
            #[cfg(feature = "http3")]
            alt_svc_cache: self.alt_svc_cache.clone(),
            #[cfg(feature = "http3")]
            proxies: self.proxies.clone(),
            #[cfg(feature = "http3")]
            h3_failure_tracker: self.h3_failure_tracker.clone(),
            pool: self.pool.clone(),
        }
    }
}

/// A pooled HTTP connection that can send requests
struct PoolClient<B> {
    conn_info: Connected,
    tx: PoolTx<B>,
    _marker: std::marker::PhantomData<B>,
}

enum PoolTx<B> {
    #[cfg(feature = "http1")]
    Http1(conn::http1::SendRequest<B>),
    #[cfg(feature = "http2")]
    Http2(conn::http2::SendRequest<B>),
    /// HTTP/3 connection carrier. Gated on the `http3` Cargo feature per [C-01].
    /// Uses `Shared` reservation semantics (one connection per authority serves
    /// many streams), mirroring `Http2` (C-05). `H3Connection` does not carry
    /// the `B` type parameter (it uses `Bytes` internally via
    /// `hpx_h3::client::SendRequest<hpx_h3::quinn::OpenStreams, Bytes>`); the `B` on
    /// `PoolTx<B>` is preserved for the `Http1`/`Http2` variants and the
    /// `None` fallback.
    #[cfg(feature = "http3")]
    Http3(H3Connection),
    #[cfg(not(any(feature = "http1", feature = "http2")))]
    None(std::marker::PhantomData<B>),
}

// ===== impl PoolClient =====

impl<B> PoolClient<B> {
    fn poll_ready(&mut self, cx: &mut task::Context<'_>) -> Poll<Result<(), Error>> {
        match self.tx {
            #[cfg(feature = "http1")]
            PoolTx::Http1(ref mut tx) => tx.poll_ready(cx).map_err(Error::closed),
            #[cfg(feature = "http2")]
            PoolTx::Http2(_) => Poll::Ready(Ok(())),
            // HTTP/3 connections are always ready: `H3Connection::send_request`
            // is `Clone` and multiplexes streams over a single QUIC connection
            // (no per-stream readiness gate). Pool validity is checked via
            // `is_open` -> `H3Connection::is_valid`.
            #[cfg(feature = "http3")]
            PoolTx::Http3(_) => Poll::Ready(Ok(())),
            #[cfg(not(any(feature = "http1", feature = "http2")))]
            PoolTx::None(_) => Poll::Ready(Ok(())),
        }
    }

    const fn is_http1(&self) -> bool {
        !self.is_http2() && !self.is_http3()
    }

    const fn is_http2(&self) -> bool {
        match self.tx {
            #[cfg(feature = "http1")]
            PoolTx::Http1(_) => false,
            #[cfg(feature = "http2")]
            PoolTx::Http2(_) => true,
            #[cfg(feature = "http3")]
            PoolTx::Http3(_) => false,
            #[cfg(not(any(feature = "http1", feature = "http2")))]
            PoolTx::None(_) => false,
        }
    }

    /// Returns `true` if this pooled connection is an HTTP/3 (QUIC) connection.
    /// Mirrors `is_http2()`; used by `can_share()` to apply `Shared` reservation
    /// semantics for both HTTP/2 and HTTP/3 (C-05).
    const fn is_http3(&self) -> bool {
        match self.tx {
            #[cfg(feature = "http1")]
            PoolTx::Http1(_) => false,
            #[cfg(feature = "http2")]
            PoolTx::Http2(_) => false,
            #[cfg(feature = "http3")]
            PoolTx::Http3(_) => true,
            #[cfg(not(any(feature = "http1", feature = "http2")))]
            PoolTx::None(_) => false,
        }
    }

    fn is_poisoned(&self) -> bool {
        self.conn_info.poisoned()
    }

    fn is_ready(&self) -> bool {
        match self.tx {
            #[cfg(feature = "http1")]
            PoolTx::Http1(ref tx) => tx.is_ready(),
            #[cfg(feature = "http2")]
            PoolTx::Http2(ref tx) => tx.is_ready(),
            // `H3Connection` is always "ready" in the h2 sense: stream
            // multiplexing means there's no per-connection readiness gate.
            // Pool validity is checked separately via `is_open`.
            #[cfg(feature = "http3")]
            PoolTx::Http3(_) => true,
            #[cfg(not(any(feature = "http1", feature = "http2")))]
            PoolTx::None(_) => true,
        }
    }
}

impl<B: Body + ReplayBody + 'static> PoolClient<B> {
    #[expect(clippy::result_large_err)]
    fn try_send_request(
        &mut self,
        req: Request<B>,
    ) -> impl Future<Output = Result<Response<Incoming>, ConnTrySendError<Request<B>>>>
    where
        B: Send + Unpin,
        B::Data: Into<Bytes> + Send,
        B::Error: Into<crate::client::core::BoxError>,
    {
        // When `http3` is enabled, all match arms must agree on a single
        // future type. The h1/h2 arms are wrapped in an outer `Either::Left`
        // (which itself may contain an inner `Either` for the h1/h2 split),
        // and the h3 arm returns `Either::Right(std::future::ready(Err(...)))`
        // with a typed error indicating h3 request driving is T1.9 scope.
        //
        // When `http3` is disabled, the original h1/h2/`None` matching is
        // preserved unchanged (no extra `Either` wrapping, no h3 arm).
        #[cfg(feature = "http3")]
        {
            match self.tx {
                #[cfg(feature = "http1")]
                PoolTx::Http1(ref mut tx) => {
                    #[cfg(feature = "http2")]
                    {
                        Either::Left(Either::Left(tx.try_send_request(req)))
                    }
                    #[cfg(not(feature = "http2"))]
                    {
                        Either::Left(tx.try_send_request(req))
                    }
                }
                #[cfg(feature = "http2")]
                PoolTx::Http2(ref mut tx) => {
                    #[cfg(feature = "http1")]
                    {
                        Either::Left(Either::Right(tx.try_send_request(req)))
                    }
                    #[cfg(not(feature = "http1"))]
                    {
                        Either::Left(tx.try_send_request(req))
                    }
                }
                PoolTx::Http3(ref conn) => {
                    // Clone the `SendRequest` (h3-quinn's `OpenStreams: Clone`)
                    // and drive the request lifecycle in a boxed future. The
                    // cast to `Pin<Box<dyn Future<...> + Send>>` unifies the
                    // h3 branch's future type with the h1/h2 branches' future
                    // type (`Either::Left(...)`) so the match has a single
                    // concrete return type.
                    let mut send_request = conn.send_request.clone();
                    #[cfg(any(feature = "http1", feature = "http2"))]
                    {
                        Either::Right(Box::pin(async move {
                            crate::client::core::http3::drive_request(&mut send_request, req)
                                .await
                                .map_err(|(error, message)| ConnTrySendError { error, message })
                        })
                            as Pin<
                                Box<
                                    dyn Future<
                                            Output = Result<
                                                Response<Incoming>,
                                                ConnTrySendError<Request<B>>,
                                            >,
                                        > + Send,
                                >,
                            >)
                    }
                    #[cfg(not(any(feature = "http1", feature = "http2")))]
                    {
                        Box::pin(async move {
                            crate::client::core::http3::drive_request(&mut send_request, req)
                                .await
                                .map_err(|(error, message)| ConnTrySendError { error, message })
                        })
                            as Pin<
                                Box<
                                    dyn Future<
                                            Output = Result<
                                                Response<Incoming>,
                                                ConnTrySendError<Request<B>>,
                                            >,
                                        > + Send,
                                >,
                            >
                    }
                }
                #[cfg(not(any(feature = "http1", feature = "http2")))]
                PoolTx::None(_) => {
                    #[cfg(any(feature = "http1", feature = "http2"))]
                    {
                        Either::Right(std::future::ready(Err(ConnTrySendError {
                            error: crate::client::core::Error::new_user_service(Error::new(
                                ErrorKind::UserUnsupportedVersion,
                                "No HTTP version enabled",
                            )),
                            message: Some(req),
                        })))
                    }
                    #[cfg(not(any(feature = "http1", feature = "http2")))]
                    {
                        Box::pin(std::future::ready(Err(ConnTrySendError {
                            error: crate::client::core::Error::new_user_service(Error::new(
                                ErrorKind::UserUnsupportedVersion,
                                "No HTTP version enabled",
                            )),
                            message: Some(req),
                        })))
                            as Pin<
                                Box<
                                    dyn Future<
                                            Output = Result<
                                                Response<Incoming>,
                                                ConnTrySendError<Request<B>>,
                                            >,
                                        > + Send,
                                >,
                            >
                    }
                }
            }
        }
        #[cfg(not(feature = "http3"))]
        {
            match self.tx {
                #[cfg(feature = "http1")]
                PoolTx::Http1(ref mut tx) => {
                    #[cfg(feature = "http2")]
                    {
                        Either::Left(tx.try_send_request(req))
                    }
                    #[cfg(not(feature = "http2"))]
                    {
                        tx.try_send_request(req)
                    }
                }
                #[cfg(feature = "http2")]
                PoolTx::Http2(ref mut tx) => {
                    #[cfg(feature = "http1")]
                    {
                        Either::Right(tx.try_send_request(req))
                    }
                    #[cfg(not(feature = "http1"))]
                    {
                        tx.try_send_request(req)
                    }
                }
                #[cfg(not(any(feature = "http1", feature = "http2")))]
                PoolTx::None(_) => std::future::ready(Err(ConnTrySendError {
                    error: crate::client::core::Error::new_user_service(Error::new(
                        ErrorKind::UserUnsupportedVersion,
                        "No HTTP version enabled",
                    )),
                    message: Some(req),
                })),
            }
        }
    }
}

impl<B> pool::Poolable for PoolClient<B>
where
    B: Send + 'static + Unpin,
{
    fn is_open(&self) -> bool {
        if self.is_poisoned() {
            return false;
        }
        // For HTTP/3, delegate to `H3Connection::is_valid` which checks the
        // `is_broken` flag (set by the driver task when `poll_close` resolves)
        // and the idle timeout. `Duration::MAX` skips the idle check because
        // the pool's `Expiration` handles idle eviction separately. For other
        // variants, fall back to `is_ready()` (existing behavior).
        #[cfg(feature = "http3")]
        {
            if let PoolTx::Http3(ref conn) = self.tx {
                return conn.is_valid(Duration::MAX);
            }
        }
        self.is_ready()
    }

    fn reserve(self) -> pool::Reservation<Self> {
        match self.tx {
            #[cfg(feature = "http1")]
            PoolTx::Http1(tx) => pool::Reservation::Unique(Self {
                conn_info: self.conn_info,
                tx: PoolTx::Http1(tx),
                _marker: std::marker::PhantomData,
            }),
            #[cfg(feature = "http2")]
            PoolTx::Http2(tx) => {
                let b = Self {
                    conn_info: self.conn_info.clone(),
                    tx: PoolTx::Http2(tx.clone()),
                    _marker: std::marker::PhantomData,
                };
                let a = Self {
                    conn_info: self.conn_info,
                    tx: PoolTx::Http2(tx),
                    _marker: std::marker::PhantomData,
                };
                pool::Reservation::Shared(a, b)
            }
            // HTTP/3 uses `Shared` reservation semantics (C-05): one QUIC
            // connection per authority serves many concurrent streams. We
            // clone the `send_request` (h3-quinn's `OpenStreams: Clone`),
            // `is_broken` (Arc<AtomicBool>), and `idle_at` (Copy) into a
            // second `H3Connection`. The original `close_rx` stays with
            // copy `a` (the pool's retained copy); copy `b` (returned to
            // the caller) gets a closed dummy channel (sender dropped
            // immediately). This is correct for T1.7 because `is_valid`
            // only reads `is_broken`, not `close_rx`; the terminal error
            // retrieval via `close_rx` is T1.9 scope.
            #[cfg(feature = "http3")]
            PoolTx::Http3(conn) => {
                let b = Self {
                    conn_info: self.conn_info.clone(),
                    tx: PoolTx::Http3(H3Connection {
                        send_request: conn.send_request.clone(),
                        close_rx: {
                            let (close_tx, close_rx) = tokio::sync::mpsc::channel(1);
                            drop(close_tx);
                            close_rx
                        },
                        idle_at: conn.idle_at,
                        is_broken: conn.is_broken.clone(),
                        used_0rtt: conn.used_0rtt.clone(),
                    }),
                    _marker: std::marker::PhantomData,
                };
                let a = Self {
                    conn_info: self.conn_info,
                    tx: PoolTx::Http3(conn),
                    _marker: std::marker::PhantomData,
                };
                pool::Reservation::Shared(a, b)
            }
            #[cfg(not(any(feature = "http1", feature = "http2")))]
            PoolTx::None(_) => pool::Reservation::Unique(PoolClient {
                conn_info: self.conn_info,
                tx: PoolTx::None(std::marker::PhantomData),
                _marker: std::marker::PhantomData,
            }),
        }
    }

    fn can_share(&self) -> bool {
        // HTTP/2 and HTTP/3 both support stream multiplexing over a single
        // connection, so both use `Shared` reservation semantics (C-05).
        self.is_http2() || self.is_http3()
    }
}

/// A `Future` that will resolve to an HTTP Response.
#[must_use = "futures do nothing unless polled"]
pub struct ResponseFuture {
    inner: Pin<Box<dyn Future<Output = Result<Response<Incoming>, Error>> + Send>>,
}

impl fmt::Debug for ResponseFuture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResponseFuture").finish_non_exhaustive()
    }
}

// ===== impl ResponseFuture =====

impl ResponseFuture {
    #[inline]
    pub(super) fn new<F>(value: F) -> Self
    where
        F: Future<Output = Result<Response<Incoming>, Error>> + Send + 'static,
    {
        Self {
            inner: Box::pin(value),
        }
    }
}

impl Future for ResponseFuture {
    type Output = Result<Response<Incoming>, Error>;

    #[inline]
    fn poll(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Self::Output> {
        self.inner.as_mut().poll(cx)
    }
}

/// A builder to configure a new [`HttpClient`].
#[derive(Clone)]
pub struct Builder {
    config: Config,
    exec: Exec,

    #[cfg(feature = "http1")]
    h1: conn::http1::Builder,
    #[cfg(feature = "http2")]
    h2: conn::http2::Builder<Exec>,
    /// HTTP/3 (QUIC) connector. `Some` when the caller (typically
    /// `Client::build` or a test escape hatch) supplied a `QuicConnector`.
    /// Passed through to `HttpClient` verbatim by `Builder::build`.
    #[cfg(feature = "http3")]
    h3_connector: Option<crate::client::conn::quic::QuicConnector>,
    /// Pre-built Alt-Svc cache. When `Some`, used directly instead of
    /// creating a new one. Set via `Builder::alt_svc_cache` by
    /// `ClientBuilder::build` so the cache can be shared with `Client`.
    #[cfg(feature = "http3")]
    alt_svc_cache: Option<Arc<AltSvcCache>>,
    /// Pre-built H3 failure tracker. When `Some`, used directly instead
    /// of creating a new one with the default 60s cooldown.
    #[cfg(feature = "http3")]
    h3_failure_tracker: Option<Arc<H3FailureTracker>>,
    /// The client-level proxy rules, shared with the TCP connector.
    ///
    /// The HTTP/3 path uses them to detect requests that would be proxied,
    /// because QUIC cannot be tunnelled through an HTTP or SOCKS proxy.
    #[cfg(feature = "http3")]
    proxies: Arc<Vec<crate::proxy::Matcher>>,
    pool_config: pool::Config,
    pool_timer: Option<ArcTimer>,
}

impl fmt::Debug for Builder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Builder").finish_non_exhaustive()
    }
}

// ===== impl Builder =====

impl Builder {
    /// Construct a new Builder.
    pub fn new<E>(executor: E) -> Self
    where
        E: Executor<BoxSendFuture> + Send + Sync + Clone + 'static,
    {
        let exec = Exec::new(executor);
        Self {
            config: Config {
                retry_canceled_requests: true,
                set_host: true,
                ver: Ver::Auto,
                connect_timeout: None,
            },
            exec: exec.clone(),

            #[cfg(feature = "http1")]
            h1: conn::http1::Builder::new(),
            #[cfg(feature = "http2")]
            h2: conn::http2::Builder::new(exec),
            #[cfg(feature = "http3")]
            h3_connector: None,
            #[cfg(feature = "http3")]
            alt_svc_cache: None,
            #[cfg(feature = "http3")]
            h3_failure_tracker: None,
            #[cfg(feature = "http3")]
            proxies: Arc::new(Vec::new()),
            pool_config: pool::Config {
                idle_timeout: Some(Duration::from_secs(90)),
                max_idle_per_host: usize::MAX,
                max_pool_size: None,
                stale_after: None,
            },
            pool_timer: None,
        }
    }
    /// Set the client-level connection timeout.
    pub(crate) const fn connect_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.config.connect_timeout = timeout;
        self
    }

    /// Set an optional timeout for idle sockets being kept-alive.
    /// A `Timer` is required for this to take effect. See `Builder::pool_timer`
    ///
    /// Pass `None` to disable timeout.
    ///
    /// Default is 90 seconds.
    #[inline]
    pub fn pool_idle_timeout<D>(mut self, val: D) -> Self
    where
        D: Into<Option<Duration>>,
    {
        self.pool_config.idle_timeout = val.into();
        self
    }

    /// Reject idle connections older than `stale_after`, even when the idle
    /// timeout has not elapsed.
    ///
    /// This closes the half-open-connection window where a server or NAT has
    /// silently dropped an idle socket that `is_open()` still reports as live.
    /// `None` (the default) keeps the legacy `idle_timeout`-only behaviour.
    #[inline]
    pub fn pool_stale_after<D>(mut self, val: D) -> Self
    where
        D: Into<Option<Duration>>,
    {
        self.pool_config.stale_after = val.into();
        self
    }

    /// Sets the maximum idle connection per host allowed in the pool.
    ///
    /// Default is `usize::MAX` (no limit).
    #[inline]
    pub const fn pool_max_idle_per_host(mut self, max_idle: usize) -> Self {
        self.pool_config.max_idle_per_host = max_idle;
        self
    }

    /// Sets the maximum number of connections in the pool.
    ///
    /// Default is `None` (no limit).
    #[inline]
    pub fn pool_max_size(mut self, max_size: impl Into<Option<NonZeroU32>>) -> Self {
        self.pool_config.max_pool_size = max_size.into();
        self
    }

    /// Set whether the connection **must** use HTTP/2.
    ///
    /// The destination must either allow HTTP2 Prior Knowledge, or the
    /// `Connect` should be configured to do use ALPN to upgrade to `h2`
    /// as part of the connection process. This will not make the `HttpClient`
    /// utilize ALPN by itself.
    ///
    /// Note that setting this to true prevents HTTP/1 from being allowed.
    ///
    /// Default is false.
    #[inline]
    pub const fn http2_only(mut self, val: bool) -> Self {
        self.config.ver = if val { Ver::Http2 } else { Ver::Auto };
        self
    }

    /// Set whether the connection **must** use HTTP/3 over QUIC.
    ///
    /// When `true`, requests are routed through the configured `QuicConnector`
    /// (set via [`Builder::h3_connector`]) instead of the TCP connector, and
    /// `connect_to` takes the `Ver::Http3` branch. When `false`, the version
    /// falls back to `Ver::Auto` (TCP ALPN-based selection between HTTP/1 and
    /// HTTP/2).
    ///
    /// When `true` but no `QuicConnector` is wired in, h3 requests fail at
    /// runtime with `ErrorKind::UserUnsupportedVersion` ("HTTP/3 requested
    /// but no QuicConnector wired in") from the `Ver::Http3` branch of
    /// `connect_to`.
    ///
    /// Default is false.
    #[cfg(feature = "http3")]
    #[inline]
    pub const fn http3_only(mut self, val: bool) -> Self {
        self.config.ver = if val { Ver::Http3 } else { Ver::Auto };
        self
    }

    /// Provide a timer to be used for http2
    ///
    /// See the documentation of [`http2::client::Builder::timer`] for more
    /// details.
    ///
    /// [`http2::client::Builder::timer`]: https://docs.rs/http2/latest/http2/client/struct.Builder.html#method.timer
    #[cfg(feature = "http2")]
    #[inline]
    pub fn http2_timer<M>(mut self, timer: M) -> Self
    where
        M: Timer + Send + Sync + 'static,
    {
        self.h2.timer(timer);
        self
    }

    /// Provide a configuration for HTTP/1.
    #[cfg(feature = "http1")]
    #[inline]
    pub fn http1_options<O>(mut self, opts: O) -> Self
    where
        O: Into<Option<Http1Options>>,
    {
        if let Some(opts) = opts.into() {
            self.h1.options(opts);
        }

        self
    }

    /// Provide a configuration for HTTP/2.
    #[cfg(feature = "http2")]
    #[inline]
    pub fn http2_options<O>(mut self, opts: O) -> Self
    where
        O: Into<Option<Http2Options>>,
    {
        if let Some(opts) = opts.into() {
            self.h2.options(opts);
        }
        self
    }

    /// Provide a timer to be used for timeouts and intervals in connection pools.
    #[inline]
    pub fn pool_timer<M>(mut self, timer: M) -> Self
    where
        M: Timer + Clone + Send + Sync + 'static,
    {
        self.pool_timer = Some(ArcTimer::new(timer));
        self
    }

    /// Set whether to retry requests that get disrupted before ever starting
    /// to write.
    ///
    /// This means a request that is queued, and gets given an idle, reused
    /// connection, and then encounters an error immediately as the idle
    /// connection was found to be unusable.
    ///
    /// When this is set to `false`, the related `ResponseFuture` would instead
    /// resolve to an `Error::Cancel`.
    ///
    /// Default is `true`.
    #[inline]
    pub const fn retry_canceled_requests(mut self, val: bool) -> Self {
        self.config.retry_canceled_requests = val;
        self
    }

    /// Set whether to automatically add the `Host` header to requests.
    ///
    /// If true, and a request does not include a `Host` header, one will be
    /// added automatically, derived from the authority of the `Uri`.
    ///
    /// Default is `true`.
    #[inline]
    pub const fn set_host(mut self, val: bool) -> Self {
        self.config.set_host = val;
        self
    }

    /// Inject a pre-constructed `QuicConnector` for HTTP/3 (QUIC) requests.
    ///
    /// When `Some` and `Ver::Http3` is selected (via `http3_only()` or
    /// `http3_prior_knowledge()`), `connect_to` routes through this
    /// connector instead of the TCP connector. When `None`, h3 requests
    /// fail with `ErrorKind::UserUnsupportedVersion` at the
    /// `try_send_request` layer.
    ///
    /// This is the integration point used by `Client::build` (which
    /// constructs a `QuicConnector` from `Config::http3_options` /
    /// `Config::quic_config` when `http_version_pref == Http3`) and by
    /// the `__test_with_quic_connector` escape hatch on `ClientBuilder`.
    #[cfg(feature = "http3")]
    #[inline]
    pub(crate) fn h3_connector(
        mut self,
        connector: crate::client::conn::quic::QuicConnector,
    ) -> Self {
        self.h3_connector = Some(connector);
        self
    }

    /// Inject a pre-built `Arc<AltSvcCache>` for sharing between
    /// `HttpClient` and `Client`.
    #[cfg(feature = "http3")]
    #[inline]
    pub(crate) fn alt_svc_cache(mut self, cache: Arc<AltSvcCache>) -> Self {
        self.alt_svc_cache = Some(cache);
        self
    }

    /// Inject a pre-built `Arc<H3FailureTracker>` for sharing between
    /// `HttpClient` and `Client`.
    #[cfg(feature = "http3")]
    #[inline]
    pub(crate) fn h3_failure_tracker(mut self, tracker: Arc<H3FailureTracker>) -> Self {
        self.h3_failure_tracker = Some(tracker);
        self
    }

    /// Provide the client-level proxy rules.
    ///
    /// The HTTP/3 path needs them to detect requests that would be sent
    /// through a proxy: QUIC has no proxy support, so those requests must
    /// fall back to TCP instead of bypassing the proxy.
    #[cfg(feature = "http3")]
    #[inline]
    pub(crate) fn proxies(mut self, proxies: Arc<Vec<crate::proxy::Matcher>>) -> Self {
        self.proxies = proxies;
        self
    }

    /// Combine the configuration of this builder with a connector to create a `HttpClient`.
    pub fn build<C, B>(self, connector: C) -> HttpClient<C, B>
    where
        C: tower::Service<ConnectRequest> + Clone + Send + Sync + 'static,
        C::Response: AsyncRead + AsyncWrite + Connection + Unpin + Send + 'static,
        C::Error: Into<BoxError>,
        C::Future: Unpin + Send + 'static,
        B: Body + ReplayBody + Send + 'static,
        B::Data: Send,
    {
        let exec = self.exec.clone();
        let timer = self.pool_timer.clone();
        HttpClient {
            config: self.config,
            exec: exec.clone(),

            #[cfg(feature = "http1")]
            h1_builder: Arc::new(self.h1),
            #[cfg(feature = "http2")]
            h2_builder: Arc::new(self.h2),
            #[cfg(feature = "http3")]
            h3_connector: self.h3_connector,
            #[cfg(feature = "http3")]
            alt_svc_cache: self
                .alt_svc_cache
                .unwrap_or_else(|| Arc::new(AltSvcCache::new())),
            #[cfg(feature = "http3")]
            h3_failure_tracker: self
                .h3_failure_tracker
                .unwrap_or_else(|| Arc::new(H3FailureTracker::new(Duration::from_secs(60)))),
            #[cfg(feature = "http3")]
            proxies: self.proxies,
            connector: Arc::new(connector),
            pool: pool::Pool::new(self.pool_config, exec, timer),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{num::NonZeroU32, time::Duration};

    use http::Uri;

    #[cfg(feature = "http3")]
    use super::method_is_idempotent;
    use super::{ConnectRequest, PoisonOnCancel, Ver};
    use crate::client::{conn::Connected, layer::config::RequestOptions};

    #[cfg(feature = "http3")]
    #[test]
    fn connect_request_0rtt_is_opt_in() {
        let mut request = ConnectRequest::new(
            Uri::from_static("https://example.com/"),
            None::<RequestOptions>,
        );
        assert!(!request.allow_0rtt());
        request.set_allow_0rtt(true);
        assert!(request.allow_0rtt());
    }

    #[cfg(feature = "http3")]
    #[test]
    fn only_idempotent_methods_allow_0rtt() {
        for method in [
            http::Method::GET,
            http::Method::HEAD,
            http::Method::OPTIONS,
            http::Method::TRACE,
            http::Method::PUT,
            http::Method::DELETE,
        ] {
            assert!(method_is_idempotent(&method), "{method}");
        }
        for method in [
            http::Method::POST,
            http::Method::PATCH,
            http::Method::CONNECT,
        ] {
            assert!(!method_is_idempotent(&method), "{method}");
        }
    }

    #[test]
    fn poison_on_cancel_poisons_only_unfinished_requests() {
        let cancelled = Connected::new();
        drop(PoisonOnCancel {
            pill: cancelled.poison_pill_handle(),
            completed: false,
        });
        assert!(cancelled.poisoned());

        let finished = Connected::new();
        let mut guard = PoisonOnCancel {
            pill: finished.poison_pill_handle(),
            completed: false,
        };
        guard.complete();
        drop(guard);
        assert!(!finished.poisoned());
    }

    /// The pool prewarm rebuilds a connect request from the pool key, so the
    /// rebuilt request must produce the very same identity.
    #[test]
    fn connect_request_round_trips_through_a_pool_identity() {
        let uri: Uri = "https://example.com/v1/orders?page=2".parse().expect("uri");
        let request = ConnectRequest::new(uri, None::<RequestOptions>);
        let identity = request.identify();

        let rebuilt = ConnectRequest::from_identity(&identity).expect("rebuilt request");
        assert_eq!(rebuilt.identify(), identity);
        assert_eq!(rebuilt.uri().scheme_str(), Some("https"));
        assert_eq!(
            rebuilt
                .uri()
                .authority()
                .map(|authority| authority.as_str()),
            Some("example.com")
        );
    }
    #[test]
    fn builder_setters_update_pool_and_protocol_config() {
        use super::Builder;
        use crate::client::core::rt::{TokioExecutor, TokioTimer};

        let mut builder = Builder::new(TokioExecutor::new())
            .pool_idle_timeout(Some(Duration::from_secs(10)))
            .pool_stale_after(Some(Duration::from_secs(20)))
            .pool_max_idle_per_host(3)
            .pool_max_size(NonZeroU32::new(4))
            .pool_timer(TokioTimer::new())
            .http2_only(true);
        assert_eq!(
            builder.pool_config.idle_timeout,
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            builder.pool_config.stale_after,
            Some(Duration::from_secs(20))
        );
        assert_eq!(builder.pool_config.max_idle_per_host, 3);
        assert_eq!(builder.pool_config.max_pool_size, NonZeroU32::new(4));
        assert!(builder.pool_timer.is_some());
        assert!(matches!(builder.config.ver, Ver::Http2));

        builder = builder
            .http2_only(false)
            .retry_canceled_requests(false)
            .set_host(false);
        assert!(matches!(builder.config.ver, Ver::Auto));
        assert!(!builder.config.retry_canceled_requests);
        assert!(!builder.config.set_host);

        #[cfg(feature = "http3")]
        {
            builder = builder.http3_only(true);
            assert!(matches!(builder.config.ver, Ver::Http3));
            builder = builder.http3_only(false);
            assert!(matches!(builder.config.ver, Ver::Auto));
        }

        #[cfg(feature = "http1")]
        {
            builder = builder.http1_options(crate::http1::Http1Options::default());
        }
        #[cfg(feature = "http2")]
        {
            builder = builder
                .http2_options(crate::http2::Http2Options::default())
                .http2_timer(TokioTimer::new());
        }
        assert!(format!("{builder:?}").contains("Builder"));
    }
}
