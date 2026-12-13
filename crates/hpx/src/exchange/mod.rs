//! Exchange integration layer.
//!
//! `hpx::transport` is deliberately exchange-agnostic: it contains the HTTP,
//! WebSocket, SSE and IPC machinery plus generic typed errors, backoff,
//! fan-out and GCRA rate limiting. This module contains the conventions that
//! only make sense for venue APIs:
//!
//! - `auth` — HMAC/API-key signing and REST/WS signing stages.
//! - `rest` — signed, rate-limited, typed REST client.
//! - `book` — order-book snapshot/delta alignment.
//! - `quota` — server-calibrated exchange quota pools.
//! - `message_signer` — per-message dynamic authentication.
//! - `sse` — split SSE connection with exchange authentication.
//! - `ws` — re-export of the generic WebSocket supervisor.
//!
//! The split mirrors alloy: transport mechanics live in the transport crate,
//! while provider/exchange semantics live in a layer above it. Existing
//! `hpx::exchange::rest`, `hpx::exchange::book`, `hpx::exchange::auth`,
//! `hpx::exchange::quota`, `hpx::exchange::message_signer` and
//! `hpx::exchange::sse` paths moved here in 3.0.

pub mod auth;
pub mod book;
pub mod message_signer;
pub mod quota;
pub mod rest;
pub mod sse;

/// Exchange-facing alias for the generic WebSocket supervisor.
pub mod ws {
    pub use crate::transport::ws::*;
}

pub use auth::{
    ApiKeyAuth, Authentication, BearerAuth, CompositeAuth, HmacAuth, NoAuth, SigningContext,
    SigningOutput, SigningStage, SigningTransport,
};
pub use book::{BookError, BookPhase, BookSync, DeltaDecision, DeltaId};
pub use message_signer::{
    AuthError, COINBASE_WS_JWT_TTL_MS, MessageSigner, SignedMessage, StaticToken,
};
pub use quota::{Clock, LimitError, ManualClock, QuotaConfig, QuotaKind, QuotaPool, SystemClock};
pub use rest::{ExchangeClient, RestClient, RestConfig};
pub use sse::{
    SseCommand, SseConfig, SseConnection, SseConnectionState, SseEvent, SseHandle, SseMessageKind,
    SseProtocolHandler, SseStream,
};
