//! Connection descriptors for the concrete transports.
//!
//! This mirrors alloy's `TransportConnect`: a descriptor owns the information
//! needed to build a transport (URL, client, retry policy) and can be reused
//! for reconnects without rebuilding the caller's configuration.

use super::error::TransportResult;

/// A reusable description of how to establish a transport.
#[async_trait::async_trait]
pub trait TransportConnect: Send + Sync + 'static {
    /// The connected transport type.
    type Transport: Send + 'static;

    /// Whether the endpoint is local (loopback, Unix socket, named pipe).
    fn is_local(&self) -> bool {
        false
    }

    /// Establish the transport.
    ///
    /// # Errors
    ///
    /// Returns a typed transport error when the endpoint is invalid or the
    /// connection cannot be established.
    async fn connect(&self) -> TransportResult<Self::Transport>;
}
