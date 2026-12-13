use super::*;

/// Transport kind for authentication/signing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigningTransport {
    /// HTTP-style request signing.
    Rest,
    /// WebSocket authentication/signing.
    WebSocket,
}

/// Lifecycle stage for a signing operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigningStage {
    /// Standard request signing.
    Request,
    /// Connection establishment.
    Connect,
    /// Explicit authentication/login.
    Authenticate,
    /// Subscription-time authentication.
    Subscribe,
}

/// Unified REST/WS signing context.
#[derive(Debug)]
pub struct SigningContext<'a> {
    /// Transport being signed.
    pub transport: SigningTransport,
    /// Lifecycle stage for the signing operation.
    pub stage: SigningStage,
    /// HTTP method when signing a REST-style request.
    pub method: Option<&'a http::Method>,
    /// Request path or WS auth operation path.
    pub path: Option<&'a str>,
    /// Mutable headers that the signer may update.
    pub headers: Option<&'a mut HeaderMap>,
    /// Optional request body.
    pub body: Option<&'a [u8]>,
    /// Additional structured parameters for WS auth flows.
    pub params: &'a [(&'a str, &'a str)],
}

impl<'a> SigningContext<'a> {
    /// Build a REST request signing context.
    pub fn rest_request(
        method: &'a http::Method,
        path: &'a str,
        headers: &'a mut HeaderMap,
        body: Option<&'a [u8]>,
    ) -> Self {
        Self {
            transport: SigningTransport::Rest,
            stage: SigningStage::Request,
            method: Some(method),
            path: Some(path),
            headers: Some(headers),
            body,
            params: &[],
        }
    }

    /// Build a WebSocket signing context.
    pub fn websocket(stage: SigningStage) -> Self {
        Self {
            transport: SigningTransport::WebSocket,
            stage,
            method: None,
            path: None,
            headers: None,
            body: None,
            params: &[],
        }
    }

    /// Attach a path or operation identifier.
    pub fn with_path(mut self, path: &'a str) -> Self {
        self.path = Some(path);
        self
    }

    /// Attach additional structured parameters.
    pub fn with_params(mut self, params: &'a [(&'a str, &'a str)]) -> Self {
        self.params = params;
        self
    }
}

/// Output produced by a signing operation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SigningOutput {
    /// Query string to append to the request URL.
    pub query: Option<String>,
    /// WebSocket auth/login payload.
    pub message: Option<String>,
}

impl SigningOutput {
    /// Build a query-only signing output.
    pub fn query(query: impl Into<String>) -> Self {
        Self {
            query: Some(query.into()),
            message: None,
        }
    }

    /// Build a message-only signing output.
    pub fn message(message: impl Into<String>) -> Self {
        Self {
            query: None,
            message: Some(message.into()),
        }
    }
}

pub(crate) fn missing_context(field: &str) -> TransportError {
    TransportError::auth(format!("Missing {field} in signing context"))
}

/// Split a REST [`SigningContext`] into its signable parts.
///
/// Shared by HMAC-passphrase venues (Bitget/OKX/…) whose `sign_with_context`
/// REST arms were byte-identical: extract method/path/headers/body or fail
/// with a typed auth error. Returns `(method, path, headers, body)`.
pub fn rest_parts<'c, 'a>(
    context: &'c mut SigningContext<'a>,
) -> TransportResult<(
    &'a http::Method,
    &'a str,
    &'c mut HeaderMap,
    Option<&'a [u8]>,
)> {
    let method = context
        .method
        .ok_or_else(|| missing_context("HTTP method"))?;
    let path = context.path.ok_or_else(|| missing_context("path"))?;
    let headers = context
        .headers
        .as_deref_mut()
        .ok_or_else(|| missing_context("headers"))?;
    Ok((method, path, headers, context.body))
}

/// Whether this context is a WebSocket authenticate-stage signing call.
///
/// Non-authenticate stages must return [`SigningOutput::default`] without
/// touching timestamps or keys.
#[must_use]
pub fn is_ws_authenticate(context: &SigningContext<'_>) -> bool {
    context.transport == SigningTransport::WebSocket
        && matches!(context.stage, SigningStage::Authenticate)
}

/// Look up a string WS auth parameter (e.g. `"timestamp"`).
#[must_use]
pub fn ws_param<'a>(context: &SigningContext<'a>, key: &str) -> Option<&'a str> {
    context
        .params
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, v)| *v)
}

/// HMAC-SHA256 of `message` with `secret`, Base64-encoded.
///
/// Shared by HMAC venues (Binance/HTX/Bitget/OKX) whose
/// `new_from_slice → update → finalize → BASE64` blocks were copy-pasted.
/// The pre-sign payload assembly stays venue-specific; only these three lines
/// are centralized.
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub fn hmac_sha256_base64(secret: &[u8], message: &[u8]) -> TransportResult<String> {
    use hmac::KeyInit as _;
    let mut mac = Hmac::<Sha256>::new_from_slice(secret)
        .map_err(|e| TransportError::config(format!("HMAC key error: {e}")))?;
    mac.update(message);
    Ok(base64_simd::STANDARD.encode_to_string(mac.finalize().into_bytes()))
}

pub(crate) fn merge_signing_outputs(
    left: SigningOutput,
    right: SigningOutput,
) -> TransportResult<SigningOutput> {
    let query = match (left.query, right.query) {
        (Some(a), Some(b)) => Some(format!("{a}&{b}")),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };

    let message = match (left.message, right.message) {
        (Some(a), Some(b)) if a == b => Some(a),
        (Some(_), Some(_)) => {
            return Err(TransportError::auth(
                "Composite authentication produced multiple WebSocket auth payloads",
            ));
        }
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };

    Ok(SigningOutput { query, message })
}

/// Authentication trait for signing requests.
#[async_trait]
pub trait Authentication: Send + Sync {
    /// Sign a request by modifying headers and optionally returning query parameters.
    ///
    /// # Arguments
    /// * `method` - HTTP method
    /// * `path` - Request path (optionally including query, without base URL)
    /// * `headers` - Mutable headers to modify
    /// * `body` - Optional request body bytes
    ///
    /// # Returns
    /// Optional query string to append to the URL
    async fn sign(
        &self,
        method: &http::Method,
        path: &str,
        headers: &mut HeaderMap,
        body: Option<&[u8]>,
    ) -> TransportResult<Option<String>>;

    /// Sign using the unified REST/WS context model.
    async fn sign_with_context(
        &self,
        context: &mut SigningContext<'_>,
    ) -> TransportResult<SigningOutput> {
        match context.transport {
            SigningTransport::Rest => {
                let method = context
                    .method
                    .ok_or_else(|| missing_context("HTTP method"))?;
                let path = context.path.ok_or_else(|| missing_context("path"))?;
                let headers = context
                    .headers
                    .as_deref_mut()
                    .ok_or_else(|| missing_context("headers"))?;
                let query = self.sign(method, path, headers, context.body).await?;
                Ok(SigningOutput {
                    query,
                    message: None,
                })
            }
            SigningTransport::WebSocket => Ok(SigningOutput {
                query: None,
                message: if matches!(context.stage, SigningStage::Authenticate) {
                    self.ws_auth_message()
                } else {
                    None
                },
            }),
        }
    }

    /// Build a WebSocket auth payload using the unified context API.
    async fn sign_websocket(
        &self,
        stage: SigningStage,
        path: Option<&str>,
        params: &[(&str, &str)],
    ) -> TransportResult<Option<String>> {
        let mut context = SigningContext::websocket(stage);
        if let Some(path) = path {
            context = context.with_path(path);
        }
        context = context.with_params(params);
        Ok(self.sign_with_context(&mut context).await?.message)
    }

    /// Generate WebSocket authentication message (if needed).
    fn ws_auth_message(&self) -> Option<String> {
        None
    }

    /// Whether this strategy carries no credentials.
    ///
    /// The REST client uses this to bill public (unauthenticated) reads to the
    /// public rate-limit bucket instead of the private one. Defaults to
    /// `false`: a strategy that does not override this is assumed to be
    /// credentialed, which is the conservative choice for budgeting.
    fn is_anonymous(&self) -> bool {
        false
    }
}

/// No authentication.
#[derive(Debug, Clone, Default)]
pub struct NoAuth;

#[async_trait]
impl Authentication for NoAuth {
    async fn sign(
        &self,
        _method: &http::Method,
        _path: &str,
        _headers: &mut HeaderMap,
        _body: Option<&[u8]>,
    ) -> TransportResult<Option<String>> {
        Ok(None)
    }

    fn is_anonymous(&self) -> bool {
        true
    }
}

/// API Key authentication (via header or query parameter).
#[derive(Debug, Clone)]
pub struct ApiKeyAuth {
    pub(crate) key_name: String,
    pub(crate) key_value: String,
    pub(crate) location: ApiKeyLocation,
}

/// Where to place the API key.
#[derive(Debug, Clone)]
pub enum ApiKeyLocation {
    /// Place in HTTP header
    Header,
    /// Place in query parameter
    Query,
}

impl ApiKeyAuth {
    /// Create API key authentication via header.
    pub fn header(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            key_name: name.into(),
            key_value: value.into(),
            location: ApiKeyLocation::Header,
        }
    }

    /// Create API key authentication via query parameter.
    pub fn query(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            key_name: name.into(),
            key_value: value.into(),
            location: ApiKeyLocation::Query,
        }
    }
}

#[async_trait]
impl Authentication for ApiKeyAuth {
    async fn sign(
        &self,
        _method: &http::Method,
        _path: &str,
        headers: &mut HeaderMap,
        _body: Option<&[u8]>,
    ) -> TransportResult<Option<String>> {
        match self.location {
            ApiKeyLocation::Header => {
                let header_value = http::header::HeaderValue::from_bytes(self.key_value.as_bytes())
                    .map_err(|e| TransportError::auth(e.to_string()))?;
                let header_name = http::header::HeaderName::from_bytes(self.key_name.as_bytes())
                    .map_err(|e| TransportError::auth(e.to_string()))?;
                headers.insert(header_name, header_value);
                Ok(None)
            }
            ApiKeyLocation::Query => {
                let mut serializer = form_urlencoded::Serializer::new(String::new());
                serializer.append_pair(&self.key_name, &self.key_value);
                Ok(Some(serializer.finish()))
            }
        }
    }
}

/// Bearer token authentication.
#[derive(Clone)]
pub struct BearerAuth {
    pub(crate) token: String,
}

impl std::fmt::Debug for BearerAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BearerAuth").field("token", &"***").finish()
    }
}

impl BearerAuth {
    /// Create a new bearer token authentication.
    pub fn new(token: impl Into<String>) -> Self {
        Self {
            token: token.into(),
        }
    }
}

#[async_trait]
impl Authentication for BearerAuth {
    async fn sign(
        &self,
        _method: &http::Method,
        _path: &str,
        headers: &mut HeaderMap,
        _body: Option<&[u8]>,
    ) -> TransportResult<Option<String>> {
        let auth_value = format!("Bearer {}", self.token);
        let header_value = http::header::HeaderValue::from_str(&auth_value)
            .map_err(|e| TransportError::auth(e.to_string()))?;
        headers.insert(http::header::AUTHORIZATION, header_value);
        Ok(None)
    }
}

/// HMAC algorithm for signing.
#[derive(Debug, Clone, Copy)]
pub enum HmacAlgorithm {
    /// SHA-256
    Sha256,
    /// SHA-512
    Sha512,
}

/// HMAC signature authentication (commonly used by exchanges like Binance, OKX).
#[derive(Clone)]
pub struct HmacAuth {
    pub(crate) api_key: String,
    pub(crate) secret_key: String,
    pub(crate) algorithm: HmacAlgorithm,
    /// Header name for API key
    pub(crate) api_key_header: String,
    /// Header name for signature
    pub(crate) signature_header: Option<String>,
    /// Query parameter name for signature (if not using header)
    pub(crate) signature_param: Option<String>,
    /// Header/Query name for timestamp
    pub(crate) timestamp_param: String,
    /// Whether to include timestamp in query
    pub(crate) timestamp_in_query: bool,
}

impl std::fmt::Debug for HmacAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HmacAuth")
            .field("api_key", &"***")
            .field("secret_key", &"***")
            .field("algorithm", &self.algorithm)
            .field("api_key_header", &self.api_key_header)
            .field("signature_header", &self.signature_header)
            .field("signature_param", &self.signature_param)
            .field("timestamp_param", &self.timestamp_param)
            .field("timestamp_in_query", &self.timestamp_in_query)
            .finish()
    }
}

impl HmacAuth {
    /// Create HMAC authentication with default settings (Binance-style).
    pub fn new(api_key: impl Into<String>, secret_key: impl Into<String>) -> Self {
        Self {
            api_key: api_key.into(),
            secret_key: secret_key.into(),
            algorithm: HmacAlgorithm::Sha256,
            api_key_header: "X-MBX-APIKEY".to_string(),
            signature_header: None,
            signature_param: Some("signature".to_string()),
            timestamp_param: "timestamp".to_string(),
            timestamp_in_query: true,
        }
    }

    /// Set the HMAC algorithm.
    pub fn algorithm(mut self, algorithm: HmacAlgorithm) -> Self {
        self.algorithm = algorithm;
        self
    }

    /// Set the API key header name.
    pub fn api_key_header(mut self, name: impl Into<String>) -> Self {
        self.api_key_header = name.into();
        self
    }

    /// Set signature to be placed in header.
    pub fn signature_header(mut self, name: impl Into<String>) -> Self {
        self.signature_header = Some(name.into());
        self.signature_param = None;
        self
    }

    /// Set signature to be placed in query parameter.
    pub fn signature_param(mut self, name: impl Into<String>) -> Self {
        self.signature_param = Some(name.into());
        self.signature_header = None;
        self
    }

    /// Set timestamp parameter name.
    pub fn timestamp_param(mut self, name: impl Into<String>) -> Self {
        self.timestamp_param = name.into();
        self
    }

    /// Set whether timestamp should be in query.
    pub fn timestamp_in_query(mut self, in_query: bool) -> Self {
        self.timestamp_in_query = in_query;
        self
    }

    /// Milliseconds since the UNIX epoch for request signing.
    ///
    /// Fails (instead of silently substituting zero) when the system clock is
    /// behind the epoch: a zero timestamp produces a signature the venue can
    /// never verify, so surfacing [`TransportError::Config`] here keeps a
    /// broken clock from looking like bad credentials.
    pub(crate) fn get_timestamp_ms() -> TransportResult<u64> {
        SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).map_err(|e| {
            tracing::warn!(error = %e, "system clock is behind the UNIX epoch; cannot sign request");
            TransportError::config(format!("system clock is behind the UNIX epoch: {e}"))
        })
    }

    pub(crate) fn sign_message(&self, message: &str) -> TransportResult<String> {
        use hmac::{Hmac, KeyInit, Mac};

        match self.algorithm {
            HmacAlgorithm::Sha256 => {
                type HmacSha256 = Hmac<sha2::Sha256>;
                let mut mac = HmacSha256::new_from_slice(self.secret_key.as_bytes())
                    .map_err(|_| TransportError::auth("Invalid secret key length"))?;
                mac.update(message.as_bytes());
                Ok(const_hex::encode(mac.finalize().into_bytes()))
            }
            HmacAlgorithm::Sha512 => {
                type HmacSha512 = Hmac<sha2::Sha512>;
                let mut mac = HmacSha512::new_from_slice(self.secret_key.as_bytes())
                    .map_err(|_| TransportError::auth("Invalid secret key length"))?;
                mac.update(message.as_bytes());
                Ok(const_hex::encode(mac.finalize().into_bytes()))
            }
        }
    }

    pub(crate) fn canonical_path_and_query(path: &str) -> (String, String) {
        if let Ok(url) = Url::parse(path) {
            return (
                if url.path().is_empty() {
                    "/".to_string()
                } else {
                    url.path().to_string()
                },
                url.query().unwrap_or_default().to_string(),
            );
        }

        if let Some((raw_path, raw_query)) = path.split_once('?') {
            (
                if raw_path.is_empty() {
                    "/".to_string()
                } else {
                    raw_path.to_string()
                },
                raw_query.to_string(),
            )
        } else {
            (
                if path.is_empty() {
                    "/".to_string()
                } else {
                    path.to_string()
                },
                String::new(),
            )
        }
    }

    pub(crate) fn join_query(left: &str, right: &str) -> String {
        match (left.is_empty(), right.is_empty()) {
            (true, true) => String::new(),
            (false, true) => left.to_string(),
            (true, false) => right.to_string(),
            (false, false) => format!("{left}&{right}"),
        }
    }
}

#[async_trait]
impl Authentication for HmacAuth {
    async fn sign(
        &self,
        method: &http::Method,
        path: &str,
        headers: &mut HeaderMap,
        body: Option<&[u8]>,
    ) -> TransportResult<Option<String>> {
        let timestamp = Self::get_timestamp_ms()?;
        let timestamp_str = timestamp.to_string();
        let (canonical_path, request_query) = Self::canonical_path_and_query(path);

        // Add API key header
        let api_key_value = http::header::HeaderValue::from_bytes(self.api_key.as_bytes())
            .map_err(|e| TransportError::auth(e.to_string()))?;
        let api_key_name = http::header::HeaderName::from_bytes(self.api_key_header.as_bytes())
            .map_err(|e| TransportError::auth(e.to_string()))?;
        headers.insert(api_key_name, api_key_value);

        // Build message to sign
        let body_str = body.map_or_default(|b| String::from_utf8_lossy(b).into_owned());

        let timestamp_query = if self.timestamp_in_query {
            let mut serializer = form_urlencoded::Serializer::new(String::new());
            serializer.append_pair(&self.timestamp_param, &timestamp_str);
            serializer.finish()
        } else {
            String::new()
        };
        let canonical_query = Self::join_query(&request_query, &timestamp_query);

        let message = if body_str.is_empty() {
            format!(
                "{}\n{}\n{}",
                method.as_str(),
                canonical_path,
                canonical_query
            )
        } else {
            format!(
                "{}\n{}\n{}\n{}",
                method.as_str(),
                canonical_path,
                canonical_query,
                body_str
            )
        };

        let signature = self.sign_message(&message)?;

        if !self.timestamp_in_query {
            let ts_value = http::header::HeaderValue::from_str(&timestamp_str)
                .map_err(|e| TransportError::auth(e.to_string()))?;
            let ts_name = http::header::HeaderName::from_bytes(self.timestamp_param.as_bytes())
                .map_err(|e| TransportError::auth(e.to_string()))?;
            headers.insert(ts_name, ts_value);
        }

        // Add signature
        if let Some(ref header_name) = self.signature_header {
            let sig_value = http::header::HeaderValue::from_str(&signature)
                .map_err(|e| TransportError::auth(e.to_string()))?;
            let sig_name = http::header::HeaderName::from_bytes(header_name.as_bytes())
                .map_err(|e| TransportError::auth(e.to_string()))?;
            headers.insert(sig_name, sig_value);
            if self.timestamp_in_query {
                Ok(Some(timestamp_query))
            } else {
                Ok(None)
            }
        } else if let Some(ref param_name) = self.signature_param {
            let mut serializer = form_urlencoded::Serializer::new(String::new());
            if self.timestamp_in_query {
                serializer.append_pair(&self.timestamp_param, &timestamp_str);
            }
            serializer.append_pair(param_name, &signature);
            Ok(Some(serializer.finish()))
        } else if self.timestamp_in_query {
            Ok(Some(timestamp_query))
        } else {
            Ok(None)
        }
    }
}

/// Composite authentication that combines two authenticators.
///
/// For more than two authenticators, nest `CompositeAuth` instances:
/// ```rust
/// use hpx::exchange::auth::{ApiKeyAuth, BearerAuth, CompositeAuth, NoAuth};
///
/// let auth = CompositeAuth::new(ApiKeyAuth::header("X-API-KEY", "key"), BearerAuth::new("token"));
/// ```
#[derive(Debug, Clone)]
pub struct CompositeAuth<A, B> {
    pub(crate) first: A,
    pub(crate) second: B,
}

impl<A, B> CompositeAuth<A, B>
where
    A: Authentication,
    B: Authentication,
{
    /// Create a new composite authentication from two authenticators.
    pub fn new(first: A, second: B) -> Self {
        Self { first, second }
    }
}
