//! Alloy-inspired transport primitives.
//!
//! This module stays exchange-agnostic. It provides the typed error model,
//! HTTP/IPC adapters, WebSocket supervisor, backoff,
//! fan-out, typed responses and generic GCRA admission control. Exchange
//! conventions (signed REST, order books, venue quotas, per-message signing)
//! live in `crate::exchange`.

pub mod connect;
pub mod error;
pub mod fanout;
pub mod http;
pub mod ipc;
#[cfg(feature = "transport-metrics")]
pub mod metrics;
#[cfg(feature = "transport-rate-limit")]
pub mod rate_limit;
pub mod reconnect;
pub mod typed;
#[cfg(feature = "transport-ws")]
pub mod ws;

pub use connect::TransportConnect;
pub use error::{TransportError, TransportResult, parse_retry_after};
pub use fanout::{DEFAULT_FANOUT_CAPACITY, FanoutRx, FanoutTx, bounded_fanout};
pub use http::{HttpConnect, HttpResponse, HttpTransport, HttpTransportSettings};
#[cfg(feature = "transport-rate-limit")]
pub use rate_limit::{RateLimitClass, RateLimitManager, RateLimiter};
pub use reconnect::{Backoff, BackoffConfig};
pub use typed::{ApiError, ResponseEnvelope, RestLatency, TypedResponse};

/// Backwards-compatible name for the WebSocket module.
#[cfg(feature = "transport-ws")]
#[deprecated(
    since = "3.0.0",
    note = "use `hpx::transport::ws`; the module is transport-generic"
)]
pub use ws as websocket;
