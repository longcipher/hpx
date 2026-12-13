//! Typed response wrapper for ergonomic API patterns.
//!
//! This module provides typed response wrappers that include both the
//! deserialized data and metadata like latency and status codes.

use std::time::Duration;

use bytes::Bytes;
use http::StatusCode;
use serde::de::DeserializeOwned;

/// Microsecond-precision latency breakdown for a single REST round-trip at the
/// transport layer.
///
/// Each field is a wall-clock delta between two of the five lifecycle probes
/// (t0 intent / t1 serialized+signed / t2 sent / t3 TTFB / t4 parsed):
///
/// - `prep_us`  = t1 − t0_prep: JSON serialize + HMAC sign.
/// - `ttfb_ms`  = t3 − t2: request handed to the HTTP client → first response byte (includes
///   TCP/TLS, network RTT and exchange matching-engine time).
/// - `body_us`  = t_parse_start − t3: streaming the response body.
/// - `parse_us` = t4 − t_parse_start: JSON deserialization of the body.
/// - `total_ms` = t4 − t0_prep: full transport round-trip.
///
/// Measured with `std::time::Instant` (vDSO, ~15–25ns per call), so capturing
/// these costs well under the 1µs hot-path budget.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RestLatency {
    /// Serialize + HMAC sign, microseconds.
    pub prep_us: u64,
    /// Send → TTFB, milliseconds.
    pub ttfb_ms: u64,
    /// Response body streaming, microseconds.
    pub body_us: u64,
    /// JSON body parse, microseconds.
    pub parse_us: u64,
    /// Full transport round-trip, milliseconds.
    pub total_ms: u64,
}

/// A typed response wrapper that includes both the deserialized data and metadata.
#[derive(Debug, Clone)]
pub struct TypedResponse<T> {
    /// The deserialized response data.
    pub data: T,
    /// HTTP status code of the response.
    pub status: StatusCode,
    /// Round-trip latency.
    pub latency: Duration,
    /// Microsecond-level latency breakdown (None when constructed by callers
    /// that bypass the transport layer, e.g. the onboarding clone).
    pub details: Option<RestLatency>,
    /// Raw body bytes (if preserved).
    raw_body: Option<Bytes>,
}

impl<T> TypedResponse<T> {
    /// Create a new typed response.
    pub fn new(data: T, status: StatusCode, latency: Duration) -> Self {
        Self {
            data,
            status,
            latency,
            details: None,
            raw_body: None,
        }
    }

    /// Attach the microsecond-level latency breakdown captured by the transport.
    pub fn with_latency_details(mut self, details: RestLatency) -> Self {
        self.details = Some(details);
        self
    }

    /// Create a typed response with raw body preserved.
    pub fn with_raw_body(mut self, body: Bytes) -> Self {
        self.raw_body = Some(body);
        self
    }

    /// Get the raw body if preserved.
    pub fn raw_body(&self) -> Option<&Bytes> {
        self.raw_body.as_ref()
    }

    /// Check if the response indicates success.
    pub fn is_success(&self) -> bool {
        self.status.is_success()
    }

    /// Check if the response is a client error.
    pub fn is_client_error(&self) -> bool {
        self.status.is_client_error()
    }

    /// Check if the response is a server error.
    pub fn is_server_error(&self) -> bool {
        self.status.is_server_error()
    }

    /// Map the response data to a new type.
    pub fn map<U, F: FnOnce(T) -> U>(self, f: F) -> TypedResponse<U> {
        TypedResponse {
            data: f(self.data),
            status: self.status,
            latency: self.latency,
            details: self.details,
            raw_body: self.raw_body,
        }
    }

    /// Try to map the response data to a new type using a fallible transform.
    pub fn try_map<U, E, F>(self, f: F) -> Result<TypedResponse<U>, E>
    where
        F: FnOnce(T) -> Result<U, E>,
    {
        let Self {
            data,
            status,
            latency,
            details,
            raw_body,
        } = self;
        let data = f(data)?;
        Ok(TypedResponse {
            data,
            status,
            latency,
            details,
            raw_body,
        })
    }

    /// Unwrap an exchange response envelope while preserving transport metadata.
    pub fn try_unwrap<U, E>(self) -> Result<TypedResponse<U>, E>
    where
        T: ResponseEnvelope<Output = U, Error = E>,
    {
        self.try_map(ResponseEnvelope::into_result)
    }

    /// Consume the response and return just the data.
    pub fn into_data(self) -> T {
        self.data
    }
}

/// Trait for API error types that can be deserialized from error responses.
pub trait ApiError: DeserializeOwned + std::error::Error + Send + Sync {
    /// Try to parse an error from a response body.
    fn from_response(status: StatusCode, body: &[u8]) -> Option<Self>;
}

/// Trait for successful HTTP payloads that still wrap exchange-specific
/// business status and data fields.
pub trait ResponseEnvelope {
    /// The inner payload type exposed to callers.
    type Output;
    /// The typed error returned when the envelope indicates failure.
    type Error;

    /// Convert the envelope into a semantic result.
    fn into_result(self) -> Result<Self::Output, Self::Error>;
}

/// Result type for typed API responses.
pub type TypedResult<T, E = crate::transport::error::TransportError> = Result<TypedResponse<T>, E>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_typed_response() {
        let response = TypedResponse::new("hello", StatusCode::OK, Duration::from_millis(100));
        assert!(response.is_success());
        assert_eq!(response.latency.as_millis(), 100);
    }

    #[test]
    fn test_map() {
        let response = TypedResponse::new(
            "hello".to_string(),
            StatusCode::OK,
            Duration::from_millis(100),
        );
        let mapped = response.map(|s| s.len());
        assert_eq!(mapped.data, 5);
    }

    #[test]
    fn test_try_map() {
        let response = TypedResponse::new(
            "hello".to_string(),
            StatusCode::OK,
            Duration::from_millis(100),
        );
        let mapped = response
            .try_map(|s| Ok::<_, ()>(s.len()))
            .expect("test try_map must succeed");
        assert_eq!(mapped.data, 5);
    }

    #[test]
    fn test_try_unwrap() {
        #[derive(Debug)]
        struct Envelope<T>(T);

        impl<T> ResponseEnvelope for Envelope<T> {
            type Output = T;
            type Error = &'static str;

            fn into_result(self) -> Result<Self::Output, Self::Error> {
                Ok(self.0)
            }
        }

        let response = TypedResponse::new(Envelope(42), StatusCode::OK, Duration::from_millis(5));
        let unwrapped = response.try_unwrap().expect("test try_unwrap must succeed");
        assert_eq!(unwrapped.data, 42);
    }
}
