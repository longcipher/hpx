//! WebSocket permessage-deflate extension (RFC 7692).
//!
//! Negotiation and compression are owned by the `hpx-yawc` backend; this module
//! exposes only the negotiated-parameter struct that the backend surfaces on a
//! connection so callers can inspect what was agreed. The previous in-tree
//! `DeflateCodec`/negotiator duplicate of `yawc`'s implementation was removed.

/// Negotiated parameters for the permessage-deflate extension.
///
/// These are parsed from the server's `Sec-WebSocket-Extensions` response
/// header after a successful handshake.
#[derive(Debug, Clone, Default)]
pub struct WebSocketExtensions {
    /// Whether the client requested no context takeover.
    pub client_no_context_takeover: bool,
    /// Whether the server requested no context takeover.
    pub server_no_context_takeover: bool,
    /// The client's maximum LZ77 window bits (1-15).
    pub client_max_window_bits: Option<u8>,
    /// The server's maximum LZ77 window bits (1-15).
    pub server_max_window_bits: Option<u8>,
}
