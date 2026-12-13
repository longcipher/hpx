//! Alloy-inspired HTTP transport adapter.
//!
//! `hpx::Client` already provides the protocol engine and connection pool.
//! `HttpTransport` is the thin, typed adapter that the higher-level exchange
//! client uses: it owns a base URL, applies a response-size bound, converts
//! non-success statuses into the shared typed error taxonomy, and exposes the
//! raw status/headers/body so callers can inspect venue-specific error
//! envelopes without losing the HTTP metadata.

use std::{fmt, time::Duration};

use bytes::Bytes;
use http::{HeaderMap, Method, StatusCode};
use serde::de::DeserializeOwned;
use url::Url;

use super::error::{TransportError, TransportResult};

/// Settings shared by every request issued through an [`HttpTransport`].
#[derive(Clone, Debug, Default)]
pub struct HttpTransportSettings {
    /// Maximum number of response-body bytes retained in memory.
    ///
    /// `None` keeps the body unbounded. Exchange clients should set a bound:
    /// a malformed or hostile response must not be able to exhaust the process.
    pub max_response_size: Option<usize>,
}

impl HttpTransportSettings {
    /// Create default settings.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Bound the retained response body.
    #[must_use]
    pub const fn max_response_size(mut self, max: usize) -> Self {
        self.max_response_size = Some(max);
        self
    }
}

/// A complete HTTP response retained by the transport.
#[derive(Clone, Debug)]
pub struct HttpResponse {
    /// Response status.
    pub status: StatusCode,
    /// Response headers.
    pub headers: HeaderMap,
    /// Response body.
    pub body: Bytes,
    /// Final request URL (after joining the base URL).
    pub url: Url,
}

impl HttpResponse {
    /// Parse the body as JSON.
    ///
    /// # Errors
    ///
    /// Returns [`TransportError::Serialization`] when the body is not valid
    /// JSON for `T`.
    pub fn json<T: DeserializeOwned>(&self) -> TransportResult<T> {
        Ok(serde_json::from_slice(&self.body)?)
    }

    /// Interpret the body as UTF-8 text.
    ///
    /// # Errors
    ///
    /// Returns [`TransportError::ProtocolError`] when the body is not valid
    /// UTF-8.
    pub fn text(&self) -> TransportResult<&str> {
        std::str::from_utf8(&self.body).map_err(|err| {
            TransportError::protocol_error(format!("response body is not valid UTF-8: {err}"))
        })
    }

    /// Convert a non-success status into a typed transport error.
    ///
    /// `429` becomes [`TransportError::RateLimit`] and carries `Retry-After`
    /// when the server sent it. Other non-success statuses become
    /// [`TransportError::Api`] with the body retained for diagnostics.
    ///
    /// # Errors
    ///
    /// Returns the typed error for every non-2xx status.
    pub fn error_for_status(self) -> TransportResult<Self> {
        if self.status.is_success() {
            return Ok(self);
        }
        let retry_after = retry_after(&self.headers);
        Err(TransportError::from_http_status(
            self.status,
            String::from_utf8_lossy(&self.body).into_owned(),
            retry_after,
        ))
    }
}

/// A typed HTTP transport bound to one base URL.
#[derive(Clone, Debug)]
pub struct HttpTransport {
    client: crate::Client,
    base_url: Url,
    settings: HttpTransportSettings,
}

impl HttpTransport {
    /// Create a transport from an existing client and base URL.
    ///
    /// # Errors
    ///
    /// Returns [`TransportError::Config`] when `base_url` is not an absolute
    /// `http`/`https` URL.
    pub fn new(client: crate::Client, base_url: impl AsRef<str>) -> TransportResult<Self> {
        let base_url = Url::parse(base_url.as_ref())
            .map_err(|err| TransportError::config(format!("invalid base URL: {err}")))?;
        if base_url.scheme() != "http" && base_url.scheme() != "https" {
            return Err(TransportError::config(format!(
                "base URL must use http or https, got {}",
                base_url.scheme()
            )));
        }
        Ok(Self {
            client,
            base_url,
            settings: HttpTransportSettings::default(),
        })
    }

    /// Replace the transport settings.
    #[must_use]
    pub fn with_settings(mut self, settings: HttpTransportSettings) -> Self {
        self.settings = settings;
        self
    }

    /// The underlying hpx client.
    #[must_use]
    pub fn client(&self) -> &crate::Client {
        &self.client
    }

    /// The configured base URL.
    #[must_use]
    pub fn base_url(&self) -> &Url {
        &self.base_url
    }

    /// Send a request to `path` (absolute URLs bypass the base URL).
    ///
    /// # Errors
    ///
    /// Returns a typed transport error for invalid URLs, I/O failures, or a
    /// response body larger than [`HttpTransportSettings::max_response_size`].
    pub async fn request(
        &self,
        method: Method,
        path: &str,
        headers: HeaderMap,
        body: Bytes,
    ) -> TransportResult<HttpResponse> {
        let url = self.resolve(path)?;
        let mut response = self
            .client
            .request(method, url.as_str())
            .headers(headers)
            .body(body)
            .send()
            .await?;
        let status = response.status();
        let response_headers = response.headers().clone();
        let body = read_body_limited(&mut response, self.settings.max_response_size).await?;
        Ok(HttpResponse {
            status,
            headers: response_headers,
            body,
            url,
        })
    }

    /// Send a GET request.
    ///
    /// # Errors
    ///
    /// See [`Self::request`].
    pub async fn get(&self, path: &str) -> TransportResult<HttpResponse> {
        self.request(Method::GET, path, HeaderMap::new(), Bytes::new())
            .await
    }

    /// Send a POST request with a body.
    ///
    /// # Errors
    ///
    /// See [`Self::request`].
    pub async fn post(&self, path: &str, body: Bytes) -> TransportResult<HttpResponse> {
        self.request(Method::POST, path, HeaderMap::new(), body)
            .await
    }

    /// Send a request and turn non-2xx statuses into typed errors.
    ///
    /// # Errors
    ///
    /// See [`Self::request`] and [`HttpResponse::error_for_status`].
    pub async fn execute(
        &self,
        method: Method,
        path: &str,
        headers: HeaderMap,
        body: Bytes,
    ) -> TransportResult<HttpResponse> {
        self.request(method, path, headers, body)
            .await?
            .error_for_status()
    }

    fn resolve(&self, path: &str) -> TransportResult<Url> {
        if path.starts_with("http://") || path.starts_with("https://") {
            return Url::parse(path)
                .map_err(|err| TransportError::config(format!("invalid request URL: {err}")));
        }
        self.base_url
            .join(path)
            .map_err(|err| TransportError::config(format!("invalid request path: {err}")))
    }
}

/// Connection details for an [`HttpTransport`].
#[derive(Clone, Debug)]
pub struct HttpConnect {
    url: Url,
    settings: HttpTransportSettings,
    client: Option<crate::Client>,
}

impl HttpConnect {
    /// Create a connection descriptor from a base URL.
    ///
    /// # Errors
    ///
    /// Returns [`TransportError::Config`] for an invalid URL.
    pub fn new(url: impl AsRef<str>) -> TransportResult<Self> {
        let url = Url::parse(url.as_ref())
            .map_err(|err| TransportError::config(format!("invalid HTTP URL: {err}")))?;
        Ok(Self {
            url,
            settings: HttpTransportSettings::default(),
            client: None,
        })
    }

    /// Reuse an existing client (and therefore its pool, TLS and proxy setup).
    #[must_use]
    pub fn with_client(mut self, client: crate::Client) -> Self {
        self.client = Some(client);
        self
    }

    /// Replace the transport settings.
    #[must_use]
    pub fn with_settings(mut self, settings: HttpTransportSettings) -> Self {
        self.settings = settings;
        self
    }

    /// The target URL.
    #[must_use]
    pub fn url(&self) -> &Url {
        &self.url
    }

    /// Whether the target host is local.
    #[must_use]
    pub fn is_local(&self) -> bool {
        is_local_url(&self.url)
    }

    /// Build the transport.
    ///
    /// # Errors
    ///
    /// Returns a typed error when the base URL is unsupported or the client
    /// cannot be built.
    pub fn build(&self) -> TransportResult<HttpTransport> {
        let client = match &self.client {
            Some(client) => client.clone(),
            None => crate::Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .map_err(|err| {
                    TransportError::config(format!("failed to build HTTP client: {err}"))
                })?,
        };
        HttpTransport::new(client, self.url.as_str())
            .map(|transport| transport.with_settings(self.settings.clone()))
    }
}

/// Whether a URL points at a loopback/local host.
#[must_use]
pub fn is_local_url(url: &Url) -> bool {
    match url.host_str() {
        Some("localhost" | "127.0.0.1" | "::1") => true,
        Some(host) => host.starts_with("127.") || host.ends_with(".localhost"),
        None => false,
    }
}

/// Parse a `Retry-After` header (delta-seconds form) into a duration.
#[must_use]
pub fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    headers
        .get(http::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
}

async fn read_body_limited(
    response: &mut crate::Response,
    max: Option<usize>,
) -> TransportResult<Bytes> {
    let mut out = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if let Some(max) = max
            && out.len().saturating_add(chunk.len()) > max
        {
            return Err(TransportError::capacity_exceeded(format!(
                "response body exceeds the {max} byte limit"
            )));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(out))
}

impl fmt::Display for HttpResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.status.as_u16(), self.url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_url_detection() {
        assert!(is_local_url(
            &Url::parse("http://localhost:8545").expect("url")
        ));
        assert!(is_local_url(
            &Url::parse("http://127.0.0.1:8545").expect("url")
        ));
        assert!(is_local_url(
            &Url::parse("http://127.1.2.3:8545").expect("url")
        ));
        assert!(is_local_url(
            &Url::parse("http://foo.localhost").expect("url")
        ));
        assert!(!is_local_url(
            &Url::parse("https://api.binance.com").expect("url")
        ));
    }

    #[test]
    fn retry_after_parses_delta_seconds() {
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::RETRY_AFTER,
            http::HeaderValue::from_static("3"),
        );
        assert_eq!(retry_after(&headers), Some(Duration::from_secs(3)));
        assert_eq!(retry_after(&HeaderMap::new()), None);
    }

    async fn spawn_raw_server(response: &'static [u8]) -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            // Drain the request head before replying; closing the socket while
            // the client is still writing turns the exchange into a reset.
            let mut head = [0_u8; 1024];
            let _ = socket.read(&mut head).await;
            socket.write_all(response).await.expect("write");
            socket.shutdown().await.expect("shutdown");
        });
        addr
    }

    #[tokio::test]
    async fn get_retains_status_headers_and_body() {
        let addr =
            spawn_raw_server(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nX-Test: yes\r\n\r\nok")
                .await;
        let transport = HttpTransport::new(
            crate::Client::builder()
                .no_proxy()
                .http1_only()
                .build()
                .expect("client"),
            format!("http://{addr}"),
        )
        .expect("transport");
        let response = transport.get("/v1/ping").await.expect("request");
        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(response.headers.get("x-test").expect("header"), "yes");
        assert_eq!(response.text().expect("text"), "ok");
    }

    #[tokio::test]
    async fn max_response_size_is_enforced_while_streaming() {
        let addr = spawn_raw_server(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\n12345678").await;
        let settings = HttpTransportSettings::new().max_response_size(4);
        let transport = HttpTransport::new(
            crate::Client::builder()
                .no_proxy()
                .http1_only()
                .build()
                .expect("client"),
            format!("http://{addr}"),
        )
        .expect("transport")
        .with_settings(settings);
        let err = transport.get("/big").await.expect_err("must reject");
        assert!(
            matches!(err, TransportError::CapacityExceeded { .. }),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test]
    async fn error_for_status_preserves_retry_after() {
        let addr = spawn_raw_server(
            b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 2\r\nContent-Length: 4\r\n\r\nslow",
        )
        .await;
        let transport = HttpTransport::new(
            crate::Client::builder()
                .no_proxy()
                .http1_only()
                .build()
                .expect("client"),
            format!("http://{addr}"),
        )
        .expect("transport");
        let response = transport.get("/limited").await.expect("response");
        let err = response.error_for_status().expect_err("must fail");
        assert!(
            matches!(err, TransportError::RateLimit { retry_after: Some(value) } if value == Duration::from_secs(2))
        );
    }

    #[test]
    fn non_success_maps_to_rate_limit() {
        let response = HttpResponse {
            status: StatusCode::TOO_MANY_REQUESTS,
            headers: HeaderMap::new(),
            body: Bytes::from_static(b"slow down"),
            url: Url::parse("https://api.example.com").expect("url"),
        };
        let err = response.error_for_status().expect_err("must fail");
        assert!(matches!(err, TransportError::RateLimit { .. }));
        assert!(err.is_retryable());
    }
}

#[async_trait::async_trait]
impl super::connect::TransportConnect for HttpConnect {
    type Transport = HttpTransport;

    fn is_local(&self) -> bool {
        self.is_local()
    }

    async fn connect(&self) -> TransportResult<Self::Transport> {
        self.build()
    }
}
