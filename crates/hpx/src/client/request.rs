use std::{
    convert::TryFrom,
    fmt,
    future::Future,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::Arc,
    time::Duration,
};

use http::{Extensions, Request as HttpRequest, Uri, Version};
#[cfg(any(feature = "query", feature = "form", feature = "json"))]
use serde::Serialize;
#[cfg(feature = "multipart")]
use {super::multipart, bytes::Bytes, http::header::CONTENT_LENGTH};

#[cfg(any(
    feature = "gzip",
    feature = "zstd",
    feature = "brotli",
    feature = "deflate",
))]
use super::layer::decoder::AcceptEncoding;
use super::{
    Body, EmulationFactory, Response,
    http::{Client, future::Pending},
    layer::{
        config::{DefaultHeaders, ProxySelection, RequestOptions},
        timeout::TimeoutOptions,
    },
};
#[cfg(feature = "cookies")]
use crate::cookie::{CookieStore, IntoCookieStore};
#[cfg(any(feature = "multipart", feature = "form", feature = "json"))]
use crate::header::CONTENT_TYPE;
use crate::{
    Error, Method, Proxy,
    config::{RequestConfig, RequestConfigValue},
    ext::UriExt,
    header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, OrigHeaderMap},
    redirect,
};

/// A request which can be executed with [`Client::execute()`].
#[derive(Debug)]
pub struct Request(http::Request<Option<Body>>);

/// A builder to construct the properties of a [`Request`].
///
/// To construct a [`RequestBuilder`], refer to the [`Client`] documentation.
///
/// # Error Deferral
///
/// All setter methods follow a consistent "first-error-wins" pattern: if the
/// builder is already in an error state (e.g. from a failed header conversion),
/// subsequent setters silently skip their operation. The stored error is
/// surfaced at [`send()`](Self::send) or [`build()`](Self::build) time.
#[must_use = "RequestBuilder does nothing until you 'send' it"]
pub struct RequestBuilder {
    client: Client,
    request: crate::Result<Request>,
}

impl fmt::Debug for RequestBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RequestBuilder")
            .field("request", &self.request)
            .finish_non_exhaustive()
    }
}

impl Request {
    /// Constructs a new [`Request`].
    pub fn new(method: Method, uri: Uri) -> Self {
        let mut request = http::Request::new(None);
        *request.method_mut() = method;
        *request.uri_mut() = uri;
        Self(request)
    }

    /// Construct an [`hpx::Request`](crate::Request) from any standard [`http::Request`].
    ///
    /// Unlike the blanket `From<http::Request<T>> for Request` impl, this accepts any
    /// `http-body` compatible body type and wraps it for streaming without pre-buffering.
    /// This is useful when forwarding framework-native request bodies such as
    /// `axum::extract::Request` into `hpx`.
    pub fn from_http<B>(req: HttpRequest<B>) -> Self
    where
        B: http_body::Body + Send + Sync + 'static,
        B::Data: Into<bytes::Bytes>,
        B::Error: Into<crate::error::BoxError>,
    {
        let (parts, body) = req.into_parts();
        let version = parts.version;
        let mut request = Self(HttpRequest::from_parts(parts, Some(Body::wrap(body))));
        if version != Version::HTTP_11 {
            *request.version_mut() = Some(version);
        }
        request
    }

    /// Get the method.
    #[inline]
    pub fn method(&self) -> &Method {
        self.0.method()
    }

    /// Get a mutable reference to the method.
    #[inline]
    pub fn method_mut(&mut self) -> &mut Method {
        self.0.method_mut()
    }

    /// Get the uri.
    #[inline]
    pub fn uri(&self) -> &Uri {
        self.0.uri()
    }

    /// Get a mutable reference to the uri.
    #[inline]
    pub fn uri_mut(&mut self) -> &mut Uri {
        self.0.uri_mut()
    }

    /// Get the headers.
    #[inline]
    pub fn headers(&self) -> &HeaderMap {
        self.0.headers()
    }

    /// Get a mutable reference to the headers.
    #[inline]
    pub fn headers_mut(&mut self) -> &mut HeaderMap {
        self.0.headers_mut()
    }

    /// Get the body.
    #[inline]
    pub fn body(&self) -> Option<&Body> {
        self.0.body().as_ref()
    }

    /// Get a mutable reference to the body.
    #[inline]
    pub fn body_mut(&mut self) -> &mut Option<Body> {
        self.0.body_mut()
    }

    /// Get the http version.
    #[inline]
    pub fn version(&self) -> Option<Version> {
        self.config::<RequestOptions>()
            .and_then(RequestOptions::enforced_version)
            .or_else(|| {
                let version = self.0.version();
                (version != Version::HTTP_11).then_some(version)
            })
    }

    /// Get a mutable reference to the http version.
    #[inline]
    pub fn version_mut(&mut self) -> &mut Option<Version> {
        self.config_mut::<RequestOptions>()
            .get_or_insert_default()
            .enforced_version_mut()
    }

    /// Attempt to clone the request.
    ///
    /// `None` is returned if the request can not be cloned, i.e. if the body is a stream.
    pub fn try_clone(&self) -> Option<Self> {
        let body = match self.body() {
            Some(body) => Some(body.try_clone()?),
            None => None,
        };
        let mut req = Self::new(self.method().clone(), self.uri().clone());
        *req.headers_mut() = self.headers().clone();
        *req.version_mut() = self.version();
        *req.extensions_mut() = self.extensions().clone();
        *req.body_mut() = body;
        Some(req)
    }

    #[inline]
    pub(crate) fn extensions(&self) -> &Extensions {
        self.0.extensions()
    }

    #[inline]
    pub(crate) fn extensions_mut(&mut self) -> &mut Extensions {
        self.0.extensions_mut()
    }

    #[inline]
    pub(crate) fn config<T>(&self) -> Option<&T::Value>
    where
        T: RequestConfigValue,
    {
        RequestConfig::<T>::get(self.extensions())
    }

    #[inline]
    pub(crate) fn config_mut<T>(&mut self) -> &mut Option<T::Value>
    where
        T: RequestConfigValue,
    {
        RequestConfig::<T>::get_mut(self.extensions_mut())
    }
}

impl RequestBuilder {
    pub(super) fn new(client: Client, request: crate::Result<Request>) -> Self {
        let mut builder = Self { client, request };

        let auth = builder
            .request
            .as_mut()
            .ok()
            .and_then(|req| extract_authority(req.uri_mut()));

        if let Some((username, password)) = auth {
            builder.basic_auth(username, password)
        } else {
            builder
        }
    }

    /// Record an error in the builder if not already in an error state.
    ///
    /// This enforces the "first-error-wins" invariant: only the earliest
    /// error is preserved; subsequent calls are no-ops.
    fn set_error(&mut self, err: crate::Error) {
        if self.request.is_ok() {
            self.request = Err(err);
        }
    }

    /// Assemble a builder starting from an existing `Client` and a `Request`.
    pub const fn from_parts(client: Client, request: Request) -> Self {
        Self {
            client,
            request: crate::Result::Ok(request),
        }
    }

    /// Add a `Header` to this Request with ability to define if `header_value` is sensitive.
    fn header_sensitive<K, V>(mut self, key: K, value: V, sensitive: bool) -> Self
    where
        HeaderName: TryFrom<K>,
        <HeaderName as TryFrom<K>>::Error: Into<http::Error>,
        HeaderValue: TryFrom<V>,
        <HeaderValue as TryFrom<V>>::Error: Into<http::Error>,
    {
        let mut error = None;
        if let Ok(ref mut req) = self.request {
            match <HeaderName as TryFrom<K>>::try_from(key) {
                Ok(key) => match <HeaderValue as TryFrom<V>>::try_from(value) {
                    Ok(mut value) => {
                        // We want to potentially make an non-sensitive header
                        // to be sensitive, not the reverse. So, don't turn off
                        // a previously sensitive header.
                        if sensitive {
                            value.set_sensitive(true);
                        }
                        req.headers_mut().append(key, value);
                    }
                    Err(e) => error = Some(Error::builder(e.into())),
                },
                Err(e) => error = Some(Error::builder(e.into())),
            }
        }
        if let Some(err) = error {
            self.set_error(err);
        }
        self
    }

    /// Add a `Header` to this Request.
    ///
    /// If the header is already present, the value will be replaced.
    #[inline]
    pub fn header<K, V>(self, key: K, value: V) -> Self
    where
        HeaderName: TryFrom<K>,
        <HeaderName as TryFrom<K>>::Error: Into<http::Error>,
        HeaderValue: TryFrom<V>,
        <HeaderValue as TryFrom<V>>::Error: Into<http::Error>,
    {
        self.header_sensitive(key, value, false)
    }

    /// Add a set of Headers to the existing ones on this Request.
    ///
    /// The headers will be merged in to any already set.
    pub fn headers(mut self, headers: HeaderMap) -> Self {
        if let Ok(ref mut req) = self.request {
            crate::util::replace_headers(req.headers_mut(), headers);
        }
        self
    }

    /// Set the original headers for this request.
    pub fn orig_headers(mut self, orig_headers: OrigHeaderMap) -> Self {
        if let Ok(ref mut req) = self.request {
            req.config_mut::<OrigHeaderMap>().replace(orig_headers);
        }
        self
    }

    /// Enable or disable client default headers for this request.
    ///
    /// By default, client default headers are included. Set to `false` to skip them.
    pub fn default_headers(mut self, enable: bool) -> Self {
        if let Ok(ref mut req) = self.request {
            req.config_mut::<DefaultHeaders>().replace(enable);
        }
        self
    }

    /// Enable HTTP authentication.
    ///
    /// ```rust
    /// # use hpx::Error;
    /// #
    /// # async fn run() -> Result<(), Error> {
    /// let client = hpx::Client::new();
    /// let resp = client
    ///     .get("http://httpbin.org/get")
    ///     .auth("your_token_here")
    ///     .send()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn auth<V>(self, token: V) -> Self
    where
        HeaderValue: TryFrom<V>,
        <HeaderValue as TryFrom<V>>::Error: Into<http::Error>,
    {
        self.header_sensitive(AUTHORIZATION, token, true)
    }

    /// Enable HTTP basic authentication.
    ///
    /// ```rust
    /// # use hpx::Error;
    ///
    /// # async fn run() -> Result<(), Error> {
    /// let client = hpx::Client::new();
    /// let resp = client
    ///     .delete("http://httpbin.org/delete")
    ///     .basic_auth("admin", Some("good password"))
    ///     .send()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn basic_auth<U, P>(self, username: U, password: Option<P>) -> Self
    where
        U: fmt::Display,
        P: fmt::Display,
    {
        let header_value = crate::util::basic_auth(username, password);
        self.header_sensitive(AUTHORIZATION, header_value, true)
    }

    /// Enable HTTP bearer authentication.
    ///
    /// ```rust
    /// # use hpx::Error;
    /// #
    /// # async fn run() -> Result<(), Error> {
    /// let client = hpx::Client::new();
    /// let resp = client
    ///     .get("http://httpbin.org/get")
    ///     .bearer_auth("your_token_here")
    ///     .send()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn bearer_auth<T>(self, token: T) -> Self
    where
        T: fmt::Display,
    {
        let header_value = format!("Bearer {token}");
        self.header_sensitive(AUTHORIZATION, header_value, true)
    }

    /// Enables a request timeout.
    ///
    /// The timeout is applied from when the request starts connecting until the
    /// response body has finished. It affects only this request and overrides
    /// the timeout configured using `ClientBuilder::timeout()`.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        if let Ok(ref mut req) = self.request {
            req.config_mut::<TimeoutOptions>()
                .get_or_insert_default()
                .total_timeout(timeout);
        }
        self
    }

    /// Enables a read timeout.
    ///
    /// The read timeout is applied from when the response body starts being read
    /// until the response body has finished. It affects only this request and
    /// overrides the read timeout configured using `ClientBuilder::read_timeout()`.
    pub fn read_timeout(mut self, timeout: Duration) -> Self {
        if let Ok(ref mut req) = self.request {
            req.config_mut::<TimeoutOptions>()
                .get_or_insert_default()
                .read_timeout(timeout);
        }
        self
    }

    /// Sets the global (end-to-end) timeout for this request.
    pub fn timeout_global(mut self, timeout: Option<Duration>) -> Self {
        if let Ok(ref mut req) = self.request {
            req.config_mut::<TimeoutOptions>()
                .get_or_insert_default()
                .timeout_global(timeout);
        }
        self
    }

    /// Sets the per-call timeout for this request (resets on redirect).
    pub fn timeout_per_call(mut self, timeout: Option<Duration>) -> Self {
        if let Ok(ref mut req) = self.request {
            req.config_mut::<TimeoutOptions>()
                .get_or_insert_default()
                .timeout_per_call(timeout);
        }
        self
    }

    /// Sets the DNS resolution timeout for this request.
    pub fn timeout_resolve(mut self, timeout: Option<Duration>) -> Self {
        if let Ok(ref mut req) = self.request {
            req.config_mut::<TimeoutOptions>()
                .get_or_insert_default()
                .timeout_resolve(timeout);
        }
        self
    }

    /// Sets the connect (TCP + TLS handshake) timeout for this request.
    pub fn timeout_connect(mut self, timeout: Option<Duration>) -> Self {
        if let Ok(ref mut req) = self.request {
            req.config_mut::<TimeoutOptions>()
                .get_or_insert_default()
                .timeout_connect(timeout);
        }
        self
    }

    /// Sets the send-request-headers timeout for this request.
    pub fn timeout_send_request(mut self, timeout: Option<Duration>) -> Self {
        if let Ok(ref mut req) = self.request {
            req.config_mut::<TimeoutOptions>()
                .get_or_insert_default()
                .timeout_send_request(timeout);
        }
        self
    }

    /// Sets the 100-continue await timeout for this request.
    pub fn timeout_await_100(mut self, timeout: Option<Duration>) -> Self {
        if let Ok(ref mut req) = self.request {
            req.config_mut::<TimeoutOptions>()
                .get_or_insert_default()
                .timeout_await_100(timeout);
        }
        self
    }

    /// Sets the send-body timeout for this request.
    pub fn timeout_send_body(mut self, timeout: Option<Duration>) -> Self {
        if let Ok(ref mut req) = self.request {
            req.config_mut::<TimeoutOptions>()
                .get_or_insert_default()
                .timeout_send_body(timeout);
        }
        self
    }

    /// Sets the receive-response-headers timeout for this request.
    pub fn timeout_recv_response(mut self, timeout: Option<Duration>) -> Self {
        if let Ok(ref mut req) = self.request {
            req.config_mut::<TimeoutOptions>()
                .get_or_insert_default()
                .timeout_recv_response(timeout);
        }
        self
    }

    /// Sets the receive-body timeout for this request.
    pub fn timeout_recv_body(mut self, timeout: Option<Duration>) -> Self {
        if let Ok(ref mut req) = self.request {
            req.config_mut::<TimeoutOptions>()
                .get_or_insert_default()
                .timeout_recv_body(timeout);
        }
        self
    }

    /// Set the request body.
    pub fn body<T: Into<Body>>(mut self, body: T) -> Self {
        if let Ok(ref mut req) = self.request {
            *req.body_mut() = Some(body.into());
        }
        self
    }

    /// Sends a multipart/form-data body.
    ///
    /// ```
    /// # use hpx::Error;
    ///
    /// # async fn run() -> Result<(), Error> {
    /// let client = hpx::Client::new();
    /// let form = hpx::multipart::Form::new()
    ///     .text("key3", "value3")
    ///     .text("key4", "value4");
    ///
    /// let response = client.post("your uri").multipart(form).send().await?;
    /// # Ok(())
    /// # }
    /// ```
    #[cfg(feature = "multipart")]
    #[cfg_attr(docsrs, doc(cfg(feature = "multipart")))]
    pub fn multipart(mut self, mut multipart: multipart::Form) -> Self {
        let mut error = None;
        if let Ok(ref mut req) = self.request {
            match HeaderValue::from_maybe_shared(Bytes::from(format!(
                "multipart/form-data; boundary={}",
                multipart.boundary()
            ))) {
                Ok(content_type) => {
                    req.headers_mut()
                        .entry(CONTENT_TYPE)
                        .or_insert(content_type);

                    if let Some(length) = multipart.compute_length() {
                        req.headers_mut()
                            .entry(CONTENT_LENGTH)
                            .or_insert(HeaderValue::from(length));
                    }

                    *req.body_mut() = Some(multipart.stream());
                }
                Err(err) => {
                    error = Some(Error::builder(err));
                }
            }
        }
        if let Some(err) = error {
            self.set_error(err);
        }

        self
    }

    /// Modify the query string of the URI.
    ///
    /// Modifies the URI of this request, adding the parameters provided.
    /// This method appends and does not overwrite. This means that it can
    /// be called multiple times and that existing query parameters are not
    /// overwritten if the same key is used. The key will simply show up
    /// twice in the query string.
    /// Calling `.query(&[("foo", "a"), ("foo", "b")])` gives `"foo=a&foo=b"`.
    ///
    /// # Note
    /// This method does not support serializing a single key-value
    /// pair. Instead of using `.query(("key", "val"))`, use a sequence, such
    /// as `.query(&[("key", "val")])`. It's also possible to serialize structs
    /// and maps into a key-value pair.
    ///
    /// # Errors
    /// This method will fail if the object you provide cannot be serialized
    /// into a query string.
    #[cfg(feature = "query")]
    #[cfg_attr(docsrs, doc(cfg(feature = "query")))]
    pub fn query<T: Serialize + ?Sized>(mut self, query: &T) -> Self {
        let mut error = None;
        if let Ok(ref mut req) = self.request {
            match serde_urlencoded::to_string(query) {
                Ok(serializer) => {
                    let uri = req.uri_mut();
                    uri.append_query(serializer);
                }
                Err(err) => error = Some(Error::builder(err)),
            }
        }
        if let Some(err) = error {
            self.set_error(err);
        }
        self
    }

    /// Send a form body.
    ///
    /// Sets the body to the uri encoded serialization of the passed value,
    /// and also sets the `Content-Type: application/x-www-form-urlencoded`
    /// header.
    ///
    /// ```rust
    /// # use hpx::Error;
    /// # use std::collections::HashMap;
    /// #
    /// # async fn run() -> Result<(), Error> {
    /// let mut params = HashMap::new();
    /// params.insert("lang", "rust");
    ///
    /// let client = hpx::Client::new();
    /// let res = client
    ///     .post("http://httpbin.org")
    ///     .form(&params)
    ///     .send()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// This method fails if the passed value cannot be serialized into
    /// uri encoded format
    #[cfg(feature = "form")]
    #[cfg_attr(docsrs, doc(cfg(feature = "form")))]
    pub fn form<T: Serialize + ?Sized>(mut self, form: &T) -> Self {
        let mut error = None;
        if let Ok(ref mut req) = self.request {
            match serde_urlencoded::to_string(form) {
                Ok(body) => {
                    req.headers_mut()
                        .entry(CONTENT_TYPE)
                        .or_insert(HeaderValue::from_static(
                            "application/x-www-form-urlencoded",
                        ));
                    *req.body_mut() = Some(body.into());
                }
                Err(err) => error = Some(Error::builder(err)),
            }
        }
        if let Some(err) = error {
            self.set_error(err);
        }
        self
    }

    /// Send a JSON body.
    ///
    /// # Optional
    ///
    /// This requires the optional `json` feature enabled.
    ///
    /// # Errors
    ///
    /// Serialization can fail if `T`'s implementation of `Serialize` decides to
    /// fail, or if `T` contains a map with non-string keys.
    #[cfg(feature = "json")]
    #[cfg_attr(docsrs, doc(cfg(feature = "json")))]
    pub fn json<T: Serialize + ?Sized>(mut self, json: &T) -> Self {
        let mut error = None;
        if let Ok(ref mut req) = self.request {
            match serde_json::to_vec(json) {
                Ok(body) => {
                    req.headers_mut()
                        .entry(CONTENT_TYPE)
                        .or_insert(HeaderValue::from_static("application/json"));
                    *req.body_mut() = Some(body.into());
                }
                Err(err) => error = Some(Error::builder(err)),
            }
        }
        if let Some(err) = error {
            self.set_error(err);
        }

        self
    }

    /// Set HTTP version
    pub fn version(mut self, version: Version) -> Self {
        if let Ok(ref mut req) = self.request {
            req.version_mut().replace(version);
        }
        self
    }

    /// Set the redirect policy for this request.
    pub fn redirect(mut self, policy: redirect::Policy) -> Self {
        if let Ok(ref mut req) = self.request {
            req.config_mut::<redirect::Policy>().replace(policy);
        }
        self
    }

    /// Set the persistent cookie store for the request.
    #[cfg(feature = "cookies")]
    #[cfg_attr(docsrs, doc(cfg(feature = "cookies")))]
    pub fn cookie_provider<C>(mut self, cookie_store: C) -> Self
    where
        C: IntoCookieStore,
    {
        if let Ok(ref mut req) = self.request {
            req.config_mut::<Arc<dyn CookieStore>>()
                .replace(cookie_store.into_cookie_store());
        }
        self
    }

    /// Sets if this request will announce that it accepts gzip encoding.
    #[cfg(feature = "gzip")]
    #[cfg_attr(docsrs, doc(cfg(feature = "gzip")))]
    pub fn gzip(mut self, gzip: bool) -> Self {
        if let Ok(ref mut req) = self.request {
            req.config_mut::<AcceptEncoding>()
                .get_or_insert_default()
                .gzip = gzip;
        }
        self
    }

    /// Sets if this request will announce that it accepts brotli encoding.
    #[cfg(feature = "brotli")]
    #[cfg_attr(docsrs, doc(cfg(feature = "brotli")))]
    pub fn brotli(mut self, brotli: bool) -> Self {
        if let Ok(ref mut req) = self.request {
            req.config_mut::<AcceptEncoding>()
                .get_or_insert_default()
                .brotli = brotli;
        }
        self
    }

    /// Sets if this request will announce that it accepts deflate encoding.
    #[cfg(feature = "deflate")]
    #[cfg_attr(docsrs, doc(cfg(feature = "deflate")))]
    pub fn deflate(mut self, deflate: bool) -> Self {
        if let Ok(ref mut req) = self.request {
            req.config_mut::<AcceptEncoding>()
                .get_or_insert_default()
                .deflate = deflate;
        }
        self
    }

    /// Sets if this request will announce that it accepts zstd encoding.
    #[cfg(feature = "zstd")]
    #[cfg_attr(docsrs, doc(cfg(feature = "zstd")))]
    pub fn zstd(mut self, zstd: bool) -> Self {
        if let Ok(ref mut req) = self.request {
            req.config_mut::<AcceptEncoding>()
                .get_or_insert_default()
                .zstd = zstd;
        }
        self
    }

    /// Set the proxy for this request.
    ///
    /// The given rule replaces the client-level proxy configuration for this
    /// request only: when the rule does not match the request URI, the
    /// request is sent directly instead of falling back to a client-level
    /// proxy.
    ///
    /// # Example
    /// ```no_run
    /// # use hpx::Error;
    /// #
    /// # async fn run() -> Result<(), Error> {
    /// use hpx::{Client, Proxy};
    ///
    /// let proxy = Proxy::http("http://proxy:8080").unwrap();
    /// let client = Client::new();
    /// let response = client.get("http://example.com").proxy(proxy).send().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn proxy(mut self, proxy: Proxy) -> Self {
        if let Ok(ref mut req) = self.request {
            req.config_mut::<RequestOptions>()
                .get_or_insert_default()
                .proxy_mut()
                .clone_from(&ProxySelection::Rule(Arc::new(proxy.into_matcher())));
        }
        self
    }

    /// Bypass every configured proxy for this request.
    ///
    /// The request is sent directly, even when the client was configured with
    /// proxies (including the system proxy). This is the escape hatch for
    /// reaching an internal endpoint that must not go through the proxy.
    ///
    /// # Example
    /// ```no_run
    /// # use hpx::Error;
    /// #
    /// # async fn run() -> Result<(), Error> {
    /// use hpx::Client;
    ///
    /// let client = Client::builder()
    ///     .proxy(hpx::Proxy::all("http://proxy:8080").unwrap())
    ///     .build()
    ///     .unwrap();
    ///
    /// let response = client
    ///     .get("http://internal.example")
    ///     .no_proxy()
    ///     .send()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn no_proxy(mut self) -> Self {
        if let Ok(ref mut req) = self.request {
            req.config_mut::<RequestOptions>()
                .get_or_insert_default()
                .proxy_mut()
                .clone_from(&ProxySelection::Direct);
        }
        self
    }

    /// Set the local address for this request.
    pub fn local_address<V>(mut self, local_address: V) -> Self
    where
        V: Into<Option<IpAddr>>,
    {
        if let Ok(ref mut req) = self.request {
            req.config_mut::<RequestOptions>()
                .get_or_insert_default()
                .tcp_connect_opts_mut()
                .set_local_address(local_address.into());
        }
        self
    }

    /// Set the local addresses for this request.
    pub fn local_addresses<V4, V6>(mut self, ipv4: V4, ipv6: V6) -> Self
    where
        V4: Into<Option<Ipv4Addr>>,
        V6: Into<Option<Ipv6Addr>>,
    {
        if let Ok(ref mut req) = self.request {
            req.config_mut::<RequestOptions>()
                .get_or_insert_default()
                .tcp_connect_opts_mut()
                .set_local_addresses(ipv4, ipv6);
        }
        self
    }

    /// Set the interface for this request.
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
    pub fn interface<I>(mut self, interface: I) -> Self
    where
        I: Into<std::borrow::Cow<'static, str>>,
    {
        if let Ok(ref mut req) = self.request {
            req.config_mut::<RequestOptions>()
                .get_or_insert_default()
                .tcp_connect_opts_mut()
                .set_interface(interface);
        }
        self
    }

    /// Set the emulation for this request.
    pub fn emulation<P>(mut self, factory: P) -> Self
    where
        P: EmulationFactory,
    {
        if let Ok(ref mut req) = self.request {
            let emulation = factory.emulation();
            let (transport_opts, default_headers, orig_headers) = emulation.into_parts();
            req.config_mut::<RequestOptions>()
                .get_or_insert_default()
                .transport_opts_mut()
                .apply_transport_options(transport_opts);
            self = self.headers(default_headers).orig_headers(orig_headers);
        }

        self
    }

    /// Build a `Request`, which can be inspected, modified and executed with
    /// [`Client::execute()`].
    pub fn build(self) -> crate::Result<Request> {
        self.request
    }

    /// Build a `Request`, which can be inspected, modified and executed with
    /// [`Client::execute()`].
    ///
    /// This is similar to [`RequestBuilder::build()`], but also returns the
    /// embedded [`Client`].
    pub fn build_split(self) -> (Client, crate::Result<Request>) {
        (self.client, self.request)
    }

    /// Constructs the Request and sends it to the target URI, returning a
    /// future Response.
    ///
    /// # Errors
    ///
    /// This method fails if there was an error while sending request,
    /// redirect loop was detected or redirect limit was exhausted.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use hpx::Error;
    /// #
    /// # async fn run() -> Result<(), Error> {
    /// let response = hpx::Client::new().get("https://hyper.rs").send().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn send(self) -> impl Future<Output = crate::Result<Response>> {
        match self.request {
            Ok(req) => self.client.execute(req),
            Err(err) => Pending::error(err),
        }
    }

    /// Attempt to clone the RequestBuilder.
    ///
    /// `None` is returned if the RequestBuilder can not be cloned,
    /// i.e. if the request body is a stream.
    ///
    /// # Examples
    ///
    /// ```
    /// # use hpx::Error;
    /// #
    /// # fn run() -> Result<(), Error> {
    /// let client = hpx::Client::new();
    /// let builder = client.post("http://httpbin.org/post").body("from a &str!");
    /// let clone = builder.try_clone();
    /// assert!(clone.is_some());
    /// # Ok(())
    /// # }
    /// ```
    pub fn try_clone(&self) -> Option<Self> {
        self.request
            .as_ref()
            .ok()
            .and_then(|req| req.try_clone())
            .map(|req| Self {
                client: self.client.clone(),
                request: Ok(req),
            })
    }
}

/// Check the request URI for a "username:password" type authority, and if
/// found, remove it from the URI and return it.
fn extract_authority(uri: &mut Uri) -> Option<(String, Option<String>)> {
    use percent_encoding::percent_decode;

    let (username, password) = uri.userinfo();

    let username: String = percent_decode(username?.as_bytes())
        .decode_utf8()
        .ok()?
        .into();
    let password = password.and_then(|pass| {
        percent_decode(pass.as_bytes())
            .decode_utf8()
            .ok()
            .map(String::from)
    });

    if !username.is_empty() || password.is_some() {
        uri.set_userinfo("", None);
        return Some((username, password));
    }

    None
}

impl<T: Into<Body>> From<HttpRequest<T>> for Request {
    #[inline]
    fn from(req: HttpRequest<T>) -> Self {
        let version = req.version();
        let mut request = Self(req.map(Into::into).map(Some));
        if version != Version::HTTP_11 {
            *request.version_mut() = Some(version);
        }
        request
    }
}

impl From<Request> for HttpRequest<Body> {
    #[inline]
    fn from(req: Request) -> Self {
        let version = req.version();
        let mut request = req.0.map(|body| body.unwrap_or_else(Body::empty));
        if let Some(version) = version {
            *request.version_mut() = version;
        }
        request
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};

    use super::Request;

    #[tokio::test]
    async fn request_from_http_preserves_parts_and_streams_body() {
        let mut req = http::Request::builder()
            .method(http::Method::POST)
            .uri("https://example.com/upload?part=1")
            .header("x-test", "value")
            .body(Full::new(Bytes::from_static(b"payload")))
            .unwrap();
        req.extensions_mut().insert(42usize);

        let request = Request::from_http(req);

        assert_eq!(request.method(), http::Method::POST);
        assert_eq!(
            request.uri().to_string(),
            "https://example.com/upload?part=1"
        );
        assert_eq!(request.headers()["x-test"], "value");
        assert_eq!(request.extensions().get::<usize>(), Some(&42));

        let http_request: http::Request<crate::Body> = request.into();
        let bytes = http_request.into_body().collect().await.unwrap().to_bytes();

        assert_eq!(bytes, Bytes::from_static(b"payload"));
    }

    #[cfg(feature = "query")]
    #[test]
    fn query_appends_to_existing_query() {
        let client = crate::Client::builder().build().unwrap();

        let request = client
            .get("https://api.example/x?api_key=K")
            .query(&[("page", 2)])
            .query(&[("sort", "asc")])
            .build()
            .unwrap();

        assert_eq!(
            request.uri().to_string(),
            "https://api.example/x?api_key=K&page=2&sort=asc"
        );
    }
    #[test]
    fn request_builder_setters_apply() {
        use std::{net::IpAddr, time::Duration};

        let client = crate::Client::builder().no_proxy().build().expect("client");
        let mut builder = client
            .request(http::Method::POST, "https://example.com/path")
            .header("x-one", "1")
            .headers({
                let mut headers = http::HeaderMap::new();
                headers.insert("x-two", http::HeaderValue::from_static("2"));
                headers
            })
            .orig_headers(crate::header::OrigHeaderMap::new())
            .default_headers(false)
            .basic_auth("user", Some("pass"))
            .bearer_auth("token")
            .auth("auth-token")
            .timeout(Duration::from_secs(5))
            .read_timeout(Duration::from_secs(4))
            .timeout_global(Some(Duration::from_secs(3)))
            .timeout_per_call(Some(Duration::from_secs(2)))
            .timeout_resolve(Some(Duration::from_secs(1)))
            .timeout_connect(Some(Duration::from_secs(1)))
            .timeout_send_request(Some(Duration::from_secs(1)))
            .timeout_await_100(Some(Duration::from_secs(1)))
            .timeout_send_body(Some(Duration::from_secs(1)))
            .timeout_recv_response(Some(Duration::from_secs(1)))
            .timeout_recv_body(Some(Duration::from_secs(1)))
            .body("payload")
            .version(http::Version::HTTP_11)
            .redirect(crate::redirect::Policy::limited(1))
            .proxy(crate::Proxy::all("http://127.0.0.1:8080").expect("proxy"))
            .local_address(Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)))
            .local_addresses(
                Some(std::net::Ipv4Addr::LOCALHOST),
                Some(std::net::Ipv6Addr::LOCALHOST),
            )
            .emulation(crate::BrowserProfile::Chrome);

        #[cfg(feature = "cookies")]
        {
            builder = builder.cookie_provider(std::sync::Arc::new(crate::cookie::Jar::default()));
        }
        #[cfg(feature = "gzip")]
        {
            builder = builder.gzip(true);
        }
        #[cfg(feature = "brotli")]
        {
            builder = builder.brotli(true);
        }
        #[cfg(feature = "deflate")]
        {
            builder = builder.deflate(true);
        }
        #[cfg(feature = "zstd")]
        {
            builder = builder.zstd(true);
        }
        #[cfg(all(target_os = "macos", feature = "http1"))]
        {
            builder = builder.interface("lo0");
        }
        builder = builder.no_proxy();

        let cloned = builder.try_clone().expect("clone builder");
        let _ = cloned.build().expect("cloned build");
        let request = builder.build().expect("request");
        assert_eq!(request.method(), http::Method::POST);
        assert_eq!(request.version(), Some(http::Version::HTTP_11));
        assert!(request.headers().contains_key("authorization"));
        assert!(request.try_clone().is_some());
        let cloned_request = request.try_clone().expect("clone request");
        assert_eq!(cloned_request.uri(), request.uri());
    }

    #[test]
    fn request_builder_split_and_mutators() {
        let client = crate::Client::builder().no_proxy().build().expect("client");
        let builder = client
            .get("https://example.com/")
            .header("x-a", "1")
            .body("body");
        let (client, request) = builder.build_split();
        let request = request.expect("split request");
        assert!(request.body().is_some());
        let _ = client;

        let mut request = Request::new(
            http::Method::GET,
            "https://example.com/".parse().expect("uri"),
        );
        assert_eq!(request.method(), http::Method::GET);
        *request.method_mut() = http::Method::PUT;
        assert_eq!(request.method(), http::Method::PUT);
        *request.uri_mut() = "https://example.com/next".parse().expect("uri");
        assert_eq!(request.uri().path(), "/next");
        request
            .headers_mut()
            .insert("x-mut", http::HeaderValue::from_static("v"));
        assert_eq!(request.headers()["x-mut"], "v");
        *request.version_mut() = Some(http::Version::HTTP_2);
        assert_eq!(request.version(), Some(http::Version::HTTP_2));
        *request.body_mut() = Some(crate::Body::from("new body"));
        assert!(request.body().is_some());
    }

    #[cfg(feature = "json")]
    #[test]
    fn json_form_and_query_bodies() {
        #[derive(serde::Serialize)]
        struct Payload<'a> {
            name: &'a str,
        }

        let client = crate::Client::builder().no_proxy().build().expect("client");
        let request = client
            .post("https://example.com/json")
            .json(&Payload { name: "n" })
            .build()
            .expect("json");
        assert_eq!(
            request
                .headers()
                .get(http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );

        #[cfg(feature = "form")]
        {
            let request = client
                .post("https://example.com/form")
                .form(&[("a", "1"), ("b", "2")])
                .build()
                .expect("form");
            assert_eq!(
                request
                    .headers()
                    .get(http::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok()),
                Some("application/x-www-form-urlencoded")
            );
        }

        #[cfg(feature = "query")]
        {
            let request = client
                .get("https://example.com/query")
                .query(&[("a", "1")])
                .build()
                .expect("query");
            assert_eq!(request.uri().query(), Some("a=1"));
        }
    }

    #[cfg(feature = "multipart")]
    #[test]
    fn multipart_body_builds() {
        let client = crate::Client::builder().no_proxy().build().expect("client");
        let form = crate::multipart::Form::new().text("field", "value");
        let request = client
            .post("https://example.com/upload")
            .multipart(form)
            .build()
            .expect("multipart");
        assert!(
            request
                .headers()
                .get(http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|value| value.starts_with("multipart/form-data"))
        );
    }
}
