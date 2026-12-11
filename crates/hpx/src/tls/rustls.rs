#![expect(unused)]
use std::{
    borrow::Cow,
    collections::HashMap,
    fmt::{self, Debug, Write as _},
    future::Future,
    hash::{DefaultHasher, Hash, Hasher},
    io,
    pin::Pin,
    sync::{Arc, OnceLock},
    task::{Context, Poll},
};

use http::Uri;
use rustls::{
    ClientConfig, DEFAULT_VERSIONS, DigitallySignedStruct, KeyLog as RustlsKeyLog, SignatureScheme,
    SupportedProtocolVersion,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    version::{TLS12, TLS13},
};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_rustls::{TlsConnector as RustlsConnector, client::TlsStream};
use tower::Service;

use crate::{
    Error,
    client::{ConnectRequest, Connected, Connection},
    error::BoxError,
    ext::UriExt,
    tls::{AlpnProtocol, AlpsProtocol, CertStore, Identity, KeyLog, TlsOptions, TlsVersion},
};

const SUPPORTED_TLS12: &SupportedProtocolVersion = &TLS12;
const SUPPORTED_TLS13: &SupportedProtocolVersion = &TLS13;
static TLS12_ONLY: &[&SupportedProtocolVersion] = &[SUPPORTED_TLS12];
static TLS13_ONLY: &[&SupportedProtocolVersion] = &[SUPPORTED_TLS13];

/// Builds for [`HandshakeConfig`].
pub(crate) struct HandshakeConfigBuilder {
    settings: HandshakeConfig,
}

/// Settings for [`TlsConnector`]
#[derive(Clone, Default)]
pub(crate) struct HandshakeConfig {
    verify_hostname: bool,
    alpn_protocols: Option<Vec<Vec<u8>>>,
}

impl HandshakeConfigBuilder {
    /// Skips the session ticket.
    ///
    /// rustls manages tickets internally; the option is accepted for API
    /// compatibility but has no effect on this backend.
    pub(crate) fn no_ticket(self, _skip: bool) -> Self {
        tracing::warn!("rustls backend: `no_ticket` is not supported and was ignored");
        self
    }

    /// Enables or disables ECH grease.
    ///
    /// Not supported by the rustls backend; ignored with a warning so silent
    /// fingerprint divergence from BoringSSL cannot go unnoticed.
    pub(crate) fn enable_ech_grease(self, _enable: bool) -> Self {
        tracing::warn!("rustls backend: `enable_ech_grease` is not supported and was ignored");
        self
    }

    /// Sets hostname verification.
    ///
    /// rustls verifies the host name as part of the certificate check, and
    /// the public API does not allow skipping only that step. Disabling the
    /// hostname check therefore also disables the chain verification, which
    /// is what `cert_verification(false)` does on this backend.
    pub(crate) fn verify_hostname(mut self, verify: bool) -> Self {
        if !verify {
            tracing::warn!(
                "rustls backend: `verify_hostname` cannot be disabled on its own; \
                 the host name is always checked. Use `cert_verification(false)` \
                 to disable the whole certificate check."
            );
        }
        self.settings.verify_hostname = verify;
        self
    }

    /// Sets TLS SNI.
    ///
    /// Ignored here: SNI is applied by `TlsConnectorBuilder::tls_sni`.
    pub(crate) fn tls_sni(self, _sni: bool) -> Self {
        tracing::warn!("rustls backend: `tls_sni` override is not supported and was ignored");
        self
    }

    /// Sets ALPN protocols.
    pub(crate) fn alpn_protocols<P>(mut self, alpn_protocols: P) -> Self
    where
        P: Into<Option<Cow<'static, [AlpnProtocol]>>>,
    {
        if let Some(protos) = alpn_protocols.into() {
            self.settings.alpn_protocols =
                Some(protos.iter().map(|p| p.as_wire_bytes().to_vec()).collect());
        } else {
            self.settings.alpn_protocols = None;
        }
        self
    }

    /// Sets ALPS protocol.
    ///
    /// ALPS is not negotiated by any backend at present; ignored with a
    /// warning so configured-but-inert fingerprint options stay visible.
    pub(crate) fn alps_protocols<P>(self, _alps_protocols: P) -> Self
    where
        P: Into<Option<Cow<'static, [AlpsProtocol]>>>,
    {
        tracing::warn!("rustls backend: `alps_protocols` is not supported and was ignored");
        self
    }

    /// Sets ALPS new codepoint usage.
    ///
    /// ALPS is not negotiated by the rustls backend; ignored with a warning.
    pub(crate) fn alps_use_new_codepoint(self, _use_new: bool) -> Self {
        tracing::warn!("rustls backend: `alps_use_new_codepoint` is not supported and was ignored");
        self
    }

    /// Sets random AES hardware override.
    ///
    /// Hardware-specific randomization is a BoringSSL-only feature; ignored
    /// with a warning on this backend.
    pub(crate) fn random_aes_hw_override(self, _override_: bool) -> Self {
        tracing::warn!("rustls backend: `random_aes_hw_override` is not supported and was ignored");
        self
    }

    /// Builds the `HandshakeConfig`.
    pub(crate) fn build(self) -> HandshakeConfig {
        self.settings
    }
}

impl HandshakeConfig {
    /// Creates a new `HandshakeConfigBuilder`.
    pub(crate) fn builder() -> HandshakeConfigBuilder {
        HandshakeConfigBuilder {
            settings: Self::default(),
        }
    }
}

/// A builder for creating a `TlsConnector`.
#[derive(Clone)]
pub(crate) struct TlsConnectorBuilder {
    alpn_protocol: Option<AlpnProtocol>,
    min_version: Option<TlsVersion>,
    max_version: Option<TlsVersion>,
    identity: Option<Identity>,
    cert_store: Option<CertStore>,
    cert_verification: bool,
    tls_sni: bool,
    verify_hostname: bool,
    keylog: Option<KeyLog>,
}

/// Cache key for a single `Arc<RustlsConnector>`.
///
/// Covers everything that affects the built `ClientConfig` on the cacheable
/// path (no client identity, no keylog): ALPN bytes, the effective min/max
/// TLS versions (request `TlsOptions` over the builder's), the SNI flag,
/// verifier mode, and the root store (its trust anchors for a configured
/// store, `None` for the built-in webpki roots). Builders with an identity or
/// keylog bypass the cache to preserve exact behavior.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct CachedConnectorKey {
    alpn: Option<Vec<Vec<u8>>>,
    min_version: Option<TlsVersion>,
    max_version: Option<TlsVersion>,
    tls_sni: bool,
    cert_verification: bool,
    roots: Option<RootsKey>,
}

/// The root-store part of a [`CachedConnectorKey`], compared by trust anchors.
///
/// A store's address is not its identity. Every `CertStore::default()` is a
/// fresh allocation holding the same webpki roots, so an address key never
/// hits for it and every client would add a duplicate connector set.
/// And a freed store's address can be reused by a store with other roots,
/// which would then be served connectors that trust the old ones.
///
/// The digest is computed once per build so that lookups hash a `u64` rather
/// than every anchor; equality still compares the anchors, so a digest
/// collision can never alias two different stores.
#[derive(Clone, Debug)]
struct RootsKey {
    digest: u64,
    store: Arc<rustls::RootCertStore>,
}

impl RootsKey {
    fn new(store: &Arc<rustls::RootCertStore>) -> Self {
        let mut hasher = DefaultHasher::new();
        store.roots.hash(&mut hasher);
        Self {
            digest: hasher.finish(),
            store: store.clone(),
        }
    }
}

impl Hash for RootsKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.digest.hash(state);
    }
}

impl PartialEq for RootsKey {
    fn eq(&self, other: &Self) -> bool {
        self.digest == other.digest
            && (Arc::ptr_eq(&self.store, &other.store) || self.store.roots == other.store.roots)
    }
}

impl Eq for RootsKey {}

static CONNECTOR_CACHE: OnceLock<
    parking_lot::Mutex<HashMap<CachedConnectorKey, Arc<RustlsConnector>>>,
> = OnceLock::new();

/// Upper bound on cached connector sets.
///
/// Each entry retains its `RootCertStore`; without a bound, clients built with
/// per-tenant CA bundles would keep every bundle alive for the process
/// lifetime.
const MAX_CACHED_CONNECTORS: usize = 64;

fn connector_cache()
-> &'static parking_lot::Mutex<HashMap<CachedConnectorKey, Arc<RustlsConnector>>> {
    CONNECTOR_CACHE.get_or_init(|| parking_lot::Mutex::new(HashMap::new()))
}

fn insert_connector(key: CachedConnectorKey, connector: Arc<RustlsConnector>) {
    let mut cache = connector_cache().lock();
    if cache.len() >= MAX_CACHED_CONNECTORS && !cache.contains_key(&key) {
        if let Some(evicted) = cache.keys().next().cloned() {
            cache.remove(&evicted);
        }
    }
    cache.insert(key, connector);
}

impl TlsConnectorBuilder {
    /// Sets the alpn protocol to be used.
    #[inline]
    pub(crate) fn alpn_protocol(mut self, protocol: Option<AlpnProtocol>) -> Self {
        self.alpn_protocol = protocol;
        self
    }

    /// Sets the TLS keylog policy.
    #[inline]
    pub(crate) fn keylog(mut self, keylog: Option<KeyLog>) -> Self {
        self.keylog = keylog;
        self
    }

    /// Sets the identity to be used for client certificate authentication.
    #[inline]
    pub(crate) fn identity(mut self, identity: Option<Identity>) -> Self {
        self.identity = identity;
        self
    }

    /// Sets the certificate store used for TLS verification.
    #[inline]
    pub(crate) fn cert_store<T>(mut self, cert_store: T) -> Self
    where
        T: Into<Option<CertStore>>,
    {
        self.cert_store = cert_store.into();
        self
    }

    /// Sets the certificate verification flag.
    #[inline]
    pub(crate) fn cert_verification(mut self, enabled: bool) -> Self {
        self.cert_verification = enabled;
        self
    }

    /// Sets the minimum TLS version to use.
    #[inline]
    pub(crate) fn min_version<T>(mut self, version: T) -> Self
    where
        T: Into<Option<TlsVersion>>,
    {
        self.min_version = version.into();
        self
    }

    /// Sets the maximum TLS version to use.
    #[inline]
    pub(crate) fn max_version<T>(mut self, version: T) -> Self
    where
        T: Into<Option<TlsVersion>>,
    {
        self.max_version = version.into();
        self
    }

    /// Sets the Server Name Indication (SNI) flag.
    #[inline]
    pub(crate) fn tls_sni(mut self, enabled: bool) -> Self {
        self.tls_sni = enabled;
        self
    }

    /// Sets the hostname verification flag.
    #[inline]
    pub(crate) fn verify_hostname(mut self, enabled: bool) -> Self {
        self.verify_hostname = enabled;
        self
    }

    /// Build the `TlsConnector` with the provided configuration.
    ///
    /// The common path (no client identity, no keylog) is served from a
    /// global cache keyed by ALPN, min/max TLS versions, SNI, verifier mode,
    /// and root-store contents. Cache hits return cloned `Arc`s without
    /// rebuilding `ClientConfig`; identity/keylog builds bypass the cache to
    /// keep behavior exact. This also covers the per-request rebuilds issued
    /// from the connector proxy-tunnel and `tls_options` paths.
    pub(crate) fn build(&self, opts: &TlsOptions) -> crate::Result<TlsConnector> {
        // Request-level `TlsOptions` take precedence over the client's
        // bounds, as on the BoringSSL and OpenSSL backends. A `TlsOptions`
        // floor below TLS 1.2 (browser profiles such as Safari set 1.0) is
        // already met, since rustls offers nothing older, so it is raised to
        // 1.2 rather than rejected.
        let min_tls_version = match opts.min_tls_version {
            Some(TlsVersion::TLS_1_0 | TlsVersion::TLS_1_1) => Some(TlsVersion::TLS_1_2),
            other => other,
        }
        .or(self.min_version);
        let max_tls_version = opts.max_tls_version.or(self.max_version);
        let protocol_versions = protocol_versions(min_tls_version, max_tls_version)?;

        // ALPN — use raw protocol name bytes for rustls (not wire-format
        // length-prefixed encoding which is only correct for BoringSSL).
        let alpn_protocols = self
            .alpn_protocol
            .map(|proto| vec![proto.as_wire_bytes().to_vec()])
            .or_else(|| {
                opts.alpn_protocols
                    .as_ref()
                    .map(|protos| protos.iter().map(|p| p.as_wire_bytes().to_vec()).collect())
            });

        // Only the common path is cached; identity/keylog builds stay uncached.
        let cacheable = self.identity.is_none() && self.keylog.is_none();
        let roots = self
            .cert_store
            .as_ref()
            .filter(|_| cacheable)
            .map(|s| RootsKey::new(&s.store));

        // Fast path: all four ALPN variants already cached — return cloned
        // Arcs without touching root stores or `ClientConfig` construction.
        if cacheable {
            let h2: Option<Vec<Vec<u8>>> = Some(vec![AlpnProtocol::HTTP2.as_wire_bytes().to_vec()]);
            let http1: Option<Vec<Vec<u8>>> =
                Some(vec![AlpnProtocol::HTTP1.as_wire_bytes().to_vec()]);
            let no_alpn: Option<Vec<Vec<u8>>> = None;
            let lookup = |alpn: &Option<Vec<Vec<u8>>>| {
                let key = CachedConnectorKey {
                    alpn: alpn.clone(),
                    min_version: min_tls_version,
                    max_version: max_tls_version,
                    tls_sni: self.tls_sni,
                    cert_verification: self.cert_verification,
                    roots: roots.clone(),
                };
                connector_cache().lock().get(&key).cloned()
            };
            if let (
                Some(connector),
                Some(connector_no_alpn),
                Some(connector_h2),
                Some(connector_http1),
            ) = (
                lookup(&alpn_protocols),
                lookup(&no_alpn),
                lookup(&h2),
                lookup(&http1),
            ) {
                return Ok(TlsConnector {
                    connector,
                    connector_h2,
                    connector_http1,
                    connector_no_alpn,
                    config: HandshakeConfig::default(),
                });
            }
        }

        let root_store = if let Some(store) = &self.cert_store {
            (*store.store).clone()
        } else {
            let mut root_store = rustls::RootCertStore::empty();
            root_store.add_parsable_certificates(
                webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().cloned(),
            );
            root_store
        };
        let key_log = match self.keylog.clone() {
            Some(policy) => Some(Arc::new(KeyLogBridge {
                handle: policy.handle().map_err(Error::tls)?,
            }) as Arc<dyn RustlsKeyLog>),
            None => None,
        };

        let build_one = |alpn: Option<Vec<Vec<u8>>>| -> crate::Result<Arc<RustlsConnector>> {
            let provider = rustls_provider();
            let builder = ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(protocol_versions)
                .map_err(|e| Error::tls(Box::new(e)))?;

            let builder = if self.cert_verification {
                builder.with_root_certificates(root_store.clone())
            } else {
                builder
                    .dangerous()
                    .with_custom_certificate_verifier(Arc::new(NoVerifier))
            };

            let mut config = if let Some(identity) = &self.identity {
                builder
                    .with_client_auth_cert(identity.cert.clone(), identity.key.as_ref().clone_key())
                    .map_err(|e| Error::tls(Box::new(e)))?
            } else {
                builder.with_no_client_auth()
            };

            if let Some(protos) = alpn {
                config.alpn_protocols = protos;
            }
            config.enable_sni = self.tls_sni;
            if let Some(ref key_log) = key_log {
                config.key_log = key_log.clone();
            }

            Ok(Arc::new(RustlsConnector::from(Arc::new(config))))
        };

        let create_config = |alpn: Option<Vec<Vec<u8>>>| -> crate::Result<Arc<RustlsConnector>> {
            if cacheable {
                let key = CachedConnectorKey {
                    alpn: alpn.clone(),
                    min_version: min_tls_version,
                    max_version: max_tls_version,
                    tls_sni: self.tls_sni,
                    cert_verification: self.cert_verification,
                    roots: roots.clone(),
                };
                if let Some(hit) = connector_cache().lock().get(&key).cloned() {
                    return Ok(hit);
                }
                let fresh = build_one(alpn)?;
                insert_connector(key, fresh.clone());
                Ok(fresh)
            } else {
                build_one(alpn)
            }
        };

        let connector = create_config(alpn_protocols.clone())?;
        let connector_no_alpn = create_config(None)?;
        let connector_h2 = create_config(Some(vec![AlpnProtocol::HTTP2.as_wire_bytes().to_vec()]))?;
        let connector_http1 =
            create_config(Some(vec![AlpnProtocol::HTTP1.as_wire_bytes().to_vec()]))?;

        Ok(TlsConnector {
            connector,
            connector_h2,
            connector_http1,
            connector_no_alpn,
            // The handshake settings that were resolved for this connector.
            // They are kept so that the connector can report them, and so
            // that the ALPN variant selection stays in sync with them.
            config: HandshakeConfig {
                verify_hostname: self.verify_hostname,
                alpn_protocols,
            },
        })
    }
}

/// A layer which wraps services in an `SslConnector`.
#[derive(Clone)]
pub(crate) struct TlsConnector {
    connector: Arc<RustlsConnector>,
    connector_h2: Arc<RustlsConnector>,
    connector_http1: Arc<RustlsConnector>,
    connector_no_alpn: Arc<RustlsConnector>,
    config: HandshakeConfig,
}

impl TlsConnector {
    /// Creates a new `TlsConnectorBuilder` with the given configuration.
    pub(crate) fn builder() -> TlsConnectorBuilder {
        TlsConnectorBuilder {
            alpn_protocol: None,
            min_version: None,
            max_version: None,
            identity: None,
            cert_store: None,
            cert_verification: true,
            tls_sni: true,
            verify_hostname: true,
            keylog: None,
        }
    }
}

/// A Connector using Rustls to support `http` and `https` schemes.
#[derive(Clone)]
pub(crate) struct HttpsConnector<T> {
    http: T,
    connector: Arc<RustlsConnector>,
    connector_h2: Arc<RustlsConnector>,
    connector_http1: Arc<RustlsConnector>,
    connector_no_alpn: Arc<RustlsConnector>,
    config: HandshakeConfig,
    forced_no_alpn: bool,
}

impl<S, T> HttpsConnector<S>
where
    S: Service<Uri, Response = T> + Send,
    S::Error: Into<BoxError>,
    S::Future: Unpin + Send + 'static,
    T: AsyncRead + AsyncWrite + Connection + Unpin + Debug + Sync + Send + 'static,
{
    /// Creates a new [`HttpsConnector`] with a given [`TlsConnector`].
    #[inline]
    pub(crate) fn with_connector(http: S, connector: TlsConnector) -> Self {
        Self {
            http,
            connector: connector.connector,
            connector_h2: connector.connector_h2,
            connector_http1: connector.connector_http1,
            connector_no_alpn: connector.connector_no_alpn,
            config: connector.config,
            forced_no_alpn: false,
        }
    }

    /// Disables ALPN negotiation.
    #[inline]
    pub(crate) fn no_alpn(&mut self) -> &mut Self {
        self.config.alpn_protocols = None;
        self.forced_no_alpn = true;
        self
    }
}

// Unbounded so that the `EstablishedConn` service, whose inner service has
// no IO bounds, can select a connector too.
impl<S> HttpsConnector<S> {
    /// Select the cached connector matching the requested ALPN protocol.
    #[inline]
    fn select_connector(&self, alpn: Option<AlpnProtocol>) -> Arc<RustlsConnector> {
        if self.forced_no_alpn {
            return self.connector_no_alpn.clone();
        }
        match alpn {
            Some(AlpnProtocol::HTTP2) => self.connector_h2.clone(),
            Some(AlpnProtocol::HTTP1) => self.connector_http1.clone(),
            _ => self.connector.clone(),
        }
    }
}

impl<S, T> Service<Uri> for HttpsConnector<S>
where
    S: Service<Uri, Response = T> + Send,
    S::Error: Into<BoxError>,
    S::Future: Unpin + Send + 'static,
    T: AsyncRead + AsyncWrite + Connection + Unpin + Debug + Sync + Send + 'static,
{
    type Response = MaybeHttpsStream<T>;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.http.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let is_https = uri.scheme_str() == Some("https");
        let connect = self.http.call(uri.clone());
        let connector = self.connector.clone();

        Box::pin(async move {
            let conn = connect.await.map_err(Into::into)?;

            // Skip TLS for plain http:// URIs (e.g. when connecting to an
            // HTTP proxy before sending a CONNECT request).
            if !is_https {
                return Ok(MaybeHttpsStream::Http(conn));
            }

            // Perform TLS handshake
            let domain = uri.host().ok_or("URI missing host")?;
            // `Uri::host` keeps IPv6 brackets, which `ServerName` rejects.
            let domain = super::normalize_host(domain);
            let server_name = rustls_pki_types::ServerName::try_from(domain)
                .map_err(|e| Box::new(e) as BoxError)?;

            let stream = connector
                .connect(server_name.to_owned(), conn)
                .await
                .map_err(|e| Box::new(e) as BoxError)?;

            Ok(MaybeHttpsStream::Https(stream))
        })
    }
}

impl<S, T> Service<ConnectRequest> for HttpsConnector<S>
where
    S: Service<Uri, Response = T> + Send,
    S::Error: Into<BoxError>,
    S::Future: Unpin + Send + 'static,
    T: AsyncRead + AsyncWrite + Connection + Unpin + Debug + Sync + Send + 'static,
{
    type Response = MaybeHttpsStream<T>;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.http.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, req: ConnectRequest) -> Self::Future {
        let is_https = req.uri().scheme_str() == Some("https");
        let uri = req.uri().clone();

        if !is_https {
            let connect = self.http.call(uri);
            return Box::pin(async move {
                let conn = connect.await.map_err(Into::into)?;
                Ok(MaybeHttpsStream::Http(conn))
            });
        }

        let connect = self.http.call(uri.clone());

        let connector = self.select_connector(req.extra().alpn_protocol());

        Box::pin(async move {
            let conn = connect.await.map_err(Into::into)?;

            // Perform TLS handshake
            let domain = uri.host().ok_or("URI missing host")?;
            // `Uri::host` keeps IPv6 brackets, which `ServerName` rejects.
            let domain = super::normalize_host(domain);
            let server_name = rustls_pki_types::ServerName::try_from(domain)
                .map_err(|e| Box::new(e) as BoxError)?;

            let stream = connector
                .connect(server_name.to_owned(), conn)
                .await
                .map_err(|e| Box::new(e) as BoxError)?;

            Ok(MaybeHttpsStream::Https(stream))
        })
    }
}

#[expect(
    deprecated,
    reason = "the rustls-ring feature still selects ring; rustls 0.23.48 deprecates it"
)]
fn rustls_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn protocol_versions(
    min_version: Option<TlsVersion>,
    max_version: Option<TlsVersion>,
) -> crate::Result<&'static [&'static SupportedProtocolVersion]> {
    fn rank(version: TlsVersion) -> Option<u8> {
        match version {
            TlsVersion::TLS_1_2 => Some(0),
            TlsVersion::TLS_1_3 => Some(1),
            _ => None,
        }
    }

    let min_rank = match min_version {
        Some(version) => Some(rank(version).ok_or_else(|| {
            Error::tls(io::Error::new(
                io::ErrorKind::InvalidInput,
                "rustls supports only TLS 1.2 and TLS 1.3",
            ))
        })?),
        None => None,
    };
    let max_rank = match max_version {
        Some(version) => Some(rank(version).ok_or_else(|| {
            Error::tls(io::Error::new(
                io::ErrorKind::InvalidInput,
                "rustls supports only TLS 1.2 and TLS 1.3",
            ))
        })?),
        None => None,
    };

    if let (Some(min), Some(max)) = (min_rank, max_rank)
        && min > max
    {
        return Err(Error::tls(io::Error::new(
            io::ErrorKind::InvalidInput,
            "minimum TLS version cannot exceed maximum TLS version",
        )));
    }

    match (min_rank, max_rank) {
        (None, None) => Ok(DEFAULT_VERSIONS),
        (None, Some(0)) => Ok(TLS12_ONLY),
        (None, Some(1)) => Ok(DEFAULT_VERSIONS),
        (Some(0), None) => Ok(DEFAULT_VERSIONS),
        (Some(1), None) => Ok(TLS13_ONLY),
        (Some(0), Some(0)) => Ok(TLS12_ONLY),
        (Some(0), Some(1)) => Ok(DEFAULT_VERSIONS),
        (Some(1), Some(1)) => Ok(TLS13_ONLY),
        _ => unreachable!("unsupported protocol version ranks are rejected above"),
    }
}

#[derive(Debug)]
struct KeyLogBridge {
    handle: crate::tls::keylog::Handle,
}

impl RustlsKeyLog for KeyLogBridge {
    fn log(&self, label: &str, client_random: &[u8], secret: &[u8]) {
        let mut line = String::new();
        let _ = write!(&mut line, "{label} ");
        for byte in client_random {
            let _ = write!(&mut line, "{byte:02x}");
        }
        let _ = write!(&mut line, " ");
        for byte in secret {
            let _ = write!(&mut line, "{byte:02x}");
        }
        self.handle.write(&line);
    }
}

/// A stream which may be wrapped with TLS.
///
/// The `Https` variant (a `tokio_rustls` client stream) carries substantially
/// more state than the plain `Http(T)` variant; this is an inherent property of
/// the TLS session state and is accepted here.
#[expect(clippy::large_enum_variant)]
pub(crate) enum MaybeHttpsStream<T> {
    /// A raw HTTP stream.
    Http(T),
    /// An SSL-wrapped HTTP stream.
    Https(TlsStream<T>),
}

/// A connection that has been established with a TLS handshake.
pub(crate) struct EstablishedConn<IO> {
    io: IO,
    req: ConnectRequest,
}

// ===== impl MaybeHttpsStream =====

impl<T> MaybeHttpsStream<T> {
    /// Returns a reference to the underlying stream.
    #[inline]
    pub(crate) fn get_ref(&self) -> &T {
        match self {
            Self::Http(s) => s,
            Self::Https(s) => s.get_ref().0,
        }
    }
}

impl<T> fmt::Debug for MaybeHttpsStream<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Http(..) => f.pad("Http(..)"),
            Self::Https(..) => f.pad("Https(..)"),
        }
    }
}

impl<T> Connection for MaybeHttpsStream<T>
where
    T: Connection,
{
    fn connected(&self) -> Connected {
        match self {
            Self::Http(s) => s.connected(),
            Self::Https(s) => {
                let (io, session) = s.get_ref();
                let mut connected = io.connected();

                if session.alpn_protocol() == Some(b"h2") {
                    connected = connected.negotiated_h2();
                }

                connected
            }
        }
    }
}

impl<T> AsyncRead for MaybeHttpsStream<T>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.as_mut().get_mut() {
            Self::Http(inner) => Pin::new(inner).poll_read(cx, buf),
            Self::Https(inner) => Pin::new(inner).poll_read(cx, buf),
        }
    }
}

impl<T> AsyncWrite for MaybeHttpsStream<T>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_write(
        mut self: Pin<&mut Self>,
        ctx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.as_mut().get_mut() {
            Self::Http(inner) => Pin::new(inner).poll_write(ctx, buf),
            Self::Https(inner) => Pin::new(inner).poll_write(ctx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, ctx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.as_mut().get_mut() {
            Self::Http(inner) => Pin::new(inner).poll_flush(ctx),
            Self::Https(inner) => Pin::new(inner).poll_flush(ctx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, ctx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.as_mut().get_mut() {
            Self::Http(inner) => Pin::new(inner).poll_shutdown(ctx),
            Self::Https(inner) => Pin::new(inner).poll_shutdown(ctx),
        }
    }
}

// ===== impl EstablishedConn =====

impl<IO> EstablishedConn<IO> {
    /// Creates a new [`EstablishedConn`].
    #[inline]
    pub(crate) fn new(io: IO, req: ConnectRequest) -> Self {
        Self { io, req }
    }

    pub(crate) fn into_parts(self) -> (IO, ConnectRequest) {
        (self.io, self.req)
    }
}

impl<S, T> Service<EstablishedConn<T>> for HttpsConnector<S>
where
    S: Service<Uri> + Send,
    S::Error: Into<BoxError>,
    S::Future: Unpin + Send + 'static,
    T: AsyncRead + AsyncWrite + Connection + Unpin + Debug + Sync + Send + 'static,
{
    type Response = MaybeHttpsStream<T>;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: EstablishedConn<T>) -> Self::Future {
        let (conn, connect_req) = req.into_parts();
        let uri = connect_req.uri().clone();
        // SOCKS and CONNECT tunnels end up here, so the request's ALPN must
        // be honored just as on the direct `ConnectRequest` path.
        let connector = self.select_connector(connect_req.extra().alpn_protocol());

        Box::pin(async move {
            // A tunnel to a plain-HTTP target carries no TLS, as in the
            // BoringSSL and OpenSSL backends.
            if uri.is_http() {
                return Ok(MaybeHttpsStream::Http(conn));
            }

            let domain = uri.host().ok_or("URI missing host")?;
            // `Uri::host` keeps IPv6 brackets, which `ServerName` rejects.
            let domain = super::normalize_host(domain);
            let server_name = rustls_pki_types::ServerName::try_from(domain)
                .map_err(|e| Box::new(e) as BoxError)?;

            let stream = connector
                .connect(server_name.to_owned(), conn)
                .await
                .map_err(|e| Box::new(e) as BoxError)?;

            Ok(MaybeHttpsStream::Https(stream))
        })
    }
}

#[derive(Debug)]
struct NoVerifier;

impl ServerCertVerifier for NoVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::RSA_PKCS1_SHA1,
            SignatureScheme::ECDSA_SHA1_Legacy,
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::RSA_PKCS1_SHA512,
            SignatureScheme::ECDSA_NISTP521_SHA512,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::ED25519,
            SignatureScheme::ED448,
        ]
    }
}

#[cfg(test)]
mod tests {
    use std::{convert::Infallible, io::Cursor, net::SocketAddr, sync::Arc, time::Duration};
    #[cfg(feature = "keylog")]
    use std::{
        fs,
        time::{SystemTime, UNIX_EPOCH},
    };

    use base64_simd::STANDARD;
    use bytes::Bytes;
    use http::Uri;
    use http_body_util::Full;
    use hyper::{Response, server::conn::http1, service::service_fn};
    use hyper_util::rt::TokioIo;
    #[cfg(feature = "keylog")]
    use rustls::KeyLog as RustlsKeyLog;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_rustls::{TlsAcceptor, rustls};
    use tower::ServiceExt;

    #[cfg(feature = "keylog")]
    use crate::tls::KeyLog;
    use crate::{
        Client,
        client::{ConnectRequest, layer::config::RequestOptions},
        tls::{CertStore, Identity, TlsVersion},
    };

    const CA_CERT_PEM: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/support/mtls/ca.crt"
    ));
    const CLIENT_CERT_PEM: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/support/mtls/client.crt"
    ));
    const CLIENT_KEY_PEM: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/support/mtls/client.key"
    ));
    const SERVER_CERT_PEM: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/support/mtls/server.crt"
    ));
    const SERVER_KEY_PEM: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/support/mtls/server.key"
    ));
    const CLIENT_PKCS12_DER_B64: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/support/mtls/client.p12.b64"
    ));

    fn parse_certs(pem: &[u8]) -> Vec<rustls::pki_types::CertificateDer<'static>> {
        rustls_pemfile::certs(&mut Cursor::new(pem))
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }

    fn parse_key(pem: &[u8]) -> rustls::pki_types::PrivateKeyDer<'static> {
        rustls_pemfile::private_key(&mut Cursor::new(pem))
            .unwrap()
            .unwrap()
    }

    #[cfg(feature = "keylog")]
    fn unique_keylog_path() -> std::path::PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "hpx-rustls-keylog-{stamp}-{}.log",
            std::process::id()
        ))
    }

    /// The future of the [`dial`] connector.
    type DialFuture =
        std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<TcpStream>> + Send>>;

    /// An inner connector that dials `addr` whatever host the URI names, so a
    /// test can put any host in the URI without resolving it.
    fn dial(
        addr: SocketAddr,
    ) -> impl tower::Service<Uri, Response = TcpStream, Error = std::io::Error, Future = DialFuture> + Send
    {
        tower::service_fn(move |_: Uri| -> DialFuture { Box::pin(TcpStream::connect(addr)) })
    }

    /// What a [`probe_server`] saw: the SNI the client sent and the ALPN
    /// protocol it negotiated, or `None` when the handshake failed.
    type Probe = Option<(Option<String>, Option<Vec<u8>>)>;

    /// A one-shot TLS server on 127.0.0.1 that speaks `versions` and prefers
    /// h2 over http/1.1.
    async fn probe_server(
        versions: &[&'static rustls::SupportedProtocolVersion],
    ) -> (SocketAddr, tokio::task::JoinHandle<Probe>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut config = rustls::ServerConfig::builder_with_provider(super::rustls_provider())
            .with_protocol_versions(versions)
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(parse_certs(SERVER_CERT_PEM), parse_key(SERVER_KEY_PEM))
            .unwrap();
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let acceptor = TlsAcceptor::from(Arc::new(config));

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let stream = acceptor.accept(stream).await.ok()?;
            let (_, session) = stream.get_ref();
            Some((
                session.server_name().map(str::to_owned),
                session.alpn_protocol().map(<[u8]>::to_vec),
            ))
        });
        (addr, server)
    }

    fn localhost_uri(addr: SocketAddr) -> Uri {
        format!("https://localhost:{}/", addr.port())
            .parse()
            .unwrap()
    }

    #[test]
    fn protocol_versions_follow_requested_bounds() {
        assert_eq!(
            super::protocol_versions(None, None).unwrap(),
            rustls::DEFAULT_VERSIONS
        );
        assert_eq!(
            super::protocol_versions(Some(TlsVersion::TLS_1_2), None).unwrap(),
            rustls::DEFAULT_VERSIONS
        );
        assert_eq!(
            super::protocol_versions(Some(TlsVersion::TLS_1_3), None).unwrap(),
            &[&rustls::version::TLS13]
        );
        assert_eq!(
            super::protocol_versions(None, Some(TlsVersion::TLS_1_2)).unwrap(),
            &[&rustls::version::TLS12]
        );
        assert_eq!(
            super::protocol_versions(Some(TlsVersion::TLS_1_2), Some(TlsVersion::TLS_1_2)).unwrap(),
            &[&rustls::version::TLS12]
        );
        assert_eq!(
            super::protocol_versions(Some(TlsVersion::TLS_1_3), Some(TlsVersion::TLS_1_3)).unwrap(),
            &[&rustls::version::TLS13]
        );
    }

    #[test]
    fn protocol_versions_reject_unsupported_bounds() {
        let err = super::protocol_versions(Some(TlsVersion::TLS_1_1), None).unwrap_err();
        assert!(err.is_tls());
        assert!(err.to_string().contains("TLS 1.2 and TLS 1.3"));

        let err = super::protocol_versions(Some(TlsVersion::TLS_1_3), Some(TlsVersion::TLS_1_2))
            .unwrap_err();
        assert!(err.is_tls());
        assert!(err.to_string().contains("minimum TLS version"));
    }

    #[test]
    fn rustls_connector_cache_reuses_arc_for_same_config() {
        use crate::tls::TlsOptions;

        let opts = TlsOptions::default();
        let first = super::TlsConnector::builder().build(&opts).unwrap();
        let second = super::TlsConnector::builder().build(&opts).unwrap();

        assert!(Arc::ptr_eq(&first.connector, &second.connector));
        assert!(Arc::ptr_eq(
            &first.connector_no_alpn,
            &second.connector_no_alpn
        ));
        assert!(Arc::ptr_eq(&first.connector_h2, &second.connector_h2));
        assert!(Arc::ptr_eq(&first.connector_http1, &second.connector_http1));
    }

    #[test]
    fn rustls_connector_cache_isolates_different_configs() {
        use crate::tls::{AlpnProtocol, TlsOptions};

        let opts = TlsOptions::default();
        let base = super::TlsConnector::builder().build(&opts).unwrap();
        let tls13 = super::TlsConnector::builder()
            .min_version(Some(TlsVersion::TLS_1_3))
            .build(&opts)
            .unwrap();
        assert!(!Arc::ptr_eq(&base.connector, &tls13.connector));

        let h2 = super::TlsConnector::builder()
            .alpn_protocol(Some(AlpnProtocol::HTTP2))
            .build(&opts)
            .unwrap();
        let http1 = super::TlsConnector::builder()
            .alpn_protocol(Some(AlpnProtocol::HTTP1))
            .build(&opts)
            .unwrap();
        assert!(!Arc::ptr_eq(&h2.connector, &http1.connector));
    }

    #[test]
    fn rustls_connector_cache_shares_entries_between_stores_with_the_same_roots() {
        use crate::tls::TlsOptions;

        // Every `CertStore::default()` is a fresh allocation holding the same
        // webpki roots; both stay alive so their addresses differ.
        let opts = TlsOptions::default();
        let a = CertStore::default();
        let b = CertStore::default();
        let first = super::TlsConnector::builder()
            .cert_store(a.clone())
            .build(&opts)
            .unwrap();
        let second = super::TlsConnector::builder()
            .cert_store(b.clone())
            .build(&opts)
            .unwrap();

        assert!(Arc::ptr_eq(&first.connector, &second.connector));
        assert!(Arc::ptr_eq(
            &first.connector_no_alpn,
            &second.connector_no_alpn
        ));
        assert!(Arc::ptr_eq(&first.connector_h2, &second.connector_h2));
        assert!(Arc::ptr_eq(&first.connector_http1, &second.connector_http1));
    }

    #[test]
    fn rustls_connector_cache_isolates_stores_with_different_roots() {
        use crate::tls::TlsOptions;

        let opts = TlsOptions::default();
        let ca = CertStore::builder()
            .add_pem_cert(CA_CERT_PEM)
            .build()
            .unwrap();
        let server = CertStore::builder()
            .add_pem_cert(SERVER_CERT_PEM)
            .build()
            .unwrap();
        let first = super::TlsConnector::builder()
            .cert_store(ca.clone())
            .build(&opts)
            .unwrap();
        let second = super::TlsConnector::builder()
            .cert_store(server.clone())
            .build(&opts)
            .unwrap();

        assert!(!Arc::ptr_eq(&first.connector, &second.connector));
        assert!(!Arc::ptr_eq(
            &first.connector_no_alpn,
            &second.connector_no_alpn
        ));
        assert!(!Arc::ptr_eq(&first.connector_h2, &second.connector_h2));
        assert!(!Arc::ptr_eq(
            &first.connector_http1,
            &second.connector_http1
        ));
    }

    #[test]
    fn rustls_roots_key_compares_anchors_not_only_the_digest() {
        use std::hash::{BuildHasher, RandomState};

        let ca = CertStore::builder()
            .add_pem_cert(CA_CERT_PEM)
            .build()
            .unwrap();
        let same_ca = CertStore::builder()
            .add_pem_cert(CA_CERT_PEM)
            .build()
            .unwrap();
        let server = CertStore::builder()
            .add_pem_cert(SERVER_CERT_PEM)
            .build()
            .unwrap();
        let state = RandomState::new();

        let key = |store: &CertStore| super::RootsKey::new(&store.store);
        assert_eq!(key(&ca), key(&same_ca));
        assert_eq!(state.hash_one(key(&ca)), state.hash_one(key(&same_ca)));
        assert_ne!(key(&ca), key(&server));
        assert_ne!(state.hash_one(key(&ca)), state.hash_one(key(&server)));

        // A digest collision must not alias stores with different anchors.
        let colliding = |store: &CertStore| super::RootsKey {
            digest: 0,
            store: store.store.clone(),
        };
        assert_ne!(colliding(&ca), colliding(&server));
    }

    #[test]
    fn rustls_connector_cache_skips_builds_with_an_identity() {
        use crate::tls::TlsOptions;

        let opts = TlsOptions::default();
        let identity = Identity::from_pkcs8_pem(CLIENT_CERT_PEM, CLIENT_KEY_PEM).unwrap();
        let plain = super::TlsConnector::builder().build(&opts).unwrap();
        let with_identity = super::TlsConnector::builder()
            .identity(Some(identity))
            .build(&opts)
            .unwrap();

        assert!(!Arc::ptr_eq(&plain.connector, &with_identity.connector));
    }

    #[test]
    fn rustls_connector_cache_pins_the_root_store_it_is_keyed_by() {
        use crate::tls::TlsOptions;

        // Roots no other test uses, so this build inserts the cache entry
        // whichever tests ran before it in the same process.
        let mut store = CertStore::builder()
            .add_pem_cert(CA_CERT_PEM)
            .add_pem_cert(SERVER_CERT_PEM)
            .build()
            .unwrap();
        super::TlsConnector::builder()
            .cert_store(store.clone())
            .build(&TlsOptions::default())
            .unwrap();

        // If the cache did not hold the store, its allocation could be freed
        // and reused by a store with different roots, which would then be
        // served the connectors built for these roots.
        assert!(Arc::get_mut(&mut store.store).is_none());
    }

    #[test]
    #[cfg(feature = "keylog")]
    fn rustls_keylog_bridge_writes_keylog_lines() {
        let path = unique_keylog_path();
        let keylog = KeyLog::from_file(&path);

        let bridge = super::KeyLogBridge {
            handle: keylog.handle().unwrap(),
        };

        RustlsKeyLog::log(&bridge, "CLIENT_RANDOM", b"abcd", b"ef");

        let expected = "CLIENT_RANDOM 61626364 6566\n";
        for _ in 0..100 {
            if let Ok(contents) = fs::read_to_string(&path)
                && contents == expected
            {
                let _ = fs::remove_file(&path);
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        let contents = fs::read_to_string(&path).unwrap_or_default();
        let _ = fs::remove_file(&path);
        assert_eq!(contents, expected);
    }

    fn tls_acceptor() -> TlsAcceptor {
        let provider = super::rustls_provider();
        let mut roots = rustls::RootCertStore::empty();
        let (added, ignored) = roots.add_parsable_certificates(parse_certs(CA_CERT_PEM));
        assert_eq!(added, 1);
        assert_eq!(ignored, 0);

        let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
            Arc::new(roots),
            provider.clone(),
        )
        .build()
        .unwrap();

        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_client_cert_verifier(verifier)
            .with_single_cert(parse_certs(SERVER_CERT_PEM), parse_key(SERVER_KEY_PEM))
            .unwrap();

        TlsAcceptor::from(Arc::new(config))
    }

    #[tokio::test]
    async fn pkcs8_identity_authenticates_with_mutual_tls() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let acceptor = tls_acceptor();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let stream = acceptor.accept(stream).await.unwrap();
            let service = service_fn(|_request| async {
                let mut response = Response::new(Full::new(Bytes::from_static(b"mtls-ok")));
                response.headers_mut().insert(
                    http::header::CONNECTION,
                    http::HeaderValue::from_static("close"),
                );
                Ok::<_, Infallible>(response)
            });

            http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await
                .unwrap();
        });

        let cert_store = CertStore::builder()
            .add_pem_cert(CA_CERT_PEM)
            .build()
            .unwrap();
        let identity = Identity::from_pkcs8_pem(CLIENT_CERT_PEM, CLIENT_KEY_PEM).unwrap();
        let client = Client::builder()
            .no_proxy()
            .cert_store(cert_store)
            .identity(identity)
            .build()
            .unwrap();

        let response = client
            .get(format!("https://localhost:{}/", addr.port()))
            .send()
            .await
            .unwrap();

        assert_eq!(response.text().await.unwrap(), "mtls-ok");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn pkcs12_identity_authenticates_with_mutual_tls() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let acceptor = tls_acceptor();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let stream = acceptor.accept(stream).await.unwrap();
            let service = service_fn(|_request| async {
                let mut response = Response::new(Full::new(Bytes::from_static(b"mtls-ok")));
                response.headers_mut().insert(
                    http::header::CONNECTION,
                    http::HeaderValue::from_static("close"),
                );
                Ok::<_, Infallible>(response)
            });

            http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await
                .unwrap();
        });

        let cert_store = CertStore::builder()
            .add_pem_cert(CA_CERT_PEM)
            .build()
            .unwrap();
        let pkcs12 = STANDARD
            .decode_to_vec(CLIENT_PKCS12_DER_B64.trim().as_bytes())
            .unwrap();
        let identity = Identity::from_pkcs12_der(&pkcs12, "changeit").unwrap();
        let client = Client::builder()
            .no_proxy()
            .cert_store(cert_store)
            .identity(identity)
            .build()
            .unwrap();

        let response = client
            .get(format!("https://localhost:{}/", addr.port()))
            .send()
            .await
            .unwrap();

        assert_eq!(response.text().await.unwrap(), "mtls-ok");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn ipv6_literal_hosts_handshake_on_every_path() {
        use crate::tls::TlsOptions;

        // The test certificate has no `::1` SAN; the bug fails before any
        // certificate is looked at, so verification is off.
        let tls = || {
            super::TlsConnector::builder()
                .cert_verification(false)
                .build(&TlsOptions::default())
                .unwrap()
        };
        // `dial` connects to 127.0.0.1 whatever the URI says.
        let ipv6_uri = |addr: SocketAddr| -> Uri {
            format!("https://[::1]:{}/", addr.port()).parse().unwrap()
        };

        // Direct `Uri` path.
        let (addr, server) = probe_server(rustls::DEFAULT_VERSIONS).await;
        let https = super::HttpsConnector::with_connector(dial(addr), tls());
        let _stream = https.oneshot(ipv6_uri(addr)).await.unwrap();
        assert!(server.await.unwrap().is_some());

        // `ConnectRequest` path.
        let (addr, server) = probe_server(rustls::DEFAULT_VERSIONS).await;
        let https = super::HttpsConnector::with_connector(dial(addr), tls());
        let req = ConnectRequest::new(ipv6_uri(addr), None::<RequestOptions>);
        let _stream = https.oneshot(req).await.unwrap();
        assert!(server.await.unwrap().is_some());

        // `EstablishedConn` path, used by SOCKS and CONNECT tunnels.
        let (addr, server) = probe_server(rustls::DEFAULT_VERSIONS).await;
        let https = super::HttpsConnector::with_connector(dial(addr), tls());
        let io = TcpStream::connect(addr).await.unwrap();
        let req = ConnectRequest::new(ipv6_uri(addr), None::<RequestOptions>);
        let _stream = https
            .oneshot(super::EstablishedConn::new(io, req))
            .await
            .unwrap();
        assert!(server.await.unwrap().is_some());
    }

    #[tokio::test]
    async fn tls_sni_false_omits_the_server_name() {
        use crate::tls::TlsOptions;

        let build = |sni: bool| {
            super::TlsConnector::builder()
                .tls_sni(sni)
                .cert_verification(false)
                .build(&TlsOptions::default())
                .unwrap()
        };
        let with_sni = build(true);
        let without_sni = build(false);
        assert!(!Arc::ptr_eq(&with_sni.connector, &without_sni.connector));

        for (tls, expected) in [(with_sni, Some("localhost")), (without_sni, None)] {
            let (addr, server) = probe_server(rustls::DEFAULT_VERSIONS).await;
            let https = super::HttpsConnector::with_connector(dial(addr), tls);
            let req = ConnectRequest::new(localhost_uri(addr), None::<RequestOptions>);
            let _stream = https.oneshot(req).await.unwrap();

            let (sni, _) = server.await.unwrap().unwrap();
            assert_eq!(sni.as_deref(), expected);
        }
    }

    #[tokio::test]
    async fn tls_options_version_bounds_override_the_builder() {
        use crate::tls::TlsOptions;

        // Handshakes with a TLS 1.2-only server; returns whether it worked.
        async fn handshake(tls: super::TlsConnector) -> bool {
            let (addr, server) = probe_server(super::TLS12_ONLY).await;
            let https = super::HttpsConnector::with_connector(dial(addr), tls);
            let req = ConnectRequest::new(localhost_uri(addr), None::<RequestOptions>);
            let connected = https.oneshot(req).await.is_ok();
            assert_eq!(server.await.unwrap().is_some(), connected);
            connected
        }

        let builder = || super::TlsConnector::builder().cert_verification(false);
        let tls12_floor = TlsOptions::builder()
            .min_tls_version(TlsVersion::TLS_1_2)
            .build();
        let tls13_floor = TlsOptions::builder()
            .min_tls_version(TlsVersion::TLS_1_3)
            .build();

        let default = builder().build(&TlsOptions::default()).unwrap();
        let from_options = builder().build(&tls13_floor).unwrap();
        assert!(!Arc::ptr_eq(&default.connector, &from_options.connector));
        assert!(handshake(default).await);
        assert!(!handshake(from_options).await);

        // A request-level bound replaces the client's, as on BoringSSL.
        let overridden = builder()
            .min_version(TlsVersion::TLS_1_3)
            .build(&tls12_floor)
            .unwrap();
        assert!(handshake(overridden).await);

        // A browser profile's TLS 1.0 floor is met by rustls, not an error.
        let tls10_floor = TlsOptions::builder()
            .min_tls_version(TlsVersion::TLS_1_0)
            .build();
        assert!(handshake(builder().build(&tls10_floor).unwrap()).await);
    }

    #[tokio::test]
    async fn established_conn_honors_the_request_alpn() {
        use crate::tls::TlsOptions;

        // The client-level connector offers h2 and http/1.1 (the default
        // `TlsOptions`), and the server prefers h2.
        let (addr, server) = probe_server(rustls::DEFAULT_VERSIONS).await;
        let tls = super::TlsConnector::builder()
            .cert_verification(false)
            .build(&TlsOptions::default())
            .unwrap();
        let https = super::HttpsConnector::with_connector(dial(addr), tls);

        // A request pinned to HTTP/1.1, over a pre-established stream the
        // way SOCKS and CONNECT tunnels hand it over.
        let mut options = RequestOptions::default();
        *options.enforced_version_mut() = Some(http::Version::HTTP_11);
        let req = ConnectRequest::new(localhost_uri(addr), Some(options));
        let io = TcpStream::connect(addr).await.unwrap();
        let _stream = https
            .oneshot(super::EstablishedConn::new(io, req))
            .await
            .unwrap();

        let (_, alpn) = server.await.unwrap().unwrap();
        assert_eq!(alpn.as_deref(), Some(&b"http/1.1"[..]));
    }
}
