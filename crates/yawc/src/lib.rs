//! # hpx-yawc
//!
//! WebSocket (RFC 6455) with permessage-deflate compression (RFC 7692).
//! Autobahn compliant. Supports WASM targets.
//!
//! # Features
//! - `axum`: WebSocket extractor for axum
//! - `zlib`: Advanced compression with window size control
//! - `simd`: SIMD-accelerated UTF-8 validation
//!
//! # Runtime Support
//!
//! hpx-yawc is built on tokio's I/O traits but can work with other async runtimes through simple adapters.
//! While the library uses tokio internally for its codec and I/O operations, you can integrate it with
//! runtimes like `smol`, `async-std`, or others by implementing trait bridges between their I/O traits
//! and tokio's `AsyncRead`/`AsyncWrite`.
//!
//! See the [client_smol.rs example](https://github.com/longcipher/hpx/tree/main/crates/yawc/examples/client_smol.rs)
//! for a complete demonstration of using hpx-yawc with the smol runtime.
//!
//! # Client Example
//! ```rust
//! use futures::{SinkExt, StreamExt};
//! use hpx_yawc::{WebSocket, frame::OpCode};
//!
//! async fn connect() -> hpx_yawc::Result<()> {
//!     let mut ws = WebSocket::connect("wss://echo.websocket.org".parse()?).await?;
//!
//!     while let Some(frame) = ws.next().await {
//!         match frame.opcode() {
//!             OpCode::Text | OpCode::Binary => ws.send(frame).await?,
//!             OpCode::Ping => {
//!                 // Pong is sent automatically, but ping is still returned
//!                 // so you can observe it if needed
//!             }
//!             _ => {}
//!         }
//!     }
//!     Ok(())
//! }
//! ```
//!
//! # Protocol Handling
//!
//! hpx-yawc automatically handles WebSocket control frames:
//!
//! - **Ping frames**: Automatically responded to with pongs, but still returned to your application
//! - **Pong frames**: Passed through without special handling
//! - **Close frames**: Automatically acknowledged, then returned before closing the connection
//!
//! # Server Example
//! ```rust
//! use futures::StreamExt;
//! use hpx_yawc::WebSocket;
//! use http_body_util::Empty;
//! use hyper::{
//!     Request, Response,
//!     body::{Bytes, Incoming},
//! };
//!
//! async fn upgrade(mut req: Request<Incoming>) -> hpx_yawc::Result<Response<Empty<Bytes>>> {
//!     let (response, fut) = WebSocket::upgrade(&mut req)?;
//!
//!     tokio::spawn(async move {
//!         if let Ok(mut ws) = fut.await {
//!             while let Some(frame) = ws.next().await {
//!                 // Process frames
//!             }
//!         }
//!     });
//!
//!     Ok(response)
//! }
//! ```

#![cfg_attr(docsrs, feature(doc_cfg))]
// The workspace denies blanket `#[allow]` attributes, so this crate uses
// `#[expect]` with an explicit reason wherever a lint group cannot be
// satisfied yet. Every expectation is self-cleaning: once the findings are
// gone the expectation becomes unfulfilled and the build fails, which forces
// the suppression to be removed together with the fix.
#![expect(
    missing_docs,
    reason = "public API documentation is written incrementally"
)]
#![expect(
    missing_debug_implementations,
    reason = "Debug impls are added together with the API documentation"
)]
#![expect(
    clippy::pedantic,
    reason = "pedantic findings are fixed module by module, not crate wide"
)]
#![expect(
    clippy::nursery,
    reason = "nursery findings are triaged per module as they surface"
)]
#![expect(
    clippy::cargo,
    reason = "dependency metadata lints are handled in a dedicated dependency pass"
)]
// Unit tests may unwrap, expect, panic, and print.
#![cfg_attr(
    test,
    expect(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::print_stdout,
        reason = "unit tests may unwrap, expect, panic, and print"
    )
)]

#[doc(hidden)]
#[cfg(target_arch = "wasm32")]
mod wasm;

#[doc(hidden)]
#[cfg(not(target_arch = "wasm32"))]
mod native;

#[cfg(not(target_arch = "wasm32"))]
mod compression;

pub mod close;
#[cfg(not(target_arch = "wasm32"))]
pub mod codec;
pub mod frame;
#[doc(hidden)]
pub mod mask;
#[cfg(not(target_arch = "wasm32"))]
mod stream;

#[cfg(not(target_arch = "wasm32"))]
pub use native::*;
use thiserror::Error;
#[cfg(target_arch = "wasm32")]
pub use wasm::*;

/// Result type for WebSocket operations.
pub type Result<T> = std::result::Result<T, WebSocketError>;

/// Errors that can occur during WebSocket operations.
#[derive(Error, Debug)]
pub enum WebSocketError {
    /// Invalid fragment sequence.
    #[error("Invalid fragment")]
    #[cfg(not(target_arch = "wasm32"))]
    InvalidFragment,

    /// Fragmented message timed out.
    #[error("Fragmented message timed out")]
    #[cfg(not(target_arch = "wasm32"))]
    FragmentTimeout,

    /// Payload contains invalid UTF-8.
    #[error("Invalid UTF-8")]
    InvalidUTF8,

    /// Continuation frame without initial frame.
    #[error("Invalid continuation frame")]
    #[cfg(not(target_arch = "wasm32"))]
    InvalidContinuationFrame,

    /// HTTP status code not valid for WebSocket upgrade.
    #[error("Invalid status code: {0}")]
    #[cfg(not(target_arch = "wasm32"))]
    InvalidStatusCode(u16),

    /// Missing or invalid "Upgrade: websocket" header.
    #[error("Invalid upgrade header")]
    #[cfg(not(target_arch = "wasm32"))]
    InvalidUpgradeHeader,

    /// The server's `Sec-WebSocket-Accept` value did not match the expected
    /// digest of the client key (RFC 6455 §4.1). The handshake response may
    /// be forged or come from a non-WebSocket peer.
    #[error("Invalid Sec-WebSocket-Accept header")]
    #[cfg(not(target_arch = "wasm32"))]
    InvalidSecWebSocketAccept,

    /// Missing or invalid "Connection: upgrade" header.
    #[error("Invalid connection header")]
    #[cfg(not(target_arch = "wasm32"))]
    InvalidConnectionHeader,

    /// The server did not advertise `SETTINGS_ENABLE_CONNECT_PROTOCOL`, so
    /// the RFC 8441 extended CONNECT handshake cannot be used.
    #[error("Extended CONNECT is not supported by the server")]
    #[cfg(not(target_arch = "wasm32"))]
    ExtendedConnectUnsupported,

    /// The TLS handshake negotiated an ALPN protocol other than `h2`, so
    /// the RFC 8441 handshake cannot run on the connection.
    #[error("Unexpected ALPN protocol negotiated")]
    #[cfg(not(target_arch = "wasm32"))]
    AlpnMismatch,

    /// The server selected a `Sec-WebSocket-Protocol` value that the client
    /// did not offer (RFC 6455 §4.1).
    #[error("Invalid Sec-WebSocket-Protocol header")]
    #[cfg(not(target_arch = "wasm32"))]
    InvalidSecWebSocketProtocol,

    /// The server returned an extension/parameters the client did not offer
    /// (RFC 6455 §4.1, RFC 7692 §7).
    #[error("Invalid Sec-WebSocket-Extensions header")]
    #[cfg(not(target_arch = "wasm32"))]
    InvalidExtensions,

    /// Connection has been closed.
    #[error("Connection is closed")]
    ConnectionClosed,

    /// Close frame has invalid format.
    #[error("Invalid close frame")]
    #[cfg(not(target_arch = "wasm32"))]
    InvalidCloseFrame,

    /// Close frame contains invalid status code.
    #[error("Invalid close code")]
    #[cfg(not(target_arch = "wasm32"))]
    InvalidCloseCode,

    /// Reserved bits in frame header are not zero.
    #[error("Reserved bits are not zero")]
    #[cfg(not(target_arch = "wasm32"))]
    ReservedBitsNotZero,

    /// A frame received by a client was masked.
    ///
    /// RFC 6455 §5.1 requires the server to mask the frames it sends to the
    /// client, so a masked frame arriving at a client is a protocol
    /// violation and the connection must be failed.
    #[error("Received a masked frame from the server")]
    #[cfg(not(target_arch = "wasm32"))]
    MaskedFrameFromServer,

    /// Control frame is fragmented.
    #[error("Control frame must not be fragmented")]
    #[cfg(not(target_arch = "wasm32"))]
    ControlFrameFragmented,

    /// Ping frame exceeds 125 bytes.
    #[error("Ping frame too large")]
    #[cfg(not(target_arch = "wasm32"))]
    PingFrameTooLarge,

    /// A control frame (Close, Ping, or Pong) exceeds the 125-byte payload
    /// limit defined by RFC 6455 Section 5.5.
    #[error("Control frame payload exceeds 125 bytes")]
    #[cfg(not(target_arch = "wasm32"))]
    ControlFrameTooLarge,

    /// Frame payload exceeds configured maximum.
    #[error("Frame too large")]
    #[cfg(not(target_arch = "wasm32"))]
    FrameTooLarge,

    /// Sec-WebSocket-Version is not 13.
    #[error("Sec-Websocket-Version must be 13")]
    #[cfg(not(target_arch = "wasm32"))]
    InvalidSecWebsocketVersion,

    /// Invalid frame opcode.
    #[error("Invalid opcode (byte={0})")]
    InvalidOpCode(u8),

    /// Missing Sec-WebSocket-Key header.
    #[error("Sec-WebSocket-Key header is missing")]
    #[cfg(not(target_arch = "wasm32"))]
    MissingSecWebSocketKey,

    /// Manual fragmentation sent while auto-fragmentation is enabled.
    #[error(
        "Cannot send manual fragments (FIN=0) while auto-fragmentation (fragment_size) is enabled; use Streaming for manual control"
    )]
    #[cfg(not(target_arch = "wasm32"))]
    ConflictingFragmentation,

    /// URL scheme is not ws:// or wss://.
    #[error("Invalid http scheme")]
    InvalidHttpScheme,

    /// Received compressed frame but compression not negotiated.
    #[error("Received compressed frame on stream that doesn't support compression")]
    #[cfg(not(target_arch = "wasm32"))]
    CompressionNotSupported,

    /// URL parsing error.
    #[error(transparent)]
    UrlParseError(#[from] url::ParseError),

    /// I/O error.
    #[cfg(not(target_arch = "wasm32"))]
    #[error(transparent)]
    IoError(#[from] std::io::Error),

    /// Hyper HTTP error.
    #[cfg(not(target_arch = "wasm32"))]
    #[error(transparent)]
    HTTPError(#[from] hyper::Error),

    #[cfg(target_arch = "wasm32")]
    #[error("js value: {0:?}")]
    Js(wasm_bindgen::JsValue),
}

impl WebSocketError {
    /// Returns `true` if this is a protocol-level error (RFC 6455 violation).
    #[cfg(not(target_arch = "wasm32"))]
    pub const fn is_protocol_error(&self) -> bool {
        matches!(
            self,
            Self::InvalidFragment
                | Self::FragmentTimeout
                | Self::InvalidContinuationFrame
                | Self::InvalidCloseFrame
                | Self::InvalidCloseCode
                | Self::ReservedBitsNotZero
                | Self::ControlFrameFragmented
                | Self::PingFrameTooLarge
                | Self::ControlFrameTooLarge
                | Self::InvalidOpCode(_)
                | Self::CompressionNotSupported
        )
    }

    /// Returns `true` if this is a handshake error.
    #[cfg(not(target_arch = "wasm32"))]
    pub const fn is_handshake_error(&self) -> bool {
        matches!(
            self,
            Self::InvalidStatusCode(_)
                | Self::InvalidUpgradeHeader
                | Self::InvalidConnectionHeader
                | Self::InvalidSecWebsocketVersion
                | Self::MissingSecWebSocketKey
                | Self::InvalidHttpScheme
                | Self::ExtendedConnectUnsupported
                | Self::AlpnMismatch
        )
    }

    /// Returns `true` if the connection is closed.
    pub const fn is_closed(&self) -> bool {
        matches!(self, Self::ConnectionClosed)
    }

    /// Returns `true` if this is a data validation error (invalid UTF-8 or size limit).
    #[cfg(not(target_arch = "wasm32"))]
    pub const fn is_data_error(&self) -> bool {
        matches!(self, Self::InvalidUTF8 | Self::FrameTooLarge)
    }

    /// Returns `true` if this wraps an I/O error.
    #[cfg(not(target_arch = "wasm32"))]
    pub const fn is_io_error(&self) -> bool {
        matches!(self, Self::IoError(_))
    }

    /// Returns the underlying I/O error, if any.
    #[cfg(not(target_arch = "wasm32"))]
    pub const fn as_io_error(&self) -> Option<&std::io::Error> {
        match self {
            Self::IoError(e) => Some(e),
            _ => None,
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn error_classification_methods() {
        let io_err = std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pipe");
        let cases: &[(WebSocketError, bool, bool, bool, bool, bool)] = &[
            // (error, is_protocol, is_handshake, is_closed, is_data, is_io)
            (
                WebSocketError::InvalidOpCode(5),
                true,
                false,
                false,
                false,
                false,
            ),
            (
                WebSocketError::ReservedBitsNotZero,
                true,
                false,
                false,
                false,
                false,
            ),
            (
                WebSocketError::InvalidStatusCode(403),
                false,
                true,
                false,
                false,
                false,
            ),
            (
                WebSocketError::InvalidHttpScheme,
                false,
                true,
                false,
                false,
                false,
            ),
            (
                WebSocketError::ConnectionClosed,
                false,
                false,
                true,
                false,
                false,
            ),
            (
                WebSocketError::InvalidUTF8,
                false,
                false,
                false,
                true,
                false,
            ),
            (
                WebSocketError::FrameTooLarge,
                false,
                false,
                false,
                true,
                false,
            ),
            (
                WebSocketError::IoError(io_err),
                false,
                false,
                false,
                false,
                true,
            ),
        ];

        for (err, protocol, handshake, closed, data, io) in cases {
            assert_eq!(
                err.is_protocol_error(),
                *protocol,
                "is_protocol_error({err})"
            );
            assert_eq!(
                err.is_handshake_error(),
                *handshake,
                "is_handshake_error({err})"
            );
            assert_eq!(err.is_closed(), *closed, "is_closed({err})");
            assert_eq!(err.is_data_error(), *data, "is_data_error({err})");
            assert_eq!(err.is_io_error(), *io, "is_io_error({err})");
        }
    }

    #[test]
    fn as_io_error_returns_source_only_for_io_errors() {
        let io_err = std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out");
        let err = WebSocketError::IoError(io_err);
        assert!(err.as_io_error().is_some());

        let err = WebSocketError::InvalidHttpScheme;
        assert!(err.as_io_error().is_none());
    }
}
