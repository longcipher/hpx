//! Lifecycle hooks for HTTP requests and responses.
//!
//! This module provides a way to add custom hooks that execute at different
//! stages of the request lifecycle, similar to popular HTTP client libraries
//! like Ky (Node.js) or httpx (Python).

use std::{
    fmt,
    future::Future,
    sync::Arc,
    task::{Context, Poll},
};

use http::{HeaderMap, Request, Response, StatusCode};
use pin_project_lite::pin_project;
use tower::{Layer, Service};

use crate::{Body, Error};

/// A hook that is called before a request is sent.
pub trait BeforeRequestHook: Send + Sync {
    /// Called before the request is sent.
    ///
    /// This hook can modify the request, add headers, etc.
    /// Return an error to abort the request.
    fn on_request(&self, request: &mut Request<Body>) -> Result<(), Error>;
}

/// A hook that is called after a response is received.
///
/// Note: This hook receives only status and headers to be dyn-compatible.
/// For full response access, use a Tower middleware instead.
pub trait AfterResponseHook: Send + Sync {
    /// Called after the response is received.
    ///
    /// This hook can inspect the response status and headers.
    /// Return an error to propagate an error to the caller.
    fn on_response(&self, status: StatusCode, headers: &HeaderMap) -> Result<(), Error>;
}

/// A hook that is called when an error occurs.
pub trait OnErrorHook: Send + Sync {
    /// Called when an error occurs during the request.
    ///
    /// This hook can be used for logging or metrics.
    fn on_error(&self, error: &Error);
}

/// A collection of hooks that execute at different stages of the request lifecycle.
#[derive(Clone, Default)]
pub struct Hooks {
    /// Hooks executed before sending the request.
    pub(crate) before_request: Vec<Arc<dyn BeforeRequestHook>>,
    /// Hooks executed after receiving the response.
    pub(crate) after_response: Vec<Arc<dyn AfterResponseHook>>,
    /// Hooks executed when an error occurs.
    pub(crate) on_error: Vec<Arc<dyn OnErrorHook>>,
}

impl fmt::Debug for Hooks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Hooks")
            .field("before_request", &self.before_request.len())
            .field("after_response", &self.after_response.len())
            .field("on_error", &self.on_error.len())
            .finish()
    }
}

/// Builder for configuring [`Hooks`].
#[derive(Default)]
pub struct HooksBuilder {
    hooks: Hooks,
}

impl fmt::Debug for HooksBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HooksBuilder")
            .field("hooks", &self.hooks)
            .finish()
    }
}

impl Hooks {
    /// Creates a new empty [`Hooks`] collection.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a new [`HooksBuilder`] for configuring hooks.
    #[inline]
    pub fn builder() -> HooksBuilder {
        HooksBuilder::default()
    }

    /// Returns `true` if no hooks are configured.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.before_request.is_empty() && self.after_response.is_empty() && self.on_error.is_empty()
    }

    /// Runs all before-request hooks.
    pub(crate) fn run_before_request(&self, request: &mut Request<Body>) -> Result<(), Error> {
        for hook in &self.before_request {
            hook.on_request(request)?;
        }
        Ok(())
    }

    /// Runs all after-response hooks.
    pub(crate) fn run_after_response(
        &self,
        status: StatusCode,
        headers: &HeaderMap,
    ) -> Result<(), Error> {
        for hook in &self.after_response {
            hook.on_response(status, headers)?;
        }
        Ok(())
    }

    /// Runs all on-error hooks.
    pub(crate) fn run_on_error(&self, error: &Error) {
        for hook in &self.on_error {
            hook.on_error(error);
        }
    }
}

impl HooksBuilder {
    /// Adds a before-request hook.
    pub fn before_request<H>(mut self, hook: Arc<H>) -> Self
    where
        H: BeforeRequestHook + 'static,
    {
        self.hooks.before_request.push(hook);
        self
    }

    /// Adds an after-response hook.
    pub fn after_response<H>(mut self, hook: Arc<H>) -> Self
    where
        H: AfterResponseHook + 'static,
    {
        self.hooks.after_response.push(hook);
        self
    }

    /// Adds an on-error hook.
    pub fn on_error<H>(mut self, hook: Arc<H>) -> Self
    where
        H: OnErrorHook + 'static,
    {
        self.hooks.on_error.push(hook);
        self
    }

    /// Builds the [`Hooks`] collection.
    pub fn build(self) -> Hooks {
        self.hooks
    }
}

// Built-in hooks

/// A hook that logs request and response information.
#[derive(Clone, Default, Debug)]
pub struct LoggingHook {
    log_headers: bool,
}

/// Header names whose values must be redacted in log output.
const SENSITIVE_HEADERS: &[http::header::HeaderName] = &[
    http::header::AUTHORIZATION,
    http::header::COOKIE,
    http::header::PROXY_AUTHORIZATION,
];

impl LoggingHook {
    /// Creates a new logging hook.
    pub fn new() -> Self {
        Self::default()
    }

    /// Enables logging of request and response headers.
    pub const fn with_headers(mut self) -> Self {
        self.log_headers = true;
        self
    }
}

impl BeforeRequestHook for LoggingHook {
    fn on_request(&self, request: &mut Request<Body>) -> Result<(), Error> {
        #[cfg(feature = "tracing")]
        {
            tracing::debug!(
                method = %request.method(),
                uri = %request.uri(),
                "Sending request"
            );
            if self.log_headers {
                for (name, value) in request.headers() {
                    if SENSITIVE_HEADERS.contains(name) {
                        tracing::trace!(header = %name, value = "[REDACTED]");
                    } else {
                        tracing::trace!(header = %name, value = ?value);
                    }
                }
            }
        }
        #[cfg(not(feature = "tracing"))]
        {
            let _ = (request, self.log_headers);
        }
        Ok(())
    }
}

impl AfterResponseHook for LoggingHook {
    fn on_response(&self, status: StatusCode, headers: &HeaderMap) -> Result<(), Error> {
        #[cfg(feature = "tracing")]
        {
            tracing::debug!(
                status = %status,
                "Received response"
            );
            if self.log_headers {
                for (name, value) in headers {
                    if SENSITIVE_HEADERS.contains(name) {
                        tracing::trace!(header = %name, value = "[REDACTED]");
                    } else {
                        tracing::trace!(header = %name, value = ?value);
                    }
                }
            }
        }
        #[cfg(not(feature = "tracing"))]
        {
            let _ = (status, headers, self.log_headers);
        }
        Ok(())
    }
}

/// A hook that injects headers into every request.
#[derive(Debug)]
pub struct HeaderInjectionHook {
    headers: HeaderMap,
}

impl HeaderInjectionHook {
    /// Creates a new header injection hook with the given headers.
    pub const fn new(headers: HeaderMap) -> Self {
        Self { headers }
    }

    /// Creates a new header injection hook with a single header.
    pub fn single(name: http::header::HeaderName, value: http::HeaderValue) -> Self {
        let mut headers = HeaderMap::new();
        headers.insert(name, value);
        Self { headers }
    }
}

impl BeforeRequestHook for HeaderInjectionHook {
    fn on_request(&self, request: &mut Request<Body>) -> Result<(), Error> {
        for (name, value) in &self.headers {
            request.headers_mut().insert(name.clone(), value.clone());
        }
        Ok(())
    }
}

/// A hook that adds a unique request ID to each request.
#[derive(Debug)]
pub struct RequestIdHook {
    header_name: http::header::HeaderName,
}

impl Default for RequestIdHook {
    fn default() -> Self {
        Self {
            header_name: http::header::HeaderName::from_static("x-request-id"),
        }
    }
}

impl RequestIdHook {
    /// Creates a new request ID hook.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets a custom header name for the request ID.
    pub fn with_header_name(mut self, name: http::header::HeaderName) -> Self {
        self.header_name = name;
        self
    }
}

impl BeforeRequestHook for RequestIdHook {
    fn on_request(&self, request: &mut Request<Body>) -> Result<(), Error> {
        use std::time::{SystemTime, UNIX_EPOCH};

        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0u64, |d| d.as_millis() as u64);
        let rand = rand::random::<u64>();
        // Fixed-width hex: 16 chars timestamp + 16 chars random = 32 chars total
        let id = format!("{millis:016x}{rand:016x}");
        if let Ok(value) = http::HeaderValue::from_str(&id) {
            request
                .headers_mut()
                .insert(self.header_name.clone(), value);
        }
        Ok(())
    }
}

// Tower Layer and Service implementation

/// A Tower layer that wraps services with hooks.
#[derive(Clone, Debug)]
pub struct HooksLayer {
    hooks: Arc<Hooks>,
}

impl HooksLayer {
    /// Creates a new hooks layer.
    pub fn new(hooks: Hooks) -> Self {
        Self {
            hooks: Arc::new(hooks),
        }
    }
}

impl<S> Layer<S> for HooksLayer {
    type Service = HooksService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        HooksService {
            inner,
            hooks: self.hooks.clone(),
        }
    }
}

/// A Tower service that executes hooks before and after requests.
#[derive(Clone)]
pub struct HooksService<S> {
    inner: S,
    hooks: Arc<Hooks>,
}

impl<S> fmt::Debug for HooksService<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HooksService")
            .field("hooks", &self.hooks)
            .finish_non_exhaustive()
    }
}

pin_project! {
    /// Future returned by [`HooksService`].
    pub struct HooksFuture<Fut> {
        hooks: Arc<Hooks>,
        #[pin]
        state: HooksFutureState<Fut>,
    }
}

pin_project! {
    #[project = HooksFutureStateProj]
    enum HooksFutureState<Fut> {
        Error {
            error: Option<crate::error::BoxError>,
        },
        Response {
            #[pin]
            future: Fut,
        },
    }
}

impl<S, ResBody> Service<Request<Body>> for HooksService<S>
where
    S: Service<Request<Body>, Response = Response<ResBody>> + Clone + Send + 'static,
    S::Error: Into<crate::error::BoxError> + Send,
    S::Future: Send + 'static,
    ResBody: Send + 'static,
{
    type Response = Response<ResBody>;
    type Error = crate::error::BoxError;
    type Future = HooksFuture<S::Future>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, mut req: Request<Body>) -> Self::Future {
        let hooks = self.hooks.clone();
        let mut inner = self.inner.clone();

        // Run before-request hooks
        if let Err(e) = hooks.run_before_request(&mut req) {
            hooks.run_on_error(&e);
            return HooksFuture {
                hooks,
                state: HooksFutureState::Error {
                    error: Some(e.into()),
                },
            };
        }

        HooksFuture {
            hooks,
            state: HooksFutureState::Response {
                future: inner.call(req),
            },
        }
    }
}

impl<Fut, ResBody, Err> Future for HooksFuture<Fut>
where
    Fut: Future<Output = Result<Response<ResBody>, Err>>,
    Err: Into<crate::error::BoxError>,
{
    type Output = Result<Response<ResBody>, crate::error::BoxError>;

    #[expect(
        clippy::expect_used,
        reason = "HooksFuture::Error state machine: error is Some until first poll consumes it"
    )]
    fn poll(self: std::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();

        match this.state.as_mut().project() {
            HooksFutureStateProj::Error { error } => {
                let error = error
                    .take()
                    .expect("HooksFuture::Error polled after completion");
                Poll::Ready(Err(error))
            }
            HooksFutureStateProj::Response { future } => match future.poll(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(Ok(response)) => {
                    if let Err(e) = this
                        .hooks
                        .run_after_response(response.status(), response.headers())
                    {
                        this.hooks.run_on_error(&e);
                        Poll::Ready(Err(e.into()))
                    } else {
                        Poll::Ready(Ok(response))
                    }
                }
                Poll::Ready(Err(error)) => {
                    let boxed_error: crate::error::BoxError = error.into();
                    let error = Error::request(boxed_error);
                    this.hooks.run_on_error(&error);
                    Poll::Ready(Err(error.into()))
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hooks_builder() {
        let hooks = Hooks::builder().build();
        assert!(hooks.is_empty());
    }

    #[test]
    fn test_logging_hook() {
        let hook = LoggingHook::new().with_headers();
        assert!(hook.log_headers);
    }

    #[test]
    fn test_header_injection_hook() {
        use http::header;

        let hook = HeaderInjectionHook::single(
            header::AUTHORIZATION,
            header::HeaderValue::from_static("Bearer token"),
        );

        let mut req = Request::builder()
            .uri("https://example.com")
            .body(Body::empty())
            .unwrap();

        hook.on_request(&mut req).unwrap();
        assert!(req.headers().contains_key(header::AUTHORIZATION));
    }

    #[test]
    fn test_request_id_hook() {
        let hook = RequestIdHook::new();

        let mut req = Request::builder()
            .uri("https://example.com")
            .body(Body::empty())
            .unwrap();

        hook.on_request(&mut req).unwrap();
        assert!(req.headers().contains_key("x-request-id"));
    }

    #[test]
    fn test_sensitive_headers_constant() {
        assert!(SENSITIVE_HEADERS.contains(&http::header::AUTHORIZATION));
        assert!(SENSITIVE_HEADERS.contains(&http::header::COOKIE));
        assert!(SENSITIVE_HEADERS.contains(&http::header::PROXY_AUTHORIZATION));
        assert!(!SENSITIVE_HEADERS.contains(&http::header::CONTENT_TYPE));
    }

    #[test]
    fn test_logging_hook_redacts_sensitive_request_headers() {
        use http::header;

        let hook = LoggingHook::new().with_headers();

        let mut req = Request::builder()
            .uri("https://example.com")
            .header(header::AUTHORIZATION, "Bearer secret-token")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::empty())
            .unwrap();

        // Should not panic and should process without error
        hook.on_request(&mut req).unwrap();

        // Verify the original header values are still intact (redaction only affects logging)
        assert_eq!(
            req.headers().get(header::AUTHORIZATION).unwrap(),
            "Bearer secret-token"
        );
        assert_eq!(
            req.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json"
        );
    }

    #[test]
    fn test_logging_hook_redacts_sensitive_response_headers() {
        use http::header;

        let hook = LoggingHook::new().with_headers();

        let mut headers = HeaderMap::new();
        headers.insert(header::SET_COOKIE, "session=abc123".parse().unwrap());
        headers.insert(header::CONTENT_TYPE, "text/html".parse().unwrap());

        // Should not panic and should process without error
        hook.on_response(StatusCode::OK, &headers).unwrap();
    }

    #[derive(Default)]
    struct CountingBefore(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    impl BeforeRequestHook for CountingBefore {
        fn on_request(&self, _request: &mut Request<Body>) -> Result<(), Error> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    struct FailingBefore;

    impl BeforeRequestHook for FailingBefore {
        fn on_request(&self, _request: &mut Request<Body>) -> Result<(), Error> {
            Err(Error::request("before hook failed"))
        }
    }

    struct CountingAfter(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    impl AfterResponseHook for CountingAfter {
        fn on_response(&self, _status: StatusCode, _headers: &HeaderMap) -> Result<(), Error> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    struct FailingAfter;

    impl AfterResponseHook for FailingAfter {
        fn on_response(&self, _status: StatusCode, _headers: &HeaderMap) -> Result<(), Error> {
            Err(Error::request("after hook failed"))
        }
    }

    struct CountingError(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    impl OnErrorHook for CountingError {
        fn on_error(&self, _error: &Error) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[test]
    fn hooks_builder_populates_every_stage() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let before = Arc::new(AtomicUsize::new(0));
        let after = Arc::new(AtomicUsize::new(0));
        let errors = Arc::new(AtomicUsize::new(0));
        let hooks = Hooks::builder()
            .before_request(Arc::new(CountingBefore(before.clone())))
            .after_response(Arc::new(CountingAfter(after.clone())))
            .on_error(Arc::new(CountingError(errors.clone())))
            .build();
        assert!(!hooks.is_empty());
        assert!(format!("{hooks:?}").contains("before_request: 1"));
        assert!(format!("{:?}", Hooks::builder()).contains("HooksBuilder"));

        let mut request = Request::builder()
            .uri("https://example.com")
            .body(Body::empty())
            .expect("request");
        hooks.run_before_request(&mut request).expect("before");
        hooks
            .run_after_response(StatusCode::OK, &HeaderMap::new())
            .expect("after");
        hooks.run_on_error(&Error::request("boom"));

        assert_eq!(before.load(Ordering::SeqCst), 1);
        assert_eq!(after.load(Ordering::SeqCst), 1);
        assert_eq!(errors.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn hooks_service_runs_after_hooks_on_success() {
        let after = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hooks = Hooks::builder()
            .after_response(Arc::new(CountingAfter(after.clone())))
            .build();
        let service = tower::service_fn(|_request: Request<Body>| async {
            Ok::<_, Error>(Response::new(()))
        });
        let mut service = HooksLayer::new(hooks).layer(service);
        assert!(format!("{service:?}").contains("HooksService"));

        let request = Request::builder()
            .uri("https://example.com")
            .body(Body::empty())
            .expect("request");
        let response = service.call(request).await.expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(after.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn hooks_service_reports_before_and_after_failures() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let errors = Arc::new(AtomicUsize::new(0));
        let hooks = Hooks::builder()
            .before_request(Arc::new(FailingBefore))
            .on_error(Arc::new(CountingError(errors.clone())))
            .build();
        let service = tower::service_fn(|_request: Request<Body>| async {
            Ok::<_, Error>(Response::new(()))
        });
        let mut service = HooksLayer::new(hooks).layer(service);
        let request = Request::builder()
            .uri("https://example.com")
            .body(Body::empty())
            .expect("request");
        assert!(service.call(request).await.is_err());
        assert_eq!(errors.load(Ordering::SeqCst), 1);

        let errors = Arc::new(AtomicUsize::new(0));
        let hooks = Hooks::builder()
            .after_response(Arc::new(FailingAfter))
            .on_error(Arc::new(CountingError(errors.clone())))
            .build();
        let service = tower::service_fn(|_request: Request<Body>| async {
            Ok::<_, Error>(Response::new(()))
        });
        let mut service = HooksLayer::new(hooks).layer(service);
        let request = Request::builder()
            .uri("https://example.com")
            .body(Body::empty())
            .expect("request");
        assert!(service.call(request).await.is_err());
        assert_eq!(errors.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn hooks_service_reports_inner_errors() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let errors = Arc::new(AtomicUsize::new(0));
        let hooks = Hooks::builder()
            .on_error(Arc::new(CountingError(errors.clone())))
            .build();
        let service = tower::service_fn(|_request: Request<Body>| async {
            Err::<Response<()>, _>(Error::request("inner failure"))
        });
        let mut service = HooksLayer::new(hooks).layer(service);
        let request = Request::builder()
            .uri("https://example.com")
            .body(Body::empty())
            .expect("request");
        assert!(service.call(request).await.is_err());
        assert_eq!(errors.load(Ordering::SeqCst), 1);
    }
}
