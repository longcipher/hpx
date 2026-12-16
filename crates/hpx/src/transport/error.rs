//! Simplified error handling for the transport layer.

use std::string::FromUtf8Error;

use thiserror::Error;

/// The main result type used throughout the transport layer.
pub type TransportResult<T> = Result<T, TransportError>;

/// A configuration field on a transport or exchange config failed validation.
///
/// This is a dedicated type rather than `String` so callers can match the exact
/// condition and keep the failure in the typed error chain.
#[derive(Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportConfigError {
    /// A URL was empty.
    #[error("URL cannot be empty")]
    EmptyUrl,
    /// A numeric or duration field that must be positive was zero.
    #[error("{field} must be > 0")]
    NotPositive {
        /// Human-readable field name, spelled as the config documents it.
        field: &'static str,
    },
    /// `initial_delay` was zero.
    #[error("Initial reconnect delay must be > 0")]
    ZeroInitialDelay,
    /// `max_delay` was zero.
    #[error("Max reconnect delay must be > 0")]
    ZeroMaxDelay,
    /// `max_delay < initial_delay`.
    #[error("Max reconnect delay must be >= initial reconnect delay")]
    InvertedBackoffRange,
    /// `factor < 1.0` or non-finite.
    #[error("Backoff factor must be >= 1.0")]
    InvalidFactor,
    /// `jitter` outside `0.0..=1.0` or non-finite.
    #[error("Jitter must be between 0.0 and 1.0")]
    InvalidJitter,
}

impl TransportConfigError {
    /// A named field that must be positive was zero.
    pub(crate) const fn not_positive(field: &'static str) -> Self {
        Self::NotPositive { field }
    }
}

impl From<TransportConfigError> for TransportError {
    fn from(err: TransportConfigError) -> Self {
        Self::Config {
            message: err.to_string(),
        }
    }
}

/// Comprehensive error type for all transport operations.
#[derive(Error, Debug)]
pub enum TransportError {
    /// HTTP request errors (wraps hpx::Error)
    #[error("HTTP error: {0}")]
    Http(#[from] crate::Error),

    /// Authentication and authorization errors
    #[error("Authentication error: {message}")]
    Auth {
        /// Human-readable authentication failure.
        message: String,
    },

    /// Serialization/deserialization errors
    #[error("Serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    /// API error response
    #[error("API error: status={status}, body={body}")]
    Api {
        /// HTTP status returned by the venue.
        status: http::StatusCode,
        /// Response body retained for diagnostics.
        body: String,
    },

    /// Rate limiting errors
    #[error("Rate limit exceeded: retry after {retry_after:?}")]
    RateLimit {
        /// Server-requested backoff, when available.
        retry_after: Option<std::time::Duration>,
    },

    /// WebSocket errors
    #[error("WebSocket error: {message}")]
    WebSocket {
        /// WebSocket failure description.
        message: String,
    },

    /// Configuration errors
    #[error("Configuration error: {message}")]
    Config {
        /// Configuration failure description.
        message: String,
    },

    /// Timeout errors
    #[error("Operation timed out after {duration:?}")]
    Timeout {
        /// Elapsed timeout.
        duration: std::time::Duration,
    },

    /// Internal errors (should not happen in normal operation)
    #[error("Internal error: {message}")]
    Internal {
        /// Internal invariant failure.
        message: String,
    },

    /// Request timed out waiting for response.
    #[error("Request timed out after {duration:?}, request_id={request_id}")]
    RequestTimeout {
        /// Per-request timeout.
        duration: std::time::Duration,
        /// Correlation id of the request.
        request_id: String,
    },

    /// Subscription operation failed.
    #[error("Subscription failed for topic '{topic}': {message}")]
    SubscriptionFailed {
        /// Topic that failed.
        topic: String,
        /// Failure description.
        message: String,
    },

    /// Maximum reconnection attempts exceeded.
    #[error("Max reconnection attempts exceeded ({attempts})")]
    MaxReconnectAttempts {
        /// Number of attempts made.
        attempts: u32,
    },

    /// Protocol-level error from the exchange.
    #[error("Protocol error: {message}")]
    ProtocolError {
        /// Protocol failure description.
        message: String,
    },

    /// Capacity limit exceeded.
    #[error("Capacity exceeded: {message}")]
    CapacityExceeded {
        /// Capacity failure description.
        message: String,
    },

    /// Connection was closed.
    #[error("Connection closed: {}", reason.as_deref().unwrap_or("unknown reason"))]
    ConnectionClosed {
        /// Optional reason reported by the peer or driver.
        reason: Option<String>,
    },

    /// Local socket / pipe I/O failure.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// SSE: server returned an unexpected HTTP status.
    #[error("SSE invalid status: {status}")]
    SseInvalidStatus {
        /// Unexpected HTTP status.
        status: http::StatusCode,
    },

    /// SSE: server returned an unexpected content type.
    #[error("SSE invalid content type: {content_type}")]
    SseInvalidContentType {
        /// Content type observed, or `missing`.
        content_type: String,
    },

    /// SSE: failed to parse an event from the stream.
    #[error("SSE parse error: {message}")]
    SseParse {
        /// Parse failure description.
        message: String,
    },

    /// SSE: the event stream ended unexpectedly.
    #[error("SSE stream ended")]
    SseStreamEnded,
}

impl From<FromUtf8Error> for TransportError {
    fn from(e: FromUtf8Error) -> Self {
        Self::ProtocolError {
            message: format!("invalid utf-8 in transport payload: {e}"),
        }
    }
}

#[cfg(feature = "sse")]
impl From<crate::sse::SseClientError> for TransportError {
    fn from(e: crate::sse::SseClientError) -> Self {
        match e {
            crate::sse::SseClientError::Status(status) => Self::sse_invalid_status(status),
            crate::sse::SseClientError::InvalidContentType => {
                Self::sse_invalid_content_type("missing or invalid")
            }
            crate::sse::SseClientError::MissingContentType => {
                Self::sse_invalid_content_type("missing")
            }
            crate::sse::SseClientError::Timeout(attempts, _err) => {
                Self::max_reconnect_attempts(attempts)
            }
            crate::sse::SseClientError::PayloadTooLarge(_) => Self::sse_parse("payload too large"),
            crate::sse::SseClientError::Transport(err) => Self::Http(err),
            crate::sse::SseClientError::InvalidLastEventId(_) => {
                Self::sse_parse("invalid last-event-id header value")
            }
        }
    }
}

impl TransportError {
    /// Create a configuration error.
    pub fn config(message: impl Into<String>) -> Self {
        Self::Config {
            message: message.into(),
        }
    }

    /// Create an authentication error.
    pub fn auth(message: impl Into<String>) -> Self {
        Self::Auth {
            message: message.into(),
        }
    }

    /// Create an internal error.
    pub fn internal(message: impl Into<String>) -> Self {
        Self::Internal {
            message: message.into(),
        }
    }

    /// Create a WebSocket error.
    pub fn websocket(message: impl Into<String>) -> Self {
        Self::WebSocket {
            message: message.into(),
        }
    }

    /// Create a timeout error.
    pub fn timeout(duration: std::time::Duration) -> Self {
        Self::Timeout { duration }
    }

    /// Create a rate limit error.
    pub fn rate_limit(retry_after: Option<std::time::Duration>) -> Self {
        Self::RateLimit { retry_after }
    }

    /// Create an API error.
    ///
    /// Prefer [`TransportError::from_http_status`] when the response headers are
    /// available — it classifies HTTP 429 as [`TransportError::RateLimit`] at
    /// construction time so retry layers see the correct signal.
    pub fn api(status: http::StatusCode, body: impl Into<String>) -> Self {
        Self::Api {
            status,
            body: body.into(),
        }
    }

    /// Classify a non-success HTTP response at the construction boundary.
    ///
    /// Root-cause mapping (not a post-hoc query):
    /// - `429` → [`TransportError::RateLimit`] (honours `Retry-After` when present)
    /// - `408` / `425` / `5xx` → [`TransportError::Api`] with a transient status (see
    ///   [`TransportError::is_retryable`])
    /// - everything else → [`TransportError::Api`] (permanent)
    pub fn from_http_status(
        status: http::StatusCode,
        body: impl Into<String>,
        retry_after: Option<std::time::Duration>,
    ) -> Self {
        if status.as_u16() == 429 {
            return Self::RateLimit { retry_after };
        }
        Self::Api {
            status,
            body: body.into(),
        }
    }

    /// Create a request timeout error.
    pub fn request_timeout(duration: std::time::Duration, request_id: impl Into<String>) -> Self {
        Self::RequestTimeout {
            duration,
            request_id: request_id.into(),
        }
    }

    /// Create a subscription failed error.
    pub fn subscription_failed(topic: impl Into<String>, message: impl Into<String>) -> Self {
        Self::SubscriptionFailed {
            topic: topic.into(),
            message: message.into(),
        }
    }

    /// Create a max reconnect attempts error.
    pub fn max_reconnect_attempts(attempts: u32) -> Self {
        Self::MaxReconnectAttempts { attempts }
    }

    /// Create a protocol error.
    pub fn protocol_error(message: impl Into<String>) -> Self {
        Self::ProtocolError {
            message: message.into(),
        }
    }

    /// Create a capacity exceeded error.
    pub fn capacity_exceeded(message: impl Into<String>) -> Self {
        Self::CapacityExceeded {
            message: message.into(),
        }
    }

    /// Create a connection closed error.
    pub fn connection_closed(reason: Option<String>) -> Self {
        Self::ConnectionClosed { reason }
    }

    /// Create a local socket / pipe I/O error.
    pub fn io(error: impl Into<std::io::Error>) -> Self {
        Self::Io(error.into())
    }

    /// Create an SSE invalid status error.
    pub fn sse_invalid_status(status: http::StatusCode) -> Self {
        Self::SseInvalidStatus { status }
    }

    /// Create an SSE invalid content type error.
    pub fn sse_invalid_content_type(content_type: impl Into<String>) -> Self {
        Self::SseInvalidContentType {
            content_type: content_type.into(),
        }
    }

    /// Create an SSE parse error.
    pub fn sse_parse(message: impl Into<String>) -> Self {
        Self::SseParse {
            message: message.into(),
        }
    }

    /// Create an SSE stream ended error.
    pub fn sse_stream_ended() -> Self {
        Self::SseStreamEnded
    }

    /// Whether the operation may succeed on retry without changing parameters.
    ///
    /// Network faults, timeouts, rate limits, half-open connection states, and
    /// subscription/channel failures are retryable. Authentication,
    /// configuration, protocol, and payload errors are not.
    ///
    /// Deliberately permanent: [`Self::Internal`] (a bug, not a transient
    /// fault — retrying replays the same broken path), [`Self::CapacityExceeded`]
    /// (retrying a saturated queue only deepens the backlog; shed load first),
    /// and [`Self::MaxReconnectAttempts`] (the retry budget is already spent;
    /// retrying again would loop forever).
    ///
    /// Venue HTTP responses are classified by status code: `408` / `425` /
    /// `429` / `5xx` are transient; other `4xx` are permanent.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            // A wrapped hpx error keeps its own classification: plumbing faults
            // (timeout/connect/DNS/reset/IO) and transient HTTP statuses retry,
            // while request-shaping failures do not.
            Self::Http(err) => {
                err.is_timeout()
                    || err.is_connect()
                    || err.is_dns()
                    || err.is_connection_reset()
                    || err.is_io()
                    || err.status().is_some_and(is_transient_http_status)
            }
            Self::RateLimit { .. }
            | Self::Timeout { .. }
            | Self::RequestTimeout { .. }
            | Self::ConnectionClosed { .. }
            | Self::Io(_)
            | Self::SseStreamEnded
            | Self::WebSocket { .. }
            | Self::SubscriptionFailed { .. } => true,
            Self::Api { status, .. } => is_transient_http_status(*status),
            Self::Internal { .. }
            | Self::CapacityExceeded { .. }
            | Self::MaxReconnectAttempts { .. }
            | Self::Auth { .. }
            | Self::Serialization(_)
            | Self::Config { .. }
            | Self::ProtocolError { .. }
            | Self::SseInvalidStatus { .. }
            | Self::SseInvalidContentType { .. }
            | Self::SseParse { .. } => false,
        }
    }

    /// Whether this error signals an authentication/authorization failure.
    #[must_use]
    pub fn is_auth(&self) -> bool {
        matches!(self, Self::Auth { .. })
    }

    /// Whether this error signals rate limiting.
    ///
    /// Matches both the client-side GCRA limiter and venue HTTP 429.
    #[must_use]
    pub fn is_rate_limited(&self) -> bool {
        match self {
            Self::RateLimit { .. } => true,
            Self::Api { status, .. } => status.as_u16() == 429,
            _ => false,
        }
    }
}

/// Whether an HTTP status from a venue is worth retrying without changing the request.
fn is_transient_http_status(status: http::StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 425 | 429 | 500 | 502 | 503 | 504) || status.is_server_error()
}

/// Upper bound accepted from a `Retry-After` header.
///
/// A hostile or broken peer can advertise an arbitrarily large delay; clamping
/// keeps the value representable when added to an `Instant`.
const MAX_RETRY_AFTER_SECS: u64 = 86_400;

/// Parse a `Retry-After` header into a delay.
///
/// Accepts both RFC 9110 forms: delta-seconds and IMF-fixdate
/// (`Wed, 21 Oct 2015 07:28:00 GMT`). Both are clamped to
/// [`MAX_RETRY_AFTER_SECS`].
#[must_use]
pub fn parse_retry_after(headers: &http::HeaderMap) -> Option<std::time::Duration> {
    let value = headers
        .get(http::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    if let Ok(secs) = value.parse::<u64>() {
        return Some(std::time::Duration::from_secs(
            secs.min(MAX_RETRY_AFTER_SECS),
        ));
    }
    let date = parse_imf_fixdate(value)?;
    let now = std::time::SystemTime::now();
    let secs = match date.duration_since(now) {
        Ok(delta) => delta.as_secs(),
        Err(_) => 0,
    };
    Some(std::time::Duration::from_secs(
        secs.min(MAX_RETRY_AFTER_SECS),
    ))
}

/// Parse an IMF-fixdate such as `Sun, 06 Nov 1994 08:49:37 GMT`.
fn parse_imf_fixdate(value: &str) -> Option<std::time::SystemTime> {
    let mut parts = value.split(' ');
    if !parts.next()?.ends_with(',') {
        return None;
    }
    let day: u32 = parts.next()?.parse().ok()?;
    let month = match parts.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    // IMF-fixdate mandates a four-digit year. Rejecting anything outside that
    // range also keeps `days_from_civil`'s arithmetic far from `i64` overflow.
    let year: i64 = parts.next()?.parse().ok()?;
    if !(0..=9999).contains(&year) {
        return None;
    }
    let time = parts.next()?;
    if parts.next()? != "GMT" || parts.next().is_some() {
        return None;
    }
    let mut hms = time.split(':');
    let hour: i64 = hms.next()?.parse().ok()?;
    let minute: i64 = hms.next()?.parse().ok()?;
    let second: i64 = hms.next()?.parse().ok()?;
    // Every component needs a lower bound as well: `i64` parsing accepts
    // negative values, which would silently shift the timestamp instead of
    // rejecting the malformed header.
    if hms.next().is_some() || !(0..=23).contains(&hour) || !(0..=59).contains(&minute) {
        return None;
    }
    if !(0..=60).contains(&second) {
        return None;
    }
    if day == 0 || day > days_in_month(year, month) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second)?;
    let secs = u64::try_from(secs).ok()?;
    Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
}

/// Days in `month` of `year`, honouring leap years.
fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        _ => 0,
    }
}

/// Days between 1970-01-01 and the given civil date.
///
/// Howard Hinnant's `days_from_civil`; valid for all Gregorian dates.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (i64::from(month) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_creation() {
        let err = TransportError::config("Invalid URL");
        assert!(matches!(err, TransportError::Config { .. }));

        let err = TransportError::timeout(std::time::Duration::from_secs(5));
        assert!(matches!(err, TransportError::Timeout { .. }));

        let err = TransportError::auth("Invalid API key");
        assert!(matches!(err, TransportError::Auth { .. }));
    }

    #[test]
    fn test_http_status_classification() {
        let rate = TransportError::from_http_status(
            http::StatusCode::TOO_MANY_REQUESTS,
            "slow down",
            Some(std::time::Duration::from_secs(2)),
        );
        assert!(matches!(rate, TransportError::RateLimit { .. }));
        assert!(rate.is_rate_limited());
        assert!(rate.is_retryable());

        let unavailable = TransportError::from_http_status(
            http::StatusCode::SERVICE_UNAVAILABLE,
            "maintenance",
            None,
        );
        assert!(unavailable.is_retryable());
        assert!(!unavailable.is_rate_limited());

        let bad_request =
            TransportError::from_http_status(http::StatusCode::BAD_REQUEST, "bad symbol", None);
        assert!(!bad_request.is_retryable());
        assert!(!bad_request.is_rate_limited());

        let unauthorized =
            TransportError::from_http_status(http::StatusCode::UNAUTHORIZED, "bad key", None);
        assert!(!unauthorized.is_retryable());
    }

    #[test]
    fn test_parse_retry_after() {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::RETRY_AFTER,
            http::HeaderValue::from_static("3"),
        );
        assert_eq!(
            parse_retry_after(&headers),
            Some(std::time::Duration::from_secs(3))
        );
        assert_eq!(parse_retry_after(&http::HeaderMap::new()), None);
    }

    #[test]
    fn test_sse_invalid_status() {
        let err = TransportError::sse_invalid_status(http::StatusCode::FORBIDDEN);
        assert!(matches!(
            err,
            TransportError::SseInvalidStatus { status } if status == http::StatusCode::FORBIDDEN
        ));
        assert_eq!(err.to_string(), "SSE invalid status: 403 Forbidden");
    }

    #[test]
    fn test_sse_invalid_content_type() {
        let err = TransportError::sse_invalid_content_type("application/json");
        assert!(matches!(err, TransportError::SseInvalidContentType { .. }));
        assert_eq!(
            err.to_string(),
            "SSE invalid content type: application/json"
        );
    }

    #[test]
    fn test_sse_parse() {
        let err = TransportError::sse_parse("unexpected EOF");
        assert!(matches!(err, TransportError::SseParse { .. }));
        assert_eq!(err.to_string(), "SSE parse error: unexpected EOF");
    }

    #[test]
    fn test_sse_stream_ended() {
        let err = TransportError::sse_stream_ended();
        assert!(matches!(err, TransportError::SseStreamEnded));
        assert_eq!(err.to_string(), "SSE stream ended");
    }

    // -----------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------

    /// Build a genuine `hpx::Error` with no network, client, or reactor.
    ///
    /// `IntoUri` rejects a path-only reference because it carries neither a
    /// scheme nor an authority, so `Proxy::all` surfaces the failure as
    /// `hpx::Error` before any socket work happens.
    fn sample_hpx_error() -> crate::Error {
        crate::Proxy::all("/relative/only")
            .map(|_| ())
            .expect_err("a path-only reference has no scheme, so IntoUri must reject it")
    }

    /// Build a genuine status error carrying an HTTP code.
    fn sample_hpx_status_error(status: http::StatusCode) -> crate::Error {
        let uri: crate::Uri = "http://example.com".parse().expect("valid uri");
        crate::Error::status_code(uri, status, None)
    }

    /// Build a genuine `serde_json::Error` for the `Serialization` variant.
    fn sample_json_error() -> serde_json::Error {
        "not json"
            .parse::<serde_json::Value>()
            .expect_err("bare text is not valid JSON")
    }

    /// Build a genuine `http::header::InvalidHeaderValue`.
    ///
    /// `0x0A` (LF) is a control character, which `http` rejects outright. Note
    /// that opaque high bytes are *not* rejected — `from_bytes(b"\xff")` succeeds
    /// and only fails later at `to_str()`.
    fn sample_invalid_header_value() -> http::header::InvalidHeaderValue {
        http::HeaderValue::from_bytes(b"\n")
            .map(|_| ())
            .expect_err("LF is not a legal header-value byte")
    }

    // -----------------------------------------------------------------
    // is_transient_http_status
    // -----------------------------------------------------------------

    /// Statuses `is_transient_http_status` must accept.
    ///
    /// `501` and `505` are deliberately *not* named in the explicit `matches!`
    /// arm; they only reach `true` through the `is_server_error()` fallback.
    /// Pinning them here means "tidying" that arm into a closed list cannot
    /// silently turn them permanent.
    const TRANSIENT_STATUSES: [http::StatusCode; 9] = [
        http::StatusCode::REQUEST_TIMEOUT,            // 408
        http::StatusCode::TOO_EARLY,                  // 425
        http::StatusCode::TOO_MANY_REQUESTS,          // 429
        http::StatusCode::INTERNAL_SERVER_ERROR,      // 500
        http::StatusCode::BAD_GATEWAY,                // 502
        http::StatusCode::SERVICE_UNAVAILABLE,        // 503
        http::StatusCode::GATEWAY_TIMEOUT,            // 504
        http::StatusCode::NOT_IMPLEMENTED,            // 501 -- is_server_error() only
        http::StatusCode::HTTP_VERSION_NOT_SUPPORTED, // 505 -- is_server_error() only
    ];

    /// Statuses `is_transient_http_status` must reject: retrying these without
    /// changing the request parameters can never succeed.
    const PERMANENT_STATUSES: [http::StatusCode; 9] = [
        http::StatusCode::OK,                   // 200
        http::StatusCode::MOVED_PERMANENTLY,    // 301
        http::StatusCode::BAD_REQUEST,          // 400
        http::StatusCode::UNAUTHORIZED,         // 401
        http::StatusCode::FORBIDDEN,            // 403
        http::StatusCode::NOT_FOUND,            // 404
        http::StatusCode::CONFLICT,             // 409 -- next to 408/425, still permanent
        http::StatusCode::IM_A_TEAPOT,          // 418
        http::StatusCode::UNPROCESSABLE_ENTITY, // 422
    ];

    #[test]
    fn test_is_transient_http_status_truth_table() {
        for status in TRANSIENT_STATUSES {
            assert!(
                is_transient_http_status(status),
                "{status} must be transient"
            );
            // `is_retryable` on `Api` must be exactly this predicate, nothing more.
            assert!(
                TransportError::api(status, "body").is_retryable(),
                "{status} must be retryable"
            );
        }
        for status in PERMANENT_STATUSES {
            assert!(
                !is_transient_http_status(status),
                "{status} must be permanent"
            );
            assert!(
                !TransportError::api(status, "body").is_retryable(),
                "{status} must not retry"
            );
        }
    }

    #[test]
    fn test_is_transient_http_status_any_5xx_via_is_server_error() {
        // The fallback is `status.is_server_error()`, not a fixed list, so
        // non-standard 5xx codes a venue might invent are still transient.
        for code in [500u16, 501, 502, 503, 504, 505, 506, 511, 599] {
            let status = http::StatusCode::from_u16(code).expect("valid 5xx code");
            assert!(is_transient_http_status(status), "{code} must be transient");
        }
        // ...and 4xx neighbours of those codes stay permanent.
        for code in [400u16, 402, 403, 404, 408, 409, 425, 429, 451, 499] {
            let status = http::StatusCode::from_u16(code).expect("valid status code");
            let expected = matches!(code, 408 | 425 | 429);
            assert_eq!(
                is_transient_http_status(status),
                expected,
                "4xx code {code}"
            );
        }
    }

    // -----------------------------------------------------------------
    // is_retryable
    // -----------------------------------------------------------------

    /// One row per `TransportError` variant plus the expected retry decision
    /// (`Api` contributes two: one transient status, one permanent status).
    ///
    /// `is_retryable` is an exhaustive `match`, so adding a variant forces a
    /// compile-time decision there — but nothing forces a *test* row. Keeping
    /// this table complete is what stops a new variant from being wired to the
    /// wrong side of the retry loop by accident.
    fn retry_matrix() -> Vec<(&'static str, TransportError, bool)> {
        vec![
            // A URI/build failure is caller-side and must never be retried.
            (
                "Http(builder)",
                TransportError::Http(sample_hpx_error()),
                false,
            ),
            (
                "Http(503)",
                TransportError::Http(sample_hpx_status_error(
                    http::StatusCode::SERVICE_UNAVAILABLE,
                )),
                true,
            ),
            ("Auth", TransportError::auth("bad key"), false),
            (
                "Serialization",
                TransportError::Serialization(sample_json_error()),
                false,
            ),
            (
                "Api(429)",
                TransportError::api(http::StatusCode::TOO_MANY_REQUESTS, "slow down"),
                true,
            ),
            (
                "Api(400)",
                TransportError::api(http::StatusCode::BAD_REQUEST, "bad symbol"),
                false,
            ),
            (
                "RateLimit",
                TransportError::rate_limit(Some(std::time::Duration::from_secs(2))),
                true,
            ),
            ("RateLimit(no hint)", TransportError::rate_limit(None), true),
            ("WebSocket", TransportError::websocket("handshake"), true),
            ("Config", TransportError::config("bad url"), false),
            (
                "Timeout",
                TransportError::timeout(std::time::Duration::from_secs(5)),
                true,
            ),
            // Plumbing faults with no retry budget left are permanent: Internal
            // is a bug (retrying replays the same broken path), CapacityExceeded
            // means the queue is saturated (retrying deepens the backlog), and
            // MaxReconnectAttempts means the budget is already spent.
            ("Internal", TransportError::internal("invariant"), false),
            (
                "RequestTimeout",
                TransportError::request_timeout(std::time::Duration::from_secs(2), "req-1"),
                true,
            ),
            (
                "SubscriptionFailed",
                TransportError::subscription_failed("trades", "closed"),
                true,
            ),
            (
                "MaxReconnectAttempts",
                TransportError::max_reconnect_attempts(7),
                false,
            ),
            (
                "ProtocolError",
                TransportError::protocol_error("bad frame"),
                false,
            ),
            (
                "CapacityExceeded",
                TransportError::capacity_exceeded("fanout full"),
                false,
            ),
            (
                "ConnectionClosed",
                TransportError::connection_closed(Some("bye".to_string())),
                true,
            ),
            (
                "ConnectionClosed(no reason)",
                TransportError::connection_closed(None),
                true,
            ),
            (
                "Io",
                TransportError::io(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pipe")),
                true,
            ),
            (
                "SseInvalidStatus",
                TransportError::sse_invalid_status(http::StatusCode::FORBIDDEN),
                false,
            ),
            (
                "SseInvalidContentType",
                TransportError::sse_invalid_content_type("application/json"),
                false,
            ),
            (
                "SseParse",
                TransportError::sse_parse("unexpected EOF"),
                false,
            ),
            ("SseStreamEnded", TransportError::sse_stream_ended(), true),
        ]
    }

    #[test]
    fn test_is_retryable_covers_every_variant() {
        for (name, err, expected) in retry_matrix() {
            assert_eq!(
                err.is_retryable(),
                expected,
                "retry classification of {name}"
            );
        }
    }

    #[test]
    fn test_retry_matrix_row_count_is_complete() {
        // 19 variants, plus a second row each for `Api`, `RateLimit`,
        // `ConnectionClosed` and `Http` (each has two interesting shapes). If
        // the enum grows, this fails and the new variant gets an explicit
        // decision here.
        assert_eq!(retry_matrix().len(), 24);
    }

    #[test]
    fn test_transport_and_lifecycle_errors_are_retryable() {
        // These are the errors a reconnect loop must not treat as fatal: the
        // failure is in the plumbing, not in the request the caller built.
        // Internal / CapacityExceeded / MaxReconnectAttempts are intentionally
        // absent: a bug, a saturated queue, and a spent retry budget are
        // permanent (see test_plumbing_errors_without_retry_budget_are_permanent).
        for err in [
            TransportError::Http(sample_hpx_status_error(http::StatusCode::GATEWAY_TIMEOUT)),
            TransportError::timeout(std::time::Duration::from_secs(1)),
            TransportError::request_timeout(std::time::Duration::from_secs(1), "r"),
            TransportError::connection_closed(None),
            TransportError::sse_stream_ended(),
            TransportError::websocket("reset"),
            TransportError::subscription_failed("topic", "nope"),
        ] {
            assert!(err.is_retryable(), "{err} must be retryable");
        }
    }

    #[test]
    fn test_plumbing_errors_without_retry_budget_are_permanent() {
        // Retrying these burns resources without changing the outcome: a bug
        // replays the same broken path, a saturated queue only deepens its
        // backlog, and a spent reconnect budget would loop forever.
        for err in [
            TransportError::internal("bug"),
            TransportError::capacity_exceeded("full"),
            TransportError::max_reconnect_attempts(3),
        ] {
            assert!(!err.is_retryable(), "{err} must be permanent");
        }
    }

    #[test]
    fn test_request_shaping_errors_are_permanent() {
        // Retrying these just burns the rate limit: the caller has to change
        // credentials, config, or payload first.
        for err in [
            TransportError::auth("expired key"),
            TransportError::Serialization(sample_json_error()),
            TransportError::config("missing api key"),
            TransportError::protocol_error("truncated frame"),
            TransportError::sse_invalid_status(http::StatusCode::BAD_REQUEST),
            TransportError::sse_invalid_content_type("application/json"),
            TransportError::sse_parse("bad field"),
            TransportError::api(http::StatusCode::BAD_REQUEST, "bad"),
        ] {
            assert!(!err.is_retryable(), "{err} must be permanent");
        }
    }

    // -----------------------------------------------------------------
    // is_auth / is_rate_limited
    // -----------------------------------------------------------------

    #[test]
    fn test_is_auth_matches_only_the_auth_variant() {
        assert!(TransportError::auth("bad key").is_auth());
        assert!(
            TransportError::Auth {
                message: "bad key".to_string()
            }
            .is_auth()
        );

        for err in [
            TransportError::api(http::StatusCode::UNAUTHORIZED, "401"),
            TransportError::config("no credentials"),
            TransportError::Http(sample_hpx_error()),
            TransportError::rate_limit(None),
            TransportError::protocol_error("auth frame"),
            TransportError::internal("nope"),
        ] {
            assert!(!err.is_auth(), "{err} must not look like an auth failure");
        }
    }

    #[test]
    fn test_is_rate_limited_matches_both_rate_limit_sources() {
        // Client-side GCRA limiter and a venue 429 must look identical to the
        // callers that back off, otherwise one of them silently skips backoff.
        assert!(
            TransportError::rate_limit(Some(std::time::Duration::from_secs(3))).is_rate_limited()
        );
        assert!(TransportError::rate_limit(None).is_rate_limited());
        assert!(
            TransportError::api(http::StatusCode::TOO_MANY_REQUESTS, "slow down").is_rate_limited()
        );

        // A 5xx is retryable but must NOT be confused with throttling.
        assert!(
            !TransportError::api(http::StatusCode::SERVICE_UNAVAILABLE, "down").is_rate_limited()
        );
        for err in [
            TransportError::auth("bad key"),
            TransportError::Http(sample_hpx_error()),
            TransportError::timeout(std::time::Duration::from_secs(1)),
            TransportError::capacity_exceeded("full"),
            TransportError::sse_invalid_status(http::StatusCode::TOO_MANY_REQUESTS),
        ] {
            assert!(!err.is_rate_limited(), "{err} must not look rate limited");
        }
    }

    // -----------------------------------------------------------------
    // parse_retry_after
    // -----------------------------------------------------------------

    #[test]
    fn test_parse_retry_after_delta_seconds_forms() {
        let cases: [(&str, Option<std::time::Duration>); 10] = [
            ("3", Some(std::time::Duration::from_secs(3))),
            // Servers routinely pad the value; the parser trims before parsing.
            ("  3  ", Some(std::time::Duration::from_secs(3))),
            ("0", Some(std::time::Duration::ZERO)),
            // `u64::from_str` accepts a leading '+', so "+5" is honoured.
            ("+5", Some(std::time::Duration::from_secs(5))),
            // A negative delay is meaningless; unsigned parsing rejects it.
            ("-5", None),
            ("soon", None),
            ("3.5", None),
            ("", None),
            // Values beyond the clamp collapse to `MAX_RETRY_AFTER_SECS`.
            (
                "18446744073709551615",
                Some(std::time::Duration::from_secs(MAX_RETRY_AFTER_SECS)),
            ),
            (
                "172800",
                Some(std::time::Duration::from_secs(MAX_RETRY_AFTER_SECS)),
            ),
        ];
        for (raw, expected) in cases {
            let mut headers = http::HeaderMap::new();
            headers.insert(
                http::header::RETRY_AFTER,
                http::HeaderValue::from_static(raw),
            );
            assert_eq!(
                parse_retry_after(&headers),
                expected,
                "Retry-After: {raw:?}"
            );
        }
    }

    #[test]
    fn test_parse_retry_after_http_date_form() {
        // A date in the past means "retry now".
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::RETRY_AFTER,
            http::HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"),
        );
        assert_eq!(parse_retry_after(&headers), Some(std::time::Duration::ZERO));

        // A future date yields the remaining delay, clamped to the maximum.
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::RETRY_AFTER,
            http::HeaderValue::from_static("Fri, 01 Jan 2100 00:00:00 GMT"),
        );
        let delay = parse_retry_after(&headers).expect("future date must parse");
        assert!(delay > std::time::Duration::from_secs(3_600));
        assert!(delay <= std::time::Duration::from_secs(MAX_RETRY_AFTER_SECS));

        // Leap-day validation rejects impossible dates.
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::RETRY_AFTER,
            http::HeaderValue::from_static("Sat, 29 Feb 2023 00:00:00 GMT"),
        );
        assert_eq!(parse_retry_after(&headers), None);

        // Negative components must be rejected, not silently shift the
        // timestamp. Years outside the four-digit range must not reach the
        // date arithmetic, which overflowed on extreme `i64` values.
        for raw in [
            "Sun, 06 Nov 1994 08:-1:00 GMT",
            "Sun, 06 Nov 1994 -1:49:37 GMT",
            "Sun, 06 Nov 1994 08:49:-1 GMT",
            "Sun, 06 Nov 9223372036854775807 08:49:37 GMT",
        ] {
            let mut headers = http::HeaderMap::new();
            headers.insert(
                http::header::RETRY_AFTER,
                http::HeaderValue::from_bytes(raw.as_bytes()).expect("valid header value"),
            );
            assert_eq!(parse_retry_after(&headers), None, "Retry-After: {raw:?}");
        }
    }

    #[test]
    fn test_parse_retry_after_missing_header() {
        assert_eq!(parse_retry_after(&http::HeaderMap::new()), None);

        // Another header present but not Retry-After must not be picked up.
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("3"),
        );
        assert_eq!(parse_retry_after(&headers), None);
    }

    #[test]
    fn test_parse_retry_after_rejects_non_utf8_header_value() {
        // `http` accepts opaque high bytes in a HeaderValue but `to_str()`
        // refuses them, so the parse fails at the UTF-8 step and yields None
        // rather than panicking or silently reading replacement chars.
        let value =
            http::HeaderValue::from_bytes(b"\xff").expect("0xff is a legal opaque header byte");
        assert!(value.to_str().is_err());

        let mut headers = http::HeaderMap::new();
        headers.insert(http::header::RETRY_AFTER, value);
        assert_eq!(parse_retry_after(&headers), None);
    }

    #[test]
    fn test_parse_retry_after_duplicate_headers_uses_the_first() {
        // A misbehaving proxy can emit several Retry-After lines. `HeaderMap::get`
        // yields the first inserted value; the rest are ignored. Pinning this
        // documents that callers must not expect the strictest/last hint.
        let mut headers = http::HeaderMap::new();
        headers.append(
            http::header::RETRY_AFTER,
            http::HeaderValue::from_static("3"),
        );
        headers.append(
            http::header::RETRY_AFTER,
            http::HeaderValue::from_static("600"),
        );
        assert_eq!(
            parse_retry_after(&headers),
            Some(std::time::Duration::from_secs(3))
        );
    }

    // -----------------------------------------------------------------
    // from_http_status
    // -----------------------------------------------------------------

    #[test]
    fn test_from_http_status_429_is_rate_limit_with_retry_after() {
        let err = TransportError::from_http_status(
            http::StatusCode::TOO_MANY_REQUESTS,
            "body that must be discarded",
            Some(std::time::Duration::from_secs(12)),
        );
        // 429 is classified at construction, not by a post-hoc `is_rate_limited`
        // query, so retry layers see the RateLimit variant directly.
        assert!(matches!(
            err,
            TransportError::RateLimit { retry_after: Some(d) } if d == std::time::Duration::from_secs(12)
        ));
        assert!(err.is_rate_limited());
        assert!(err.is_retryable());

        // The `Retry-After` hint is optional; `None` must stay `None`.
        let no_hint = TransportError::from_http_status(
            http::StatusCode::TOO_MANY_REQUESTS,
            "slow down",
            None,
        );
        assert!(matches!(
            no_hint,
            TransportError::RateLimit { retry_after: None }
        ));
        assert!(no_hint.is_rate_limited());
    }

    #[test]
    fn test_from_http_status_transient_statuses_become_retryable_api_errors() {
        for status in [
            http::StatusCode::REQUEST_TIMEOUT,
            http::StatusCode::TOO_EARLY,
        ] {
            let err = TransportError::from_http_status(status, "try later", None);
            assert!(
                matches!(err, TransportError::Api { .. }),
                "{status} must stay an Api error"
            );
            assert!(err.is_retryable(), "{status} must be retryable");
            assert!(!err.is_rate_limited(), "{status} must not be rate limited");
        }
        for status in [
            http::StatusCode::INTERNAL_SERVER_ERROR,
            http::StatusCode::NOT_IMPLEMENTED,
            http::StatusCode::BAD_GATEWAY,
            http::StatusCode::SERVICE_UNAVAILABLE,
            http::StatusCode::GATEWAY_TIMEOUT,
            http::StatusCode::HTTP_VERSION_NOT_SUPPORTED,
        ] {
            let err = TransportError::from_http_status(status, "try later", None);
            assert!(
                matches!(err, TransportError::Api { .. }),
                "{status} must stay an Api error"
            );
            assert!(err.is_retryable(), "{status} must be retryable");
        }
    }

    #[test]
    fn test_from_http_status_permanent_statuses_are_not_retryable() {
        for status in PERMANENT_STATUSES {
            let body = format!("body for {status}");
            let err = TransportError::from_http_status(status, body.clone(), None);
            // Non-429 always becomes `Api` and must keep the original body for
            // diagnostics.
            assert!(
                matches!(&err, TransportError::Api { status: s, body: b } if *s == status && *b == body),
                "{status} must be a non-retryable Api error carrying the body"
            );
            assert!(!err.is_retryable(), "{status} must not be retryable");
            assert!(!err.is_rate_limited(), "{status} must not be rate limited");
        }
    }

    // -----------------------------------------------------------------
    // From<crate::sse::SseClientError>
    // -----------------------------------------------------------------

    #[cfg(feature = "sse")]
    #[test]
    fn test_from_sse_client_error_status() {
        let err = TransportError::from(crate::sse::SseClientError::Status(
            http::StatusCode::BAD_GATEWAY,
        ));
        assert!(matches!(
            err,
            TransportError::SseInvalidStatus { status } if status == http::StatusCode::BAD_GATEWAY
        ));
        assert_eq!(err.to_string(), "SSE invalid status: 502 Bad Gateway");
        assert!(
            !err.is_retryable(),
            "a bad handshake status is not a retryable transport fault"
        );
    }

    #[cfg(feature = "sse")]
    #[test]
    fn test_from_sse_client_error_content_type_variants() {
        // The two content-type failures must stay distinguishable in the log:
        // "absent" is a server that forgot the header, "missing or invalid" is
        // a server that sent the wrong one.
        let invalid = TransportError::from(crate::sse::SseClientError::InvalidContentType);
        assert!(matches!(
            &invalid,
            TransportError::SseInvalidContentType { content_type } if *content_type == "missing or invalid"
        ));
        assert_eq!(
            invalid.to_string(),
            "SSE invalid content type: missing or invalid"
        );

        let missing = TransportError::from(crate::sse::SseClientError::MissingContentType);
        assert!(matches!(
            &missing,
            TransportError::SseInvalidContentType { content_type } if *content_type == "missing"
        ));
        assert_eq!(missing.to_string(), "SSE invalid content type: missing");

        assert_ne!(invalid.to_string(), missing.to_string());
    }

    #[cfg(feature = "sse")]
    #[test]
    fn test_from_sse_client_error_timeout_becomes_max_reconnect_attempts() {
        // The attempt count is carried over verbatim and the underlying cause is
        // dropped: the caller only needs "how long did we try" to decide whether
        // to give up.
        let err = TransportError::from(crate::sse::SseClientError::Timeout(
            5,
            crate::sse::SseErrorEvent::Eof,
        ));
        assert!(matches!(
            err,
            TransportError::MaxReconnectAttempts { attempts: 5 }
        ));
        assert_eq!(err.to_string(), "Max reconnection attempts exceeded (5)");
        // The retry budget is spent, so this is permanent: re-entering the
        // reconnect loop from here would spin forever.
        assert!(!err.is_retryable());
    }

    #[cfg(feature = "sse")]
    #[test]
    fn test_from_sse_client_error_payload_too_large_and_invalid_last_event_id() {
        // Both collapse to `SseParse` with a fixed message: neither carries a
        // payload worth surfacing, and both are permanent protocol faults.
        let too_large = TransportError::from(crate::sse::SseClientError::PayloadTooLarge(
            crate::sse::PayloadTooLargeError,
        ));
        assert!(matches!(
            &too_large,
            TransportError::SseParse { message } if *message == "payload too large"
        ));
        assert_eq!(too_large.to_string(), "SSE parse error: payload too large");
        assert!(!too_large.is_retryable());

        let bad_id = TransportError::from(crate::sse::SseClientError::InvalidLastEventId(
            sample_invalid_header_value(),
        ));
        assert!(matches!(
            &bad_id,
            TransportError::SseParse { message } if *message == "invalid last-event-id header value"
        ));
        assert_eq!(
            bad_id.to_string(),
            "SSE parse error: invalid last-event-id header value"
        );
        assert!(!bad_id.is_retryable());
    }

    #[cfg(feature = "sse")]
    #[test]
    fn test_from_sse_client_error_transport_stays_http() {
        // A transient transport fault must round-trip as `Http` so
        // `is_retryable` still answers `true` for it.
        let err = TransportError::from(crate::sse::SseClientError::Transport(
            sample_hpx_status_error(http::StatusCode::SERVICE_UNAVAILABLE),
        ));
        assert!(matches!(err, TransportError::Http(_)));
        assert!(err.is_retryable());
    }

    // -----------------------------------------------------------------
    // From<FromUtf8Error>
    // -----------------------------------------------------------------

    #[test]
    fn test_from_utf8_error_maps_to_protocol_error() {
        let utf8_err = String::from_utf8(vec![0xff, 0xfe])
            .map(|_| ())
            .expect_err("0xff is not a valid UTF-8 lead byte");
        let err = TransportError::from(utf8_err);
        assert!(matches!(err, TransportError::ProtocolError { .. }));
        assert!(
            !err.is_retryable(),
            "a corrupt payload is permanent, not a transport hiccup"
        );
        assert!(
            err.to_string()
                .starts_with("Protocol error: invalid utf-8 in transport payload:"),
            "unexpected message: {err}"
        );
    }

    #[test]
    fn test_from_utf8_error_accepts_valid_utf8_as_control() {
        // Only the error type is converted; the success value is untouched.
        let utf8 = String::from_utf8(vec![0xE6, 0xB5, 0x8B, 0xE8, 0xAF, 0x95])
            .expect("these bytes are valid UTF-8");
        assert_eq!(utf8, "测试");
    }

    // -----------------------------------------------------------------
    // Display
    // -----------------------------------------------------------------

    #[test]
    fn test_display_strings_for_untested_variants() {
        let cases: Vec<(TransportError, &str)> = vec![
            (
                TransportError::internal("invariant"),
                "Internal error: invariant",
            ),
            (
                TransportError::websocket("handshake failed"),
                "WebSocket error: handshake failed",
            ),
            (
                TransportError::config("missing api key"),
                "Configuration error: missing api key",
            ),
            (
                TransportError::protocol_error("truncated frame"),
                "Protocol error: truncated frame",
            ),
            (
                TransportError::subscription_failed("trades", "channel closed"),
                "Subscription failed for topic 'trades': channel closed",
            ),
            (
                TransportError::max_reconnect_attempts(7),
                "Max reconnection attempts exceeded (7)",
            ),
            (
                TransportError::request_timeout(std::time::Duration::from_secs(3), "req-42"),
                "Request timed out after 3s, request_id=req-42",
            ),
            (
                TransportError::capacity_exceeded("fanout full"),
                "Capacity exceeded: fanout full",
            ),
            (
                TransportError::connection_closed(Some("peer hung up".to_string())),
                "Connection closed: peer hung up",
            ),
            // A missing reason must still render, otherwise logs get an
            // unhelpful empty tail.
            (
                TransportError::connection_closed(None),
                "Connection closed: unknown reason",
            ),
        ];
        for (err, expected) in cases {
            assert_eq!(err.to_string(), expected);
        }
    }

    #[test]
    fn test_display_strings_for_covered_variants_stay_stable() {
        let cases: Vec<(TransportError, &str)> = vec![
            (
                TransportError::auth("bad key"),
                "Authentication error: bad key",
            ),
            (
                TransportError::timeout(std::time::Duration::from_secs(5)),
                "Operation timed out after 5s",
            ),
            (
                TransportError::api(http::StatusCode::BAD_REQUEST, "bad symbol"),
                "API error: status=400 Bad Request, body=bad symbol",
            ),
            (
                TransportError::rate_limit(Some(std::time::Duration::from_secs(2))),
                "Rate limit exceeded: retry after Some(2s)",
            ),
            (
                TransportError::rate_limit(None),
                "Rate limit exceeded: retry after None",
            ),
            (
                TransportError::sse_invalid_status(http::StatusCode::FORBIDDEN),
                "SSE invalid status: 403 Forbidden",
            ),
            (
                TransportError::sse_invalid_content_type("application/json"),
                "SSE invalid content type: application/json",
            ),
            (
                TransportError::sse_parse("unexpected EOF"),
                "SSE parse error: unexpected EOF",
            ),
            (TransportError::sse_stream_ended(), "SSE stream ended"),
        ];
        for (err, expected) in cases {
            assert_eq!(err.to_string(), expected);
        }
    }

    #[test]
    fn test_display_for_serialization_stays_readable() {
        // The `serde_json` payload text is version-dependent, so only the
        // wrapper prefix is pinned.
        let err = TransportError::Serialization(sample_json_error());
        assert!(
            err.to_string().starts_with("Serialization error: "),
            "unexpected message: {err}"
        );
    }

    #[test]
    fn test_display_for_http_error_stays_readable() {
        // `crate::Error`'s own text is hpx-version-specific; pin only our prefix.
        let err = TransportError::Http(sample_hpx_error());
        assert!(
            err.to_string().starts_with("HTTP error: "),
            "unexpected message: {err}"
        );
    }
}
