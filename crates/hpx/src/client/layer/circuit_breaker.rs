//! Circuit breaker middleware for Tower services.
//!
//! Implements the circuit breaker pattern to prevent cascading failures when
//! a downstream service is unhealthy. When failures exceed a threshold, the
//! circuit "opens" and fast-fails all requests until a recovery timeout.
//!
//! # States
//!
//! - **Closed**: Normal operation. Failures are counted.
//! - **Open**: All requests fail fast. After `recovery_timeout`, transitions to Half-Open.
//! - **Half-Open**: A limited number of probe requests are allowed through.
//!   If they succeed, the circuit closes. If they fail, it opens again.

use std::{
    fmt,
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use http::{Request, Response};
use parking_lot::Mutex;
use tower::{Layer, Service};

use crate::Body;

/// State of the circuit breaker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitState {
    /// Normal operation. Requests pass through.
    Closed,
    /// Circuit is open. All requests fail fast.
    Open,
    /// Probing state. Limited requests allowed.
    HalfOpen,
}

/// Configuration for the circuit breaker.
#[derive(Clone, Debug)]
pub struct CircuitBreakerConfig {
    /// Number of consecutive failures before opening the circuit.
    pub failure_threshold: u32,
    /// How long to wait before transitioning from Open to Half-Open.
    pub recovery_timeout: Duration,
    /// Number of probe requests allowed in Half-Open state.
    pub half_open_max_probes: u32,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self::new(5)
    }
}

impl CircuitBreakerConfig {
    /// Create a new config with the given failure threshold.
    pub const fn new(failure_threshold: u32) -> Self {
        Self {
            failure_threshold,
            recovery_timeout: Duration::from_secs(30),
            half_open_max_probes: 1,
        }
    }

    /// Set the recovery timeout.
    pub const fn recovery_timeout(mut self, timeout: Duration) -> Self {
        self.recovery_timeout = timeout;
        self
    }

    /// Set the number of probe requests in half-open state.
    pub const fn half_open_max_probes(mut self, probes: u32) -> Self {
        self.half_open_max_probes = probes;
        self
    }
}

/// Internal state of the circuit breaker.
#[derive(Debug)]
struct CircuitBreakerState {
    state: CircuitState,
    failure_count: u32,
    success_count: u32,
    last_failure_time: Option<Instant>,
}

impl CircuitBreakerState {
    const fn new() -> Self {
        Self {
            state: CircuitState::Closed,
            failure_count: 0,
            success_count: 0,
            last_failure_time: None,
        }
    }

    fn should_allow_request(&mut self, config: &CircuitBreakerConfig) -> bool {
        match self.state {
            CircuitState::Closed => true,
            CircuitState::Open => {
                // Check if recovery timeout has elapsed
                if let Some(last_failure) = self.last_failure_time {
                    if last_failure.elapsed() >= config.recovery_timeout {
                        self.state = CircuitState::HalfOpen;
                        self.success_count = 0;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
            CircuitState::HalfOpen => self.success_count < config.half_open_max_probes,
        }
    }

    const fn record_success(&mut self, config: &CircuitBreakerConfig) {
        match self.state {
            CircuitState::Closed => {
                self.failure_count = 0;
            }
            CircuitState::HalfOpen => {
                self.success_count += 1;
                if self.success_count >= config.half_open_max_probes {
                    self.state = CircuitState::Closed;
                    self.failure_count = 0;
                }
            }
            CircuitState::Open => {}
        }
    }

    fn record_failure(&mut self, config: &CircuitBreakerConfig) {
        self.last_failure_time = Some(Instant::now());
        match self.state {
            CircuitState::Closed => {
                self.failure_count += 1;
                if self.failure_count >= config.failure_threshold {
                    self.state = CircuitState::Open;
                }
            }
            CircuitState::HalfOpen => {
                self.state = CircuitState::Open;
            }
            CircuitState::Open => {}
        }
    }
}

/// Layer that adds circuit breaker functionality to a service.
#[derive(Clone, Debug)]
pub struct CircuitBreakerLayer {
    config: CircuitBreakerConfig,
}

impl CircuitBreakerLayer {
    /// Create a new circuit breaker layer with the given config.
    pub const fn new(config: CircuitBreakerConfig) -> Self {
        Self { config }
    }
}

impl<S> Layer<S> for CircuitBreakerLayer {
    type Service = CircuitBreakerService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        CircuitBreakerService {
            inner,
            // Share config via Arc so per-request `call` only bumps a refcount
            // instead of cloning the whole struct on the hot path.
            config: Arc::new(self.config.clone()),
            state: Arc::new(Mutex::new(CircuitBreakerState::new())),
        }
    }
}

/// Error returned when the circuit is open.
#[derive(Debug)]
pub struct CircuitOpenError {
    /// How long until the circuit might transition to half-open.
    pub retry_after: Duration,
}

impl std::fmt::Display for CircuitOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "circuit breaker is open, retry after {:?}",
            self.retry_after
        )
    }
}

impl std::error::Error for CircuitOpenError {}

/// Tower service with circuit breaker functionality.
#[derive(Clone)]
pub struct CircuitBreakerService<S> {
    inner: S,
    // Shared via Arc: the hot path clones only the pointer, and state
    // transitions still take the Mutex only when recording results.
    config: Arc<CircuitBreakerConfig>,
    state: Arc<Mutex<CircuitBreakerState>>,
}

impl<S: fmt::Debug> fmt::Debug for CircuitBreakerService<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CircuitBreakerService")
            .field("inner", &self.inner)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

type BoxFut<T> = Pin<Box<dyn Future<Output = T> + Send>>;

impl<S, ResBody> Service<Request<Body>> for CircuitBreakerService<S>
where
    S: Service<Request<Body>, Response = Response<ResBody>> + Clone + Send + 'static,
    S::Error: Into<crate::error::BoxError> + Send,
    S::Future: Send + 'static,
    ResBody: Send + 'static,
{
    type Response = Response<ResBody>;
    type Error = crate::error::BoxError;
    type Future = BoxFut<Result<Response<ResBody>, crate::error::BoxError>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        // Fast path: single short lock to check/admit the request. State
        // transitions only happen under this lock; per-request work after
        // admission uses the shared Arc config without further locking.
        {
            let mut state = self.state.lock();
            if !state.should_allow_request(&self.config) {
                let retry_after = self.config.recovery_timeout;
                trace!(
                    "Circuit breaker is open for {} {}, failing fast (retry after {:?})",
                    req.method(),
                    req.uri(),
                    retry_after
                );
                // Boxed future is required by the tower `Service::Future`
                // associated type; the fallback path must box as well.
                return Box::pin(async move { Err(CircuitOpenError { retry_after }.into()) });
            }
        }

        trace!("Circuit breaker request: {} {}", req.method(), req.uri());

        let mut inner = self.inner.clone();
        let state = self.state.clone();
        // Cheap Arc bump (was a full `CircuitBreakerConfig` clone).
        let config = Arc::clone(&self.config);

        Box::pin(async move {
            let result = inner.call(req).await;
            match &result {
                Ok(response) => {
                    let status = response.status();
                    if status.is_server_error() {
                        trace!("Circuit breaker recording server error: {}", status);
                        state.lock().record_failure(&config);
                    } else {
                        state.lock().record_success(&config);
                    }
                }
                Err(_) => {
                    state.lock().record_failure(&config);
                }
            }
            result.map_err(Into::into)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_circuit_breaker_config_defaults() {
        let config = CircuitBreakerConfig::new(3);
        assert_eq!(config.failure_threshold, 3);
        assert_eq!(config.recovery_timeout, Duration::from_secs(30));
        assert_eq!(config.half_open_max_probes, 1);
    }

    #[test]
    fn test_circuit_breaker_state_closed() {
        let config = CircuitBreakerConfig::new(3);
        let mut state = CircuitBreakerState::new();

        assert!(state.should_allow_request(&config));
        assert_eq!(state.state, CircuitState::Closed);

        state.record_failure(&config);
        assert_eq!(state.state, CircuitState::Closed);
        assert_eq!(state.failure_count, 1);

        state.record_failure(&config);
        assert_eq!(state.failure_count, 2);

        state.record_failure(&config);
        assert_eq!(state.state, CircuitState::Open);
    }

    #[test]
    fn test_circuit_breaker_state_success_resets() {
        let config = CircuitBreakerConfig::new(3);
        let mut state = CircuitBreakerState::new();

        state.record_failure(&config);
        state.record_failure(&config);
        assert_eq!(state.failure_count, 2);

        state.record_success(&config);
        assert_eq!(state.failure_count, 0);
        assert_eq!(state.state, CircuitState::Closed);
    }

    #[test]
    fn test_circuit_breaker_open_blocks_requests() {
        let config = CircuitBreakerConfig::new(2);
        let mut state = CircuitBreakerState::new();

        state.record_failure(&config);
        state.record_failure(&config);
        assert_eq!(state.state, CircuitState::Open);
        assert!(!state.should_allow_request(&config));
    }
    #[test]
    fn config_builder_and_half_open_transitions() {
        let config = CircuitBreakerConfig::default()
            .recovery_timeout(Duration::from_millis(1))
            .half_open_max_probes(2);
        assert_eq!(config.failure_threshold, 5);
        assert_eq!(config.recovery_timeout, Duration::from_millis(1));
        assert_eq!(config.half_open_max_probes, 2);

        let mut state = CircuitBreakerState::new();
        state.record_failure(&config);
        state.record_failure(&config);
        state.record_failure(&config);
        state.record_failure(&config);
        state.record_failure(&config);
        assert_eq!(state.state, CircuitState::Open);
        assert!(!state.should_allow_request(&config));

        std::thread::sleep(Duration::from_millis(5));
        assert!(state.should_allow_request(&config));
        assert_eq!(state.state, CircuitState::HalfOpen);
        assert!(state.should_allow_request(&config));
        state.record_success(&config);
        assert_eq!(state.state, CircuitState::HalfOpen);
        state.record_success(&config);
        assert_eq!(state.state, CircuitState::Closed);
        assert_eq!(state.failure_count, 0);

        // A failure in half-open immediately reopens the circuit.
        state.state = CircuitState::HalfOpen;
        state.record_failure(&config);
        assert_eq!(state.state, CircuitState::Open);
    }

    #[derive(Clone, Debug)]
    struct StatusService {
        status: http::StatusCode,
    }

    impl Service<Request<Body>> for StatusService {
        type Response = Response<Body>;
        type Error = crate::error::BoxError;
        type Future = BoxFut<Result<Response<Body>, crate::error::BoxError>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _req: Request<Body>) -> Self::Future {
            let status = self.status;
            Box::pin(async move { Ok(Response::builder().status(status).body(Body::empty())?) })
        }
    }

    #[tokio::test]
    async fn service_opens_after_server_errors_and_fails_fast() {
        let config = CircuitBreakerConfig::new(2).recovery_timeout(Duration::from_secs(30));
        let layer = CircuitBreakerLayer::new(config);
        let mut service = layer.layer(StatusService {
            status: http::StatusCode::INTERNAL_SERVER_ERROR,
        });
        assert!(format!("{service:?}").contains("CircuitBreakerService"));
        for _ in 0..2 {
            let response = service
                .call(Request::new(Body::empty()))
                .await
                .expect("response");
            assert_eq!(response.status(), http::StatusCode::INTERNAL_SERVER_ERROR);
        }
        let error = service
            .call(Request::new(Body::empty()))
            .await
            .expect_err("circuit open");
        let open = error
            .downcast::<CircuitOpenError>()
            .expect("CircuitOpenError");
        assert_eq!(open.retry_after, Duration::from_secs(30));
        assert!(open.to_string().contains("circuit breaker is open"));
        assert!(std::error::Error::source(&open).is_none());
    }

    #[tokio::test]
    async fn service_success_resets_failures() {
        let config = CircuitBreakerConfig::new(2);
        let layer = CircuitBreakerLayer::new(config);
        let mut failing = layer.layer(StatusService {
            status: http::StatusCode::BAD_GATEWAY,
        });
        let _ = failing.call(Request::new(Body::empty())).await;
        let mut success = failing.clone();
        success.inner = StatusService {
            status: http::StatusCode::OK,
        };
        let _ = success.call(Request::new(Body::empty())).await;
        let response = success
            .call(Request::new(Body::empty()))
            .await
            .expect("still closed");
        assert_eq!(response.status(), http::StatusCode::OK);
    }
}
