//! Native WebSocket implementation for Tokio runtime.
//!
//! # Architecture Overview
//!
//! This module provides the core WebSocket implementation with two complementary APIs:
//!
//! - **[`WebSocket`]**: High-level API with automatic fragment assembly, compression, and protocol handling
//! - **[`Streaming`]**: Low-level API for manual fragment control and streaming compression
//!
//! ## WebSocket Layer Responsibilities
//!
//! The [`WebSocket`] type provides automatic handling of:
//!
//! - **Fragment assembly**: Automatically reassembles fragmented messages into complete payloads
//! - **Message compression**: Applies permessage-deflate (RFC 7692) decompression to complete messages
//! - **UTF-8 validation**: Validates text frames contain valid UTF-8 (when enabled)
//! - **Protocol control**: Handles Ping/Pong and Close frames automatically
//! - **Automatic fragmentation**: Optionally splits large outgoing messages into fragments
//!
//! ## Streaming Layer Responsibilities
//!
//! The [`Streaming`] type provides direct control over:
//!
//! - **Manual fragments**: Send and receive individual frame fragments without assembly
//! - **Streaming compression**: Compress data incrementally with partial flushes
//! - **Memory efficiency**: Process large messages without buffering entire payloads
//! - **Frame-level access**: Direct access to WebSocket frames for custom protocols
//!
//! ## Complete Architecture Stack
//!
//! ```text
//! ┌────────────────────────────────────────────────┐
//! │  Application Layer                             │
//! └──────────────────┬─────────────────────────────┘
//!                    │
//! ┌──────────────────▼─────────────────────────────┐
//! │  WebSocket Layer (automatic mode)              │
//! │  • Automatic fragment assembly                 │
//! │  • Message-level compression                   │
//! │  • UTF-8 validation for text frames            │
//! │  • Automatic Ping/Pong/Close handling          │
//! │  • Automatic fragmentation (optional)          │
//! └──────────────────┬─────────────────────────────┘
//!                    │
//!          ┌─────────▼─────────┐
//!          │  .into_streaming()│
//!          └─────────┬─────────┘
//!                    │
//! ┌──────────────────▼─────────────────────────────┐
//! │  Streaming Layer (manual mode)                 │
//! │  • Manual fragment control                     │
//! │  • Streaming compression with partial flushes  │
//! │  • Direct frame access                         │
//! │  • Memory-efficient large message handling     │
//! └──────────────────┬─────────────────────────────┘
//!                    │
//! ┌──────────────────▼─────────────────────────────┐
//! │  ReadHalf / WriteHalf                          │
//! │  • Connection state management                 │
//! │  • Buffer coordination                         │
//! └──────────────────┬─────────────────────────────┘
//!                    │
//! ┌──────────────────▼─────────────────────────────┐
//! │  Codec Layer                                   │
//! │  • Frame encoding/decoding                     │
//! │  • Masking/unmasking                           │
//! │  • Header parsing (FIN, RSV, OpCode)           │
//! └──────────────────┬─────────────────────────────┘
//!                    │
//!              Network (TCP/TLS)
//! ```
//!
//! ## Example: WebSocket Mode (Automatic)
//!
//! When receiving a compressed fragmented message with [`WebSocket`]:
//!
//! 1. **Codec**: Decodes 3 individual frames from network bytes
//!    - `Frame(Text, RSV1=1, FIN=0, payload1)`
//!    - `Frame(Continuation, RSV1=0, FIN=0, payload2)`
//!    - `Frame(Continuation, RSV1=0, FIN=1, payload3)`
//!
//! 2. **WebSocket**: Assembles and decompresses automatically
//!    - Concatenates: `payload1 + payload2 + payload3`
//!    - Decompresses the complete message
//!    - Validates UTF-8 for text frames
//!    - Returns: `Frame(Text, payload="decompressed data")`
//!
//! ## Example: Streaming Mode (Manual)
//!
//! When receiving the same message with [`Streaming`]:
//!
//! 1. **Codec**: Decodes individual frames (same as above)
//!
//! 2. **Streaming**: Returns each frame individually
//!    - Application receives: `Frame(Text, RSV1=1, FIN=0, payload1)`
//!    - Application receives: `Frame(Continuation, RSV1=0, FIN=0, payload2)`
//!    - Application receives: `Frame(Continuation, RSV1=0, FIN=1, payload3)`
//!    - Application handles assembly and decompression manually
//!
//! This allows applications to stream-decompress data as fragments arrive,
//! enabling memory-efficient processing of large messages.
//!
//! ## Use Case Selection
//!
//! **Use [`WebSocket`] when:**
//! - You want automatic protocol handling
//! - Messages fit comfortably in memory
//! - You need simple, ergonomic APIs
//!
//! **Use [`Streaming`] when:**
//! - Processing messages larger than available memory (e.g., file transfers)
//! - Implementing custom fragmentation strategies
//! - Building low-latency systems requiring frame-level control
//! - Streaming compression is needed for real-time data

mod builder;
#[cfg(feature = "h2")]
pub mod h2;
mod options;
#[cfg(feature = "proxy")]
pub mod proxy;
mod split;
pub mod streaming;
mod upgrade;

use std::{
    borrow::BorrowMut,
    collections::VecDeque,
    future::poll_fn,
    io,
    net::SocketAddr,
    pin::{Pin, pin},
    str::FromStr,
    sync::{Arc, OnceLock},
    task::{Context, Poll, ready},
    time::{Duration, Instant},
};

pub use builder::{HttpRequest, HttpRequestBuilder, WebSocketBuilder};
use bytes::Bytes;
use codec::Codec;
use compression::{Compressor, Decompressor, WebSocketExtensions};
pub use frame::{Frame, OpCode};
use futures::{SinkExt, task::AtomicWaker};
#[cfg(feature = "h2")]
pub use h2::{H2Stream, H2WebSocket, H2WebSocketBuilder};
use http_body_util::Empty;
use hyper::{Request, Response, StatusCode, header, upgrade::Upgraded};
use hyper_util::rt::TokioIo;
pub use options::{CompressionLevel, DeflateOptions, Fragmentation, Options};
#[cfg(feature = "proxy")]
pub use proxy::ProxyConfig;
pub use split::{ReadHalf, WriteHalf};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
};
use tokio_rustls::{
    TlsConnector,
    rustls::{self, pki_types::ServerName},
};
use tokio_util::codec::Framed;
pub use upgrade::UpgradeFut;
use url::Url;

// Re-exports
pub use crate::stream::MaybeTlsStream;
use crate::{Result, WebSocketError, codec, compression, frame, streaming::Streaming};

/// Type alias for WebSocket connections established via `connect`.
///
/// This is the default WebSocket type returned by [`WebSocket::connect`],
/// which handles both plain TCP and TLS connections over TCP streams.
/// Uses a boxed stream type to support both direct and proxied connections.
#[cfg(feature = "proxy")]
pub type TcpWebSocket = WebSocket<MaybeTlsStream<proxy::ProxyStream>>;
#[cfg(not(feature = "proxy"))]
pub type TcpWebSocket = WebSocket<MaybeTlsStream<TcpStream>>;

/// Type alias for server-side WebSocket connections from HTTP upgrades.
///
/// This is the WebSocket type returned by [`WebSocket::upgrade`] and [`UpgradeFut`],
/// which wraps hyper's upgraded HTTP connections.
pub type HttpWebSocket = WebSocket<HttpStream>;

#[cfg(feature = "axum")]
pub use upgrade::IncomingUpgrade;

/// The maximum allowed payload size for reading, set to 1 MiB.
///
/// Frames with a payload size larger than this limit will be rejected to ensure memory safety
/// and prevent excessively large messages from impacting performance.
pub const MAX_PAYLOAD_READ: usize = 1024 * 1024;

/// The maximum allowed read buffer size, set to 2 MiB.
///
/// When the read buffer exceeds this size, it will close the connection
/// to prevent unbounded memory growth from fragmented messages.
pub const MAX_READ_BUFFER: usize = 2 * 1024 * 1024;

/// Type alias for HTTP responses used during WebSocket upgrade.
///
/// This alias represents the HTTP response sent back to clients during a WebSocket handshake.
/// It encapsulates a response with empty body content, which is standard for WebSocket upgrades
/// as the connection transitions from HTTP to the WebSocket protocol after handshake completion.
///
/// Used in conjunction with the [`UpgradeResult`] type to provide the necessary response headers
/// for protocol switching during the WebSocket handshake process.
pub type HttpResponse = Response<Empty<Bytes>>;

/// The result type returned by WebSocket upgrade operations.
///
/// This type represents the result of a server-side WebSocket upgrade attempt, containing:
/// - An HTTP response with the appropriate WebSocket upgrade headers to send to the client
/// - A future that will resolve to a WebSocket connection once the protocol switch is complete
///
/// Both components must be handled for a successful upgrade:
/// 1. Send the HTTP response to the client
/// 2. Await the future to obtain the WebSocket connection
pub type UpgradeResult = Result<(HttpResponse, UpgradeFut)>;

/// Parameters negotiated with the client or the server.
#[derive(Debug, Default, Clone)]
pub(crate) struct Negotiation {
    pub(crate) extensions: Option<WebSocketExtensions>,
    pub(crate) compression_level: Option<CompressionLevel>,
    pub(crate) max_payload_read: usize,
    pub(crate) max_read_buffer: usize,
    pub(crate) utf8: bool,
    pub(crate) fragmentation: Option<options::Fragmentation>,
    pub(crate) max_backpressure_write_boundary: Option<usize>,
    /// The subprotocol negotiated during the handshake, if any.
    pub(crate) protocol: Option<String>,
}

impl Negotiation {
    pub(crate) fn decompressor(&self, role: Role) -> Option<Decompressor> {
        let config = self.extensions.as_ref()?;

        tracing::debug!(
            "Established decompressor for {role} with settings \
            client_no_context_takeover={} server_no_context_takeover={} \
            server_max_window_bits={:?} client_max_window_bits={:?}",
            config.client_no_context_takeover,
            config.client_no_context_takeover,
            config.server_max_window_bits,
            config.client_max_window_bits
        );

        // configure the decompressor using the assigned role and preferred flags.
        // The per-frame decompressed output is capped at `max_read_buffer` so a
        // highly-compressible payload (a "decompression bomb") cannot make a
        // small frame expand into unbounded memory.
        let mut decompressor = if role == Role::Server {
            if config.client_no_context_takeover {
                Decompressor::no_context_takeover()
            } else {
                #[cfg(feature = "zlib")]
                if let Some(Some(window_bits)) = config.client_max_window_bits {
                    Decompressor::new_with_window_bits(window_bits.max(9))
                } else {
                    Decompressor::new()
                }
                #[cfg(not(feature = "zlib"))]
                Decompressor::new()
            }
        } else {
            // client
            if config.server_no_context_takeover {
                Decompressor::no_context_takeover()
            } else {
                #[cfg(feature = "zlib")]
                if let Some(Some(window_bits)) = config.server_max_window_bits {
                    Decompressor::new_with_window_bits(window_bits)
                } else {
                    Decompressor::new()
                }
                #[cfg(not(feature = "zlib"))]
                Decompressor::new()
            }
        };
        decompressor = decompressor.with_max_output(self.max_read_buffer);
        Some(decompressor)
    }

    pub(crate) fn compressor(&self, role: Role) -> Option<Compressor> {
        let config = self.extensions.as_ref()?;

        tracing::debug!(
            "Established compressor for {role} with settings \
            client_no_context_takeover={} server_no_context_takeover={} \
            server_max_window_bits={:?} client_max_window_bits={:?}",
            config.client_no_context_takeover,
            config.client_no_context_takeover,
            config.server_max_window_bits,
            config.client_max_window_bits
        );

        let level = self.compression_level?;

        // configure the compressor using the assigned role and preferred flags.
        Some(if role == Role::Client {
            if config.client_no_context_takeover {
                Compressor::no_context_takeover(level)
            } else {
                #[cfg(feature = "zlib")]
                if let Some(Some(window_bits)) = config.client_max_window_bits {
                    Compressor::new_with_window_bits(level, window_bits)
                } else {
                    Compressor::new(level)
                }
                #[cfg(not(feature = "zlib"))]
                Compressor::new(level)
            }
        } else {
            // server
            if config.server_no_context_takeover {
                Compressor::no_context_takeover(level)
            } else {
                #[cfg(feature = "zlib")]
                if let Some(Some(window_bits)) = config.server_max_window_bits {
                    Compressor::new_with_window_bits(level, window_bits)
                } else {
                    Compressor::new(level)
                }
                #[cfg(not(feature = "zlib"))]
                Compressor::new(level)
            }
        })
    }
}

/// The role the WebSocket stream is taking.
///
/// When a server role is taken the frames will not be masked, unlike
/// the client role, in which frames are masked.
#[derive(Copy, Clone, PartialEq)]
pub enum Role {
    Server,
    Client,
}

impl std::fmt::Display for Role {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Server => write!(f, "server"),
            Self::Client => write!(f, "client"),
        }
    }
}

/// Type of context for wake operations in the WebSocket stream.
///
/// Used to distinguish between read and write operations when managing
/// task waking in the WebSocket's asynchronous I/O operations.
#[derive(Clone, Copy)]
enum ContextKind {
    /// Indicates a read operation context
    Read,
    /// Indicates a write operation context
    Write,
}

/// Manages separate wakers for read and write operations on the WebSocket stream.
#[derive(Default)]
struct WakeProxy {
    /// Waker for read operations
    read_waker: AtomicWaker,
    /// Waker for write operations
    write_waker: AtomicWaker,
}

impl futures::task::ArcWake for WakeProxy {
    fn wake_by_ref(this: &Arc<Self>) {
        this.read_waker.wake();
        this.write_waker.wake();
    }
}

impl WakeProxy {
    #[inline]
    fn set_waker(&self, kind: ContextKind, waker: &futures::task::Waker) {
        match kind {
            ContextKind::Read => {
                self.read_waker.register(waker);
            }
            ContextKind::Write => {
                self.write_waker.register(waker);
            }
        }
    }

    #[inline(always)]
    fn with_context<F, R>(self: &Arc<Self>, f: F) -> R
    where
        F: FnOnce(&mut Context<'_>) -> R,
    {
        let waker = futures::task::waker_ref(self);
        let mut cx = Context::from_waker(&waker);
        f(&mut cx)
    }
}

/// An enum representing the underlying WebSocket stream types based on the enabled features.
pub enum HttpStream {
    /// The hyper-based WebSocket stream
    Hyper(TokioIo<Upgraded>),
}

impl From<TokioIo<Upgraded>> for HttpStream {
    fn from(value: TokioIo<Upgraded>) -> Self {
        Self::Hyper(value)
    }
}

impl AsyncRead for HttpStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Hyper(stream) => pin!(stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for HttpStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::result::Result<usize, io::Error>> {
        match self.get_mut() {
            Self::Hyper(stream) => pin!(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::result::Result<(), io::Error>> {
        match self.get_mut() {
            Self::Hyper(stream) => pin!(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::result::Result<(), io::Error>> {
        match self.get_mut() {
            Self::Hyper(stream) => pin!(stream).poll_shutdown(cx),
        }
    }
}

// ================== FragmentLayer ====================

/// Bytes charged against `max_read_buffer` for every received fragment on top
/// of its payload, roughly the `Bytes` handle kept in `parts`. Without it a
/// flood of zero-length continuation frames never reaches the limit.
const FRAGMENT_OVERHEAD: usize = std::mem::size_of::<Bytes>();

pub(super) struct FragmentationState {
    started: Instant,
    opcode: OpCode,
    is_compressed: bool,
    bytes_read: usize,
    /// Number of fragments received so far, each charged `FRAGMENT_OVERHEAD`.
    fragments: usize,
    parts: VecDeque<Bytes>,
}

/// Handles fragmentation and defragmentation of WebSocket frames.
///
/// This layer is responsible for:
/// - **Outgoing fragmentation**: Breaking large frames into smaller fragments based on fragment_size
/// - **Incoming defragmentation**: Reassembling fragmented messages received from the peer
///
/// The layer is owned by WebSocket and operates independently for read and write operations.
struct FragmentLayer {
    /// Queue for outgoing fragments (from automatic fragmentation)
    outgoing_fragments: VecDeque<Frame>,
    /// Fragment accumulation for assembling incoming fragmented messages
    incoming_fragment: Option<FragmentationState>,
    /// Maximum fragment size for outgoing messages
    fragment_size: Option<usize>,
    /// Maximum buffer size for incoming fragmented messages
    max_read_buffer: usize,
    /// Timeout for receiving complete fragmented messages
    fragment_timeout: Option<Duration>,
}

impl FragmentLayer {
    /// Creates a new FragmentLayer with the given configuration.
    const fn new(
        fragment_size: Option<usize>,
        max_read_buffer: usize,
        fragment_timeout: Option<Duration>,
    ) -> Self {
        Self {
            outgoing_fragments: VecDeque::new(),
            incoming_fragment: None,
            fragment_size,
            max_read_buffer,
            fragment_timeout,
        }
    }

    /// Fragments an outgoing frame if necessary and queues the fragments.
    ///
    /// Returns an error if the user tries to manually fragment while auto-fragmentation is enabled.
    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "FragmentLayer"))]
    fn fragment_outgoing(&mut self, frame: Frame) -> Result<()> {
        // Check for invalid manual fragmentation with auto-fragmentation enabled
        if !frame.is_fin() && self.fragment_size.is_some() {
            return Err(WebSocketError::ConflictingFragmentation);
        }

        let max_fragment_size = self.fragment_size.unwrap_or(usize::MAX);
        self.outgoing_fragments
            .extend(frame.into_fragments(max_fragment_size));
        Ok(())
    }

    /// Returns the next queued outgoing fragment, if any.
    #[inline(always)]
    fn pop_outgoing_fragment(&mut self) -> Option<Frame> {
        self.outgoing_fragments.pop_front()
    }

    /// Returns true if there are pending outgoing fragments.
    #[inline(always)]
    fn has_outgoing_fragments(&self) -> bool {
        !self.outgoing_fragments.is_empty()
    }

    /// Clears any partially-received inbound fragment state.
    ///
    /// Must be called whenever the connection enters an error or closed state so
    /// the buffered `VecDeque<Bytes>` parts are released immediately instead of
    /// lingering until the whole `WebSocket` is dropped. It also guarantees that a
    /// reused `FragmentLayer` does not reject the next `Text`/`Binary` frame with
    /// `InvalidFragment` because of a half-finished message left over from a prior
    /// failure (see `assemble_incoming`).
    #[inline]
    fn reset_incoming(&mut self) {
        self.incoming_fragment = None;
    }

    /// Processes an incoming frame, handling fragmentation and reassembly.
    ///
    /// Returns:
    /// - `Ok(Some(frame))` if a complete frame is ready (either non-fragmented or fully reassembled)
    /// - `Ok(None)` if this is a fragment and we're still waiting for more
    /// - `Err` if there's a protocol violation or timeout
    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "FragmentLayer"))]
    fn assemble_incoming(&mut self, mut frame: Frame) -> Result<Option<Frame>> {
        use bytes::BufMut;

        #[cfg(test)]
        println!(
            "<<Fragmentation<< OpCode={:?} fin={} len={}",
            frame.opcode(),
            frame.is_fin(),
            frame.payload.len()
        );

        let result = match frame.opcode {
            OpCode::Text | OpCode::Binary => {
                // Check for invalid fragmentation state: a prior unfinished message is
                // still buffered. That stale state is now unrecoverable (this frame is not
                // a continuation), so clear it before reporting the protocol violation.
                if self.incoming_fragment.is_some() {
                    self.reset_incoming();
                    Err(WebSocketError::InvalidFragment)
                } else if !frame.fin {
                    // Handle fragmented messages
                    let fragmentation = FragmentationState {
                        started: Instant::now(),
                        opcode: frame.opcode,
                        is_compressed: frame.is_compressed,
                        bytes_read: frame.payload.len(),
                        fragments: 1,
                        parts: VecDeque::from([frame.payload]),
                    };
                    self.incoming_fragment = Some(fragmentation);

                    Ok(None)
                } else {
                    // Non-fragmented message - return as-is
                    Ok(Some(frame))
                }
            }
            OpCode::Continuation => {
                let mut fragment = self
                    .incoming_fragment
                    .take()
                    .ok_or_else(|| WebSocketError::InvalidFragment)?;

                fragment.bytes_read += frame.payload.len();
                fragment.fragments += 1;

                // Check buffer size. The per-fragment overhead also bounds the
                // fragment count, which payload bytes alone do not.
                let charged = fragment
                    .bytes_read
                    .saturating_add(fragment.fragments.saturating_mul(FRAGMENT_OVERHEAD));
                if charged >= self.max_read_buffer {
                    return Err(WebSocketError::FrameTooLarge);
                }

                // Check timeout
                if let Some(timeout) = self.fragment_timeout
                    && fragment.started.elapsed() > timeout
                {
                    return Err(WebSocketError::FragmentTimeout);
                }

                // An empty fragment carries no data; keeping its `Bytes` would
                // only pin a read-buffer chunk.
                if !frame.payload.is_empty() {
                    fragment.parts.push_back(frame.payload);
                }

                if frame.fin {
                    // Assemble complete message
                    frame.opcode = fragment.opcode;
                    frame.is_compressed = fragment.is_compressed;
                    frame.payload = fragment
                        .parts
                        .into_iter()
                        .fold(
                            bytes::BytesMut::with_capacity(fragment.bytes_read),
                            |mut acc, b| {
                                acc.put(b);
                                acc
                            },
                        )
                        .freeze();

                    Ok(Some(frame))
                } else {
                    self.incoming_fragment = Some(fragment);
                    Ok(None)
                }
            }
            _ => {
                // Control frames pass through unchanged
                Ok(Some(frame))
            }
        };

        // On any error, drop the partially-received fragment buffer so the connection
        // can recover and a reused FragmentLayer does not reject the next message.
        if result.is_err() {
            self.reset_incoming();
        }
        result
    }
}

// ================== WebSocket ====================

/// WebSocket stream for both clients and servers.
///
/// The [`WebSocket`] struct manages all aspects of WebSocket communication, handling
/// mandatory frames (close, ping, and pong frames) and protocol compliance checks.
/// It abstracts away details related to framing and compression, which are managed
/// by the underlying [`ReadHalf`] and [`WriteHalf`] structures.
///
/// A [`WebSocket`] instance can be created via high-level functions like [`WebSocket::connect`],
/// or through a custom stream setup with [`WebSocket::handshake`].
///
/// # Automatic Protocol Handling
///
/// The WebSocket automatically handles protocol control frames:
///
/// - **Ping frames**: When a ping frame is received, a pong response is automatically queued for
///   sending. The ping frame is **still returned to the application** via `next()` or the `Stream`
///   trait, allowing you to observe incoming pings if needed.
///
/// - **Pong frames**: Pong frames are passed through to the application without special handling.
///
/// - **Close frames**: When a close frame is received, a close response is automatically sent
///   (if not already closing). The close frame is returned to the application, and subsequent
///   reads will fail with [`WebSocketError::ConnectionClosed`].
///
/// # Compression Behavior
///
/// When compression is enabled (via [`Options::compression`]), the WebSocket automatically
/// compresses and decompresses messages according to RFC 7692 (permessage-deflate):
///
/// - **Outgoing messages**: Only complete (FIN=1) Text or Binary frames are compressed.
///   Fragmented frames (FIN=0 or Continuation frames) are **not** compressed.
///
/// - **Incoming messages**: Compressed messages are automatically decompressed after
///   fragment assembly.
///
/// # Automatic Fragmentation
///
/// When [`Options::with_max_fragment_size`] is configured, the WebSocket will automatically
/// fragment outgoing messages that exceed the specified size limit:
///
/// ```no_run
/// use futures::SinkExt;
/// use hpx_yawc::{Frame, Options, WebSocket};
///
/// # async fn example() -> hpx_yawc::Result<()> {
/// let options = Options::default().with_max_fragment_size(64 * 1024); // 64 KiB per frame
///
/// let mut ws = WebSocket::connect("wss://example.com/ws".parse()?)
///     .with_options(options)
///     .await?;
///
/// // This large message will be automatically split into multiple frames
/// let large_message = vec![0u8; 200_000]; // 200 KB
/// ws.send(Frame::binary(large_message)).await?;
/// # Ok(())
/// # }
/// ```
///
/// **Important**: Automatic fragmentation only applies to uncompressed messages. If compression
/// is enabled, the message is compressed first as a single unit, and only the compressed output
/// may be fragmented if it exceeds the size limit.
///
/// # Manual Fragmentation with Streaming
///
/// `WebSocket` automatically handles fragmentation and reassembly. If you need **manual control**
/// over individual fragments (e.g., for streaming large files or custom fragmentation logic),
/// convert the `WebSocket` to a [`Streaming`] connection:
///
/// ```no_run
/// use futures::SinkExt;
/// use hpx_yawc::{Frame, WebSocket};
///
/// # async fn example() -> hpx_yawc::Result<()> {
/// let ws = WebSocket::connect("wss://example.com/ws".parse()?).await?;
///
/// // Convert to Streaming for manual fragment control
/// let mut streaming = ws.into_streaming();
///
/// // Manually send fragments
/// streaming
///     .send(Frame::text("Hello ").with_fin(false))
///     .await?;
/// streaming
///     .send(Frame::continuation("World").with_fin(false))
///     .await?;
/// streaming.send(Frame::continuation("!")).await?;
/// # Ok(())
/// # }
/// ```
///
/// **Important**: Attempting to send manual fragments (frames with `FIN=0`) through `WebSocket`
/// while automatic fragmentation is enabled will return an error. Use [`Streaming`] for manual fragmentation.
///
/// See [`examples/streaming.rs`](https://github.com/infinitefield/yawc/blob/master/examples/streaming.rs)
/// for a complete example of manual fragment control for streaming large files.
///
/// # Connecting
/// To establish a WebSocket connection as a client:
/// ```no_run
/// use futures::StreamExt;
/// use hpx_yawc::{WebSocket, frame::OpCode};
/// use tokio::net::TcpStream;
///
/// #[tokio::main]
/// async fn main() -> eyre::Result<()> {
///     let ws = WebSocket::connect("wss://echo.websocket.org".parse()?).await?;
///     // Use `ws` for WebSocket communication
///     Ok(())
/// }
/// ```
pub struct WebSocket<S> {
    streaming: Streaming<S>,
    check_utf8: bool,
    /// Handles fragmentation and defragmentation of frames
    fragment_layer: FragmentLayer,
    /// Negotiated permessage-deflate extensions from the handshake response.
    /// `Some` if the server accepted compression, `None` otherwise.
    negotiated_extensions: Option<WebSocketExtensions>,
    /// The subprotocol negotiated during the handshake, if any.
    negotiated_protocol: Option<String>,
}

impl WebSocket<MaybeTlsStream<TcpStream>> {
    /// Establishes a WebSocket connection to the specified `url`.
    ///
    /// This asynchronous function supports both `ws://` (non-secure) and `wss://` (secure) schemes.
    ///
    /// # Parameters
    /// - `url`: The WebSocket URL to connect to.
    ///
    /// # Returns
    /// A `WebSocketBuilder` that can be further configured before establishing the connection.
    ///
    /// # Examples
    /// ```no_run
    /// use hpx_yawc::WebSocket;
    ///
    /// #[tokio::main]
    /// async fn main() -> hpx_yawc::Result<()> {
    ///     let ws = WebSocket::connect("wss://echo.websocket.org".parse()?).await?;
    ///     Ok(())
    /// }
    /// ```
    pub fn connect(url: Url) -> WebSocketBuilder {
        WebSocketBuilder::new(url)
    }

    pub(crate) async fn connect_priv(
        url: Url,
        tcp_address: Option<SocketAddr>,
        connector: Option<TlsConnector>,
        options: Options,
        builder: HttpRequestBuilder,
        #[cfg(feature = "proxy")] proxy: Option<proxy::ProxyConfig>,
    ) -> Result<TcpWebSocket> {
        let host = url
            .host()
            .ok_or_else(|| WebSocketError::InvalidHttpScheme)?
            .to_string();

        let port = url
            .port_or_known_default()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "URL has no port"))?;

        let _ = options.no_delay; // ponytail: no_delay set after connection

        #[cfg(feature = "proxy")]
        if let Some(proxy_config) = &proxy {
            let tcp_stream = proxy::connect_through_proxy(proxy_config, &host, port).await?;

            let stream = match url.scheme() {
                "ws" => MaybeTlsStream::Plain(tcp_stream),
                "wss" => {
                    let connector = match connector {
                        Some(connector) => connector,
                        None => tls_connector()?.clone(),
                    };
                    let domain = tls_server_name(&host)?;
                    MaybeTlsStream::Tls(connector.connect(domain, tcp_stream).await?)
                }
                _ => return Err(WebSocketError::InvalidHttpScheme),
            };

            return WebSocket::handshake_with_request(url, stream, options, builder).await;
        }

        #[cfg(feature = "proxy")]
        let tcp_stream: proxy::ProxyStream = {
            let s = if let Some(tcp_address) = tcp_address {
                TcpStream::connect(tcp_address).await?
            } else {
                TcpStream::connect(format!("{host}:{port}")).await?
            };
            let _ = s.set_nodelay(options.no_delay);
            Box::new(s)
        };
        #[cfg(not(feature = "proxy"))]
        let tcp_stream = {
            let s = if let Some(tcp_address) = tcp_address {
                TcpStream::connect(tcp_address).await?
            } else {
                TcpStream::connect(format!("{host}:{port}")).await?
            };
            let _ = s.set_nodelay(options.no_delay);
            s
        };

        let stream = match url.scheme() {
            "ws" => MaybeTlsStream::Plain(tcp_stream),
            "wss" => {
                let connector = match connector {
                    Some(connector) => connector,
                    None => tls_connector()?.clone(),
                };
                let domain = tls_server_name(&host)?;

                MaybeTlsStream::Tls(connector.connect(domain, tcp_stream).await?)
            }
            _ => return Err(WebSocketError::InvalidHttpScheme),
        };

        WebSocket::handshake_with_request(url, stream, options, builder).await
    }
}

impl<S> WebSocket<S>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    /// Performs a WebSocket handshake over an existing connection.
    ///
    /// This is a lower-level API that allows you to perform a WebSocket handshake
    /// on an already established I/O stream (such as a TcpStream or TLS stream).
    /// For most use cases, prefer using [`WebSocket::connect`] which handles both
    /// connection establishment and handshake automatically.
    ///
    /// # Arguments
    ///
    /// * `url` - The WebSocket URL (used for generating handshake headers)
    /// * `io` - An existing I/O stream that implements AsyncRead + AsyncWrite
    /// * `options` - WebSocket configuration options
    ///
    /// # Example
    ///
    /// ```no_run
    /// use hpx_yawc::{Options, WebSocket};
    /// use tokio::net::TcpStream;
    ///
    /// #[tokio::main]
    /// async fn main() -> hpx_yawc::Result<()> {
    ///     // Establish your own TCP connection
    ///     let stream = TcpStream::connect("example.com:80").await?;
    ///
    ///     // Parse the WebSocket URL
    ///     let url = "ws://example.com/socket".parse()?;
    ///
    ///     // Perform the WebSocket handshake over the existing stream
    ///     let ws = WebSocket::handshake(url, stream, Options::default()).await?;
    ///
    ///     // Now you can use the WebSocket connection
    ///     // ws.send(...).await?;
    ///
    ///     Ok(())
    /// }
    /// ```
    ///
    /// # Use Cases
    ///
    /// Use this function when you need to:
    /// - Use a custom connection method (e.g., SOCKS proxy, custom DNS resolution)
    /// - Reuse an existing stream or connection
    /// - Implement custom connection logic before the WebSocket handshake
    ///
    /// For adding custom headers to the handshake request, use
    /// [`WebSocket::handshake_with_request`] instead.
    pub async fn handshake(url: Url, io: S, options: Options) -> Result<WebSocket<S>> {
        Self::handshake_with_request(url, io, options, HttpRequest::builder()).await
    }

    /// Performs a WebSocket handshake with a customizable HTTP request.
    ///
    /// This is similar to [`WebSocket::handshake`] but allows you to customize
    /// the HTTP upgrade request by providing your own [`HttpRequestBuilder`].
    /// This is useful when you need to add custom headers (e.g., authentication
    /// tokens, API keys, or other metadata) to the handshake request.
    ///
    /// # Arguments
    ///
    /// * `url` - The WebSocket URL (used for generating handshake headers)
    /// * `io` - An existing I/O stream that implements AsyncRead + AsyncWrite
    /// * `options` - WebSocket configuration options
    /// * `builder` - An HTTP request builder for customizing the handshake request
    ///
    /// # Example
    ///
    /// ```no_run
    /// use hpx_yawc::{HttpRequest, Options, WebSocket};
    /// use tokio::net::TcpStream;
    ///
    /// #[tokio::main]
    /// async fn main() -> hpx_yawc::Result<()> {
    ///     // Establish your own TCP connection
    ///     let stream = TcpStream::connect("example.com:80").await?;
    ///
    ///     // Parse the WebSocket URL
    ///     let url = "ws://example.com/socket".parse()?;
    ///
    ///     // Create a custom HTTP request with authentication headers
    ///     let request = HttpRequest::builder()
    ///         .header("Authorization", "Bearer my-secret-token")
    ///         .header("X-Custom-Header", "custom-value");
    ///
    ///     // Perform the WebSocket handshake with custom headers
    ///     let ws =
    ///         WebSocket::handshake_with_request(url, stream, Options::default(), request).await?;
    ///
    ///     // Now you can use the WebSocket connection
    ///     // ws.send(...).await?;
    ///
    ///     Ok(())
    /// }
    /// ```
    ///
    /// # Use Cases
    ///
    /// Use this function when you need to:
    /// - Add authentication headers to the handshake request
    /// - Include custom metadata or API keys
    /// - Control the exact HTTP request sent during the WebSocket upgrade
    /// - Combine custom connection logic with custom headers
    pub async fn handshake_with_request(
        url: Url,
        io: S,
        options: Options,
        mut builder: HttpRequestBuilder,
    ) -> Result<WebSocket<S>> {
        if !builder
            .headers_ref()
            .map(|h| h.contains_key(header::HOST))
            .unwrap_or(false)
        {
            let host = url
                .host()
                .ok_or(WebSocketError::InvalidHttpScheme)?
                .to_string();

            let is_port_defined = url.port().is_some();
            let port = url
                .port_or_known_default()
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "URL has no port"))?;
            let host_header = if is_port_defined {
                format!("{host}:{port}")
            } else {
                host
            };

            builder = builder.header(header::HOST, host_header.as_str());
        }

        let target_url = &url[url::Position::BeforePath..];

        // Retain the client key so the handshake response's
        // `Sec-WebSocket-Accept` can be verified (RFC 6455 §4.1).
        let ws_key = generate_key();

        let mut req = builder
            .method("GET")
            .uri(target_url)
            .header(header::UPGRADE, "websocket")
            .header(header::CONNECTION, "upgrade")
            .header(header::SEC_WEBSOCKET_KEY, ws_key.as_str())
            .header(header::SEC_WEBSOCKET_VERSION, "13")
            .body(Empty::<Bytes>::new())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;

        if let Some(compression) = options.compression.as_ref() {
            let extensions = WebSocketExtensions::from(compression);
            let header_value =
                extensions
                    .to_string()
                    .parse()
                    .map_err(|e: header::InvalidHeaderValue| {
                        io::Error::new(io::ErrorKind::InvalidInput, e.to_string())
                    })?;
            req.headers_mut()
                .insert(header::SEC_WEBSOCKET_EXTENSIONS, header_value);
        }

        // Offer the configured subprotocols (RFC 6455 §4.1). The values are
        // sent in preference order.
        if !options.protocols.is_empty() {
            let offered = options.protocols.join(", ");
            let header_value = offered.parse().map_err(|e: header::InvalidHeaderValue| {
                io::Error::new(io::ErrorKind::InvalidInput, e.to_string())
            })?;
            req.headers_mut()
                .insert(header::SEC_WEBSOCKET_PROTOCOL, header_value);
        }

        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(io)).await?;

        #[cfg(not(feature = "smol"))]
        tokio::spawn(async move {
            if let Err(err) = conn.with_upgrades().await {
                tracing::error!("upgrading connection: {:?}", err);
            }
        });

        #[cfg(feature = "smol")]
        smol::spawn(async move {
            if let Err(err) = conn.with_upgrades().await {
                tracing::error!("upgrading connection: {:?}", err);
            }
        })
        .detach();

        let mut response = sender.send_request(req).await?;
        let negotiated = verify(response.status(), response.headers(), options, &ws_key)?;

        let upgraded = hyper::upgrade::on(&mut response).await?;
        let parts = upgraded.downcast::<TokioIo<S>>().map_err(|_| {
            std::io::Error::other("websocket upgrade produced an unexpected stream type")
        })?;

        // Extract the original stream and any leftover read buffer
        let stream = parts.io.into_inner();
        let read_buf = parts.read_buf;

        Ok(WebSocket::new(Role::Client, stream, read_buf, negotiated))
    }
}

/// The client half of an opening handshake whose HTTP exchange another HTTP
/// client carries.
///
/// [`WebSocket::connect`] dials its own connection and sends the upgrade
/// request itself. An HTTP client with its own transport (proxies, TLS
/// settings, DNS, timeouts) can send the handshake request instead: it adds
/// [`ClientHandshake::http1_headers`] to a `GET` request (or, for RFC 8441,
/// [`ClientHandshake::http2_headers`] to an extended `CONNECT`), checks the
/// response head with [`ClientHandshake::verify_http1`] (or
/// [`ClientHandshake::verify_http2`]), and wraps the upgraded stream with
/// [`VerifiedHandshake::into_websocket`]. The checks are the ones
/// [`WebSocket::connect`] applies.
#[derive(Clone)]
pub struct ClientHandshake {
    /// The `Sec-WebSocket-Key` of an HTTP/1.1 upgrade request.
    key: String,
    options: Options,
}

impl std::fmt::Debug for ClientHandshake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientHandshake").finish_non_exhaustive()
    }
}

impl ClientHandshake {
    /// Starts a handshake with a fresh `Sec-WebSocket-Key`.
    pub fn new(options: Options) -> Self {
        Self {
            key: generate_key(),
            options,
        }
    }

    /// Returns the headers of an HTTP/1.1 upgrade request (RFC 6455 §4.1).
    ///
    /// They are `Upgrade`, `Connection`, `Sec-WebSocket-Key` and
    /// `Sec-WebSocket-Version`, plus `Sec-WebSocket-Extensions` and
    /// `Sec-WebSocket-Protocol` when the options offer compression or
    /// subprotocols. The request method must be `GET`.
    pub fn http1_headers(&self) -> Result<hyper::HeaderMap> {
        let mut headers = offer_headers(&self.options)?;
        headers.insert(
            header::UPGRADE,
            header::HeaderValue::from_static("websocket"),
        );
        headers.insert(
            header::CONNECTION,
            header::HeaderValue::from_static("upgrade"),
        );
        let key = self.key.parse().map_err(|e: header::InvalidHeaderValue| {
            io::Error::new(io::ErrorKind::InvalidInput, e.to_string())
        })?;
        headers.insert(header::SEC_WEBSOCKET_KEY, key);
        Ok(headers)
    }

    /// Returns the headers of an RFC 8441 extended `CONNECT` request.
    ///
    /// They are `Sec-WebSocket-Version`, plus `Sec-WebSocket-Extensions` and
    /// `Sec-WebSocket-Protocol` when the options offer compression or
    /// subprotocols. The caller sends them with `:method = CONNECT` and
    /// `:protocol = websocket`.
    #[cfg(feature = "h2")]
    pub fn http2_headers(&self) -> Result<hyper::HeaderMap> {
        offer_headers(&self.options)
    }

    /// Checks the response head of an HTTP/1.1 upgrade request.
    ///
    /// The status must be `101 Switching Protocols`, with `Upgrade:
    /// websocket`, `Connection: Upgrade` and the `Sec-WebSocket-Accept` value
    /// of this handshake's key. A selected subprotocol must be one that was
    /// offered.
    pub fn verify_http1(
        self,
        status: StatusCode,
        headers: &hyper::HeaderMap,
    ) -> Result<VerifiedHandshake> {
        verify(status, headers, self.options, &self.key)
            .map(|negotiation| VerifiedHandshake { negotiation })
    }

    /// Checks the response head of an RFC 8441 extended `CONNECT` request.
    ///
    /// Any `2xx` status establishes the stream. A selected subprotocol must
    /// be one that was offered.
    #[cfg(feature = "h2")]
    pub fn verify_http2(
        self,
        status: StatusCode,
        headers: &hyper::HeaderMap,
    ) -> Result<VerifiedHandshake> {
        let (protocol, extensions) = h2::verify_connect_response(status, headers, &self.options)?;
        Ok(VerifiedHandshake {
            negotiation: h2::connect_negotiation(self.options, protocol, extensions),
        })
    }
}

/// A client handshake whose response passed verification.
pub struct VerifiedHandshake {
    negotiation: Negotiation,
}

impl std::fmt::Debug for VerifiedHandshake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifiedHandshake").finish_non_exhaustive()
    }
}

impl VerifiedHandshake {
    /// Wraps the upgraded stream as a client WebSocket.
    ///
    /// `io` must start at the first byte after the response head.
    pub fn into_websocket<S>(self, io: S) -> WebSocket<S>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        WebSocket::new(Role::Client, io, Bytes::new(), self.negotiation)
    }
}

/// The headers that offer the protocol version, the compression extension
/// and the subprotocols; both handshake flavours send them.
fn offer_headers(options: &Options) -> Result<hyper::HeaderMap> {
    let mut headers = hyper::HeaderMap::new();
    headers.insert(
        header::SEC_WEBSOCKET_VERSION,
        header::HeaderValue::from_static("13"),
    );

    if let Some(compression) = options.compression.as_ref() {
        let value = WebSocketExtensions::from(compression)
            .to_string()
            .parse()
            .map_err(|e: header::InvalidHeaderValue| {
                io::Error::new(io::ErrorKind::InvalidInput, e.to_string())
            })?;
        headers.insert(header::SEC_WEBSOCKET_EXTENSIONS, value);
    }

    if !options.protocols.is_empty() {
        let value =
            options
                .protocols
                .join(", ")
                .parse()
                .map_err(|e: header::InvalidHeaderValue| {
                    io::Error::new(io::ErrorKind::InvalidInput, e.to_string())
                })?;
        headers.insert(header::SEC_WEBSOCKET_PROTOCOL, value);
    }

    Ok(headers)
}

impl WebSocket<HttpStream> {
    // ================== Server ====================

    /// Upgrades an HTTP connection to a WebSocket one.
    pub fn upgrade<B>(request: impl BorrowMut<Request<B>>) -> UpgradeResult {
        Self::upgrade_with_options(request, Options::default())
    }

    /// Attempts to upgrade an incoming `hyper::Request` to a WebSocket connection with customizable options.
    pub fn upgrade_with_options<B>(
        mut request: impl BorrowMut<Request<B>>,
        options: Options,
    ) -> UpgradeResult {
        let request = request.borrow_mut();

        let key = request
            .headers()
            .get(header::SEC_WEBSOCKET_KEY)
            .ok_or(WebSocketError::MissingSecWebSocketKey)?;

        if request
            .headers()
            .get(header::SEC_WEBSOCKET_VERSION)
            .map(|v| v.as_bytes())
            != Some(b"13")
        {
            return Err(WebSocketError::InvalidSecWebsocketVersion);
        }

        let maybe_compression = request
            .headers()
            .get(header::SEC_WEBSOCKET_EXTENSIONS)
            .and_then(|h| h.to_str().ok())
            .map(WebSocketExtensions::from_str)
            .and_then(std::result::Result::ok);

        // RFC 6455 §4.1: the server selects one of the subprotocols the
        // client offered. The first server-supported protocol that the
        // client also offered wins.
        let client_protocols = request
            .headers()
            .get(header::SEC_WEBSOCKET_PROTOCOL)
            .and_then(|h| h.to_str().ok())
            .map(|value| {
                value
                    .split(',')
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        let selected_protocol = select_protocol(&options.protocols, &client_protocols);

        let mut response = Response::builder()
            .status(hyper::StatusCode::SWITCHING_PROTOCOLS)
            .header(hyper::header::CONNECTION, "upgrade")
            .header(hyper::header::UPGRADE, "websocket")
            .header(
                header::SEC_WEBSOCKET_ACCEPT,
                upgrade::sec_websocket_protocol(key.as_bytes()),
            )
            .body(Empty::new())
            .map_err(|e| {
                io::Error::new(io::ErrorKind::InvalidInput, format!("build response: {e}"))
            })?;

        if let Some(selected) = selected_protocol.as_deref() {
            let header_value = selected.parse().map_err(|e: header::InvalidHeaderValue| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("subprotocol header: {e}"),
                )
            })?;
            response
                .headers_mut()
                .insert(header::SEC_WEBSOCKET_PROTOCOL, header_value);
        }

        let extensions = if let Some(client_compression) = maybe_compression {
            if let Some(server_compression) = options.compression.as_ref() {
                let offer = server_compression.merge(&client_compression);

                let header_value =
                    offer
                        .to_string()
                        .parse()
                        .map_err(|e: header::InvalidHeaderValue| {
                            io::Error::new(
                                io::ErrorKind::InvalidInput,
                                format!("extension header: {e}"),
                            )
                        })?;
                response
                    .headers_mut()
                    .insert(header::SEC_WEBSOCKET_EXTENSIONS, header_value);

                Some(offer)
            } else {
                None
            }
        } else {
            None
        };

        let max_read_buffer = options.max_read_buffer.unwrap_or(
            options
                .max_payload_read
                .map(|payload_read| payload_read * 2)
                .unwrap_or(MAX_READ_BUFFER),
        );

        let stream = UpgradeFut {
            inner: hyper::upgrade::on(request),
            negotiation: Some(Negotiation {
                extensions,
                compression_level: options
                    .compression
                    .as_ref()
                    .map(|compression| compression.level),
                max_payload_read: options.max_payload_read.unwrap_or(MAX_PAYLOAD_READ),
                max_read_buffer,
                utf8: options.check_utf8,
                fragmentation: options.fragmentation.clone(),
                max_backpressure_write_boundary: options.max_backpressure_write_boundary,
                protocol: selected_protocol,
            }),
        };

        Ok((response, stream))
    }
}

// ======== Generic WebSocket implementation =============

impl<S> WebSocket<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    /// Splits the [`WebSocket`] into its low-level components for advanced usage.
    ///
    /// The returned [`ReadHalf`] and [`WriteHalf`] do not share mutable state, but the
    /// caller is responsible for maintaining WebSocket protocol invariants when driving
    /// the framed stream directly.
    pub fn split_stream(self) -> (Framed<S, Codec>, ReadHalf, WriteHalf) {
        self.streaming.split_stream()
    }

    /// Converts this `WebSocket` into a [`Streaming`] connection for manual fragment control.
    ///
    /// Use this when you need direct control over WebSocket frame fragmentation without
    /// automatic reassembly or fragmentation. This is useful for:
    /// - Streaming large files incrementally without loading them in memory
    /// - Implementing custom fragmentation strategies
    /// - Processing fragments as they arrive for low-latency applications
    /// - Fine-grained control over compression boundaries
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use futures::SinkExt;
    /// use hpx_yawc::{Frame, WebSocket};
    ///
    /// # async fn example() -> hpx_yawc::Result<()> {
    /// let ws = WebSocket::connect("wss://example.com/ws".parse()?).await?;
    /// let mut streaming = ws.into_streaming();
    ///
    /// // Send fragments manually
    /// streaming
    ///     .send(Frame::text("Part 1").with_fin(false))
    ///     .await?;
    /// streaming.send(Frame::continuation("Part 2")).await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// See [`Streaming`] documentation and
    /// [`examples/streaming.rs`](https://github.com/infinitefield/yawc/blob/master/examples/streaming.rs)
    /// for more details.
    pub fn into_streaming(self) -> Streaming<S> {
        self.streaming
    }

    /// Polls for the next frame in the WebSocket stream.
    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "WebSocket"))]
    pub fn poll_next_frame(&mut self, cx: &mut Context<'_>) -> Poll<Result<Frame>> {
        loop {
            let frame = match ready!(self.streaming.poll_next_frame(cx)) {
                Ok(frame) => frame,
                // Connection closed or transport error: drop any partially-received
                // fragment so a subsequent reconnect does not inherit stale state.
                Err(e) => {
                    self.fragment_layer.reset_incoming();
                    return Poll::Ready(Err(e));
                }
            };
            match self.on_frame(frame) {
                Ok(Some(ok)) => break Poll::Ready(Ok(ok)),
                Ok(None) => continue,
                // `on_frame` already clears the fragment buffer on error; propagate.
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
    }

    /// Asynchronously retrieves the next frame from the WebSocket stream.
    pub async fn next_frame(&mut self) -> Result<Frame> {
        poll_fn(|cx| self.poll_next_frame(cx)).await
    }

    /// Creates a new WebSocket from an existing stream.
    ///
    /// The `read_buf` parameter should contain any bytes that were read from the stream
    /// during the HTTP upgrade but weren't consumed (leftover data after the HTTP response).
    pub(crate) fn new(role: Role, stream: S, read_buf: Bytes, opts: Negotiation) -> Self {
        Self {
            streaming: Streaming::new(role, stream, read_buf, &opts),
            check_utf8: opts.utf8,
            fragment_layer: FragmentLayer::new(
                opts.fragmentation.as_ref().and_then(|f| f.fragment_size),
                opts.max_read_buffer,
                opts.fragmentation.as_ref().and_then(|f| f.timeout),
            ),
            negotiated_extensions: opts.extensions,
            negotiated_protocol: opts.protocol,
        }
    }

    /// Returns `true` if the server accepted the permessage-deflate compression
    /// extension during the WebSocket handshake.
    ///
    /// When compression is requested via [`Options::compression`], the client sends
    /// `Sec-WebSocket-Extensions: permessage-deflate` in the handshake request.
    /// If the server supports and accepts compression, it echoes the header back.
    /// This method reports the negotiated result.
    ///
    /// Returns `false` if compression was not requested or the server did not accept it.
    #[inline]
    pub const fn compression_accepted(&self) -> bool {
        self.negotiated_extensions.is_some()
    }

    /// Returns the WebSocket subprotocol negotiated during the handshake.
    ///
    /// When the client offers subprotocols through
    /// [`Options::with_protocols`], the server selects one of them and
    /// echoes it in the `Sec-WebSocket-Protocol` response header. This
    /// method returns the selected value.
    ///
    /// Returns `None` when no subprotocol was offered, or when the server
    /// declined to select one.
    #[inline]
    pub fn protocol(&self) -> Option<&str> {
        self.negotiated_protocol.as_deref()
    }

    /// Moves every queued outgoing fragment into the streaming layer.
    fn poll_send_fragments(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        while self.fragment_layer.has_outgoing_fragments() {
            // We need to call `poll_ready` before calling `start_send` since the user
            // might be under certain backpressure constraints
            ready!(self.streaming.poll_ready_unpin(cx))?;
            let Some(fragment) = self.fragment_layer.pop_outgoing_fragment() else {
                break;
            };
            self.streaming.start_send_unpin(fragment)?;
        }
        Poll::Ready(Ok(()))
    }

    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "WebSocket"))]
    fn on_frame(&mut self, frame: Frame) -> Result<Option<Frame>> {
        let frame = match self.fragment_layer.assemble_incoming(frame)? {
            Some(frame) => frame,
            None => return Ok(None), // Still waiting for more fragments
        };

        if frame.opcode == OpCode::Text && self.check_utf8 {
            // Use simdutf8 on native targets (non-optional since the `simd`
            // feature gate was removed). simdutf8 dispatches to SIMD
            // acceleration (SSE4.2/AVX2 on x86_64, NEON on aarch64) when
            // available and falls back to a scalar SIMD-shaped loop otherwise,
            // typically outperforming stdlib `from_utf8` on larger payloads.
            // On wasm32 simdutf8 is not available, so fall back to stdlib.
            #[cfg(not(target_arch = "wasm32"))]
            if simdutf8::basic::from_utf8(&frame.payload).is_err() {
                return Err(WebSocketError::InvalidUTF8);
            }
            #[cfg(target_arch = "wasm32")]
            if std::str::from_utf8(&frame.payload).is_err() {
                return Err(WebSocketError::InvalidUTF8);
            }
        }

        Ok(Some(frame))
    }
}

impl<S> futures::Stream for WebSocket<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    type Item = Frame;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match ready!(this.poll_next_frame(cx)) {
            Ok(ok) => Poll::Ready(Some(ok)),
            Err(_) => Poll::Ready(None),
        }
    }
}

impl<S> futures::Sink<Frame> for WebSocket<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    type Error = WebSocketError;

    fn poll_ready(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::result::Result<(), Self::Error>> {
        let this = self.get_mut();
        // Hand the previous message's fragments down first: otherwise every
        // `start_send` only grows the queue and backpressure never applies.
        ready!(this.poll_send_fragments(cx))?;
        this.streaming.poll_ready_unpin(cx)
    }

    fn start_send(self: Pin<&mut Self>, item: Frame) -> std::result::Result<(), Self::Error> {
        let this = self.get_mut();
        this.fragment_layer.fragment_outgoing(item)?;
        Ok(())
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::result::Result<(), Self::Error>> {
        let this = self.get_mut();

        // First, send all queued fragments to WriteHalf
        ready!(this.poll_send_fragments(cx))?;

        // Then flush WriteHalf
        this.streaming.poll_flush_unpin(cx)
    }

    fn poll_close(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::result::Result<(), Self::Error>> {
        let this = self.get_mut();
        // Queued frames go out before the Close frame, which ends the stream.
        ready!(this.poll_send_fragments(cx))?;
        this.streaming.poll_close_unpin(cx)
    }
}

// ================ Helper functions ====================

/// Compute the expected `Sec-WebSocket-Accept` value for a client key.
///
/// Delegates to the same digest the server side uses
/// (`base64(SHA1(key || GUID))`, RFC 6455 §4.2.1) so client verification and
/// server generation can never drift apart.
#[must_use]
fn expected_accept(key: &str) -> String {
    upgrade::sec_websocket_protocol(key.as_bytes())
}

fn verify(
    status: StatusCode,
    headers: &hyper::HeaderMap,
    options: Options,
    key: &str,
) -> Result<Negotiation> {
    if status != StatusCode::SWITCHING_PROTOCOLS {
        return Err(WebSocketError::InvalidStatusCode(status.as_u16()));
    }

    let compression_level = options.compression.as_ref().map(|opts| opts.level);

    if !headers
        .get(header::UPGRADE)
        .and_then(|h| h.to_str().ok())
        .map(|h| h.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false)
    {
        return Err(WebSocketError::InvalidUpgradeHeader);
    }

    if !headers
        .get(header::CONNECTION)
        .and_then(|h| h.to_str().ok())
        .map(|h| h.eq_ignore_ascii_case("Upgrade"))
        .unwrap_or(false)
    {
        return Err(WebSocketError::InvalidConnectionHeader);
    }

    // RFC 6455 §4.1: the client MUST verify that `Sec-WebSocket-Accept`
    // matches the digest of the sent key. Without this check any HTTP
    // endpoint (or an injected/cached 101 response) can complete the
    // handshake and receive WebSocket frames from a non-WebSocket peer.
    let accept_ok = headers
        .get(header::SEC_WEBSOCKET_ACCEPT)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|accept| accept == expected_accept(key));
    if !accept_ok {
        return Err(WebSocketError::InvalidSecWebSocketAccept);
    }

    let extensions = match headers
        .get(header::SEC_WEBSOCKET_EXTENSIONS)
        .and_then(|h| h.to_str().ok())
    {
        Some(value) => {
            let offered = options
                .compression
                .as_ref()
                .ok_or(WebSocketError::InvalidExtensions)?;
            let offered = WebSocketExtensions::from(offered);
            let parsed = WebSocketExtensions::from_str(value)
                .map_err(|_| WebSocketError::InvalidExtensions)?;
            // A server MUST NOT select an extension or parameter the client
            // did not offer (RFC 6455 §4.1, RFC 7692 §7).
            if parsed.server_max_window_bits.is_some() && offered.server_max_window_bits.is_none() {
                return Err(WebSocketError::InvalidExtensions);
            }
            if parsed.client_max_window_bits.is_some() && offered.client_max_window_bits.is_none() {
                return Err(WebSocketError::InvalidExtensions);
            }
            Some(parsed)
        }
        None => None,
    };

    // RFC 6455 §4.1: the server may select one of the offered subprotocols.
    // A server that selects a protocol the client did not offer must fail
    // the connection.
    let selected_protocol = headers
        .get(header::SEC_WEBSOCKET_PROTOCOL)
        .and_then(|h| h.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);

    if let Some(selected) = selected_protocol.as_deref()
        && !options
            .protocols
            .iter()
            .any(|offered| offered.eq_ignore_ascii_case(selected))
    {
        return Err(WebSocketError::InvalidSecWebSocketProtocol);
    }

    let max_read_buffer = options.max_read_buffer.unwrap_or(
        options
            .max_payload_read
            .map(|payload_read| payload_read * 2)
            .unwrap_or(MAX_READ_BUFFER),
    );

    Ok(Negotiation {
        extensions,
        compression_level,
        max_payload_read: options.max_payload_read.unwrap_or(MAX_PAYLOAD_READ),
        max_read_buffer,
        utf8: options.check_utf8,
        fragmentation: options.fragmentation.clone(),
        max_backpressure_write_boundary: options.max_backpressure_write_boundary,
        protocol: selected_protocol,
    })
}

fn generate_key() -> String {
    let input: [u8; 16] = rand::random();
    base64_simd::STANDARD.encode_to_string(&input[..])
}

/// Returns the TLS server name for a URL host.
///
/// Both `Url::host_str` and `url::Host`'s `Display` keep the brackets around
/// an IPv6 literal, which `ServerName` rejects; they belong only in a
/// `host:port` authority.
fn tls_server_name(host: &str) -> io::Result<ServerName<'static>> {
    let bare = host
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(host);
    ServerName::try_from(bare.to_owned())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid dnsname"))
}

/// Selects the WebSocket subprotocol to use for a handshake (RFC 6455 §4.1).
///
/// The first entry of `supported` that the peer also offered wins. The
/// comparison is case-insensitive, as subprotocol tokens are.
fn select_protocol(supported: &[String], offered: &[String]) -> Option<String> {
    supported
        .iter()
        .find(|candidate| {
            offered
                .iter()
                .any(|offer| offer.eq_ignore_ascii_case(candidate))
        })
        .cloned()
}

/// Creates a TLS connector with root certificates for secure WebSocket connections.
///
/// The connector is built once and cached. A missing crypto provider is a
/// configuration error, so it is reported to the caller instead of panicking
/// inside the initializer.
static TLS_CONNECTOR: OnceLock<std::result::Result<TlsConnector, String>> = OnceLock::new();

fn tls_connector() -> std::result::Result<&'static TlsConnector, WebSocketError> {
    let result = TLS_CONNECTOR.get_or_init(|| build_tls_connector(vec!["http/1.1".into()]));

    match result {
        Ok(connector) => Ok(connector),
        Err(message) => Err(WebSocketError::IoError(std::io::Error::other(
            message.clone(),
        ))),
    }
}

/// TLS connector used for `https://` proxy endpoints.
///
/// The tunnel to the proxy is secured with TLS, but the CONNECT request
/// inside that session is plain HTTP/1.1, so no ALPN protocol is advertised.
#[cfg(feature = "proxy")]
static PROXY_TLS_CONNECTOR: OnceLock<std::result::Result<TlsConnector, String>> = OnceLock::new();

/// Returns the TLS connector used to reach an `https://` proxy endpoint.
#[cfg(feature = "proxy")]
pub(super) fn proxy_tls_connector() -> std::io::Result<&'static TlsConnector> {
    let result = PROXY_TLS_CONNECTOR.get_or_init(|| build_tls_connector(Vec::new()));

    match result {
        Ok(connector) => Ok(connector),
        Err(message) => Err(std::io::Error::other(message.clone())),
    }
}

/// Returns a TLS connector advertising the given ALPN protocols.
///
/// Used by transports that need an ALPN token other than `http/1.1`, such
/// as the RFC 8441 handshake, which requires `h2`.
#[cfg(feature = "h2")]
pub(super) fn tls_connector_for_alpn(
    alpn_protocols: Vec<Vec<u8>>,
) -> std::result::Result<TlsConnector, WebSocketError> {
    build_tls_connector(alpn_protocols)
        .map_err(|message| WebSocketError::IoError(std::io::Error::other(message.clone())))
}

/// Builds a rustls client configuration with the webpki root store.
///
/// A missing crypto provider is a configuration error, so it is reported to
/// the caller instead of panicking inside the initializer.
fn build_tls_connector(alpn_protocols: Vec<Vec<u8>>) -> std::result::Result<TlsConnector, String> {
    let mut root_cert_store = rustls::RootCertStore::empty();
    root_cert_store
        .add_parsable_certificates(webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().cloned());

    let maybe_provider = rustls::crypto::CryptoProvider::get_default().cloned();

    #[cfg(any(feature = "rustls-ring", feature = "rustls-aws-lc-rs"))]
    let provider = maybe_provider.unwrap_or_else(|| {
        #[cfg(feature = "rustls-ring")]
        #[expect(
            deprecated,
            reason = "the rustls-ring feature still selects ring; rustls 0.23.48 deprecates it"
        )]
        let _provider = rustls::crypto::ring::default_provider();
        #[cfg(feature = "rustls-aws-lc-rs")]
        let _provider = rustls::crypto::aws_lc_rs::default_provider();

        Arc::new(_provider)
    });

    #[cfg(not(any(feature = "rustls-ring", feature = "rustls-aws-lc-rs")))]
    let provider = maybe_provider.ok_or_else(|| {
        r#"No Rustls crypto provider was enabled for yawc to connect to a `wss://` endpoint!

Either:
    - provide a `connector` in the WebSocketBuilder options
    - enable one of the following features: `rustls-ring`, `rustls-aws-lc-rs`"#
            .to_string()
    })?;

    let builder = match rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(rustls::ALL_VERSIONS)
    {
        Ok(builder) => builder,
        Err(err) => return Err(err.to_string()),
    };
    let mut config = builder
        .with_root_certificates(root_cert_store)
        .with_no_client_auth();
    config.alpn_protocols = alpn_protocols;

    Ok(TlsConnector::from(Arc::new(config)))
}

#[cfg(test)]
mod tests {
    use std::{
        pin::Pin,
        task::{Context, Poll},
    };

    use futures::SinkExt;
    use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf};

    use super::*;
    use crate::close::{self, CloseCode};

    /// The handshake types print without their key or negotiated state.
    #[test]
    fn handshake_types_debug_without_their_state() {
        let handshake = ClientHandshake::new(Options::default());
        assert_eq!(format!("{handshake:?}"), "ClientHandshake { .. }");

        let verified = VerifiedHandshake {
            negotiation: Negotiation::default(),
        };
        assert_eq!(format!("{verified:?}"), "VerifiedHandshake { .. }");
    }

    /// RFC 6455 §4.1: the server selects one of the subprotocols the client
    /// offered.
    #[test]
    fn select_protocol_prefers_the_server_order() {
        let supported = vec!["chat".to_string(), "superchat".to_string()];
        let offered = vec!["superchat".to_string(), "chat".to_string()];

        assert_eq!(
            select_protocol(&supported, &offered),
            Some("chat".to_string())
        );
    }

    /// The comparison is case-insensitive, as subprotocol tokens are.
    #[test]
    fn select_protocol_is_case_insensitive() {
        let supported = vec!["Chat".to_string()];
        let offered = vec!["cHaT".to_string()];

        assert_eq!(
            select_protocol(&supported, &offered),
            Some("Chat".to_string())
        );
    }

    /// When the client offered nothing the server-supported, no subprotocol
    /// is selected.
    #[test]
    fn select_protocol_without_a_common_entry() {
        let supported = vec!["chat".to_string()];
        let offered = vec!["superchat".to_string()];

        assert_eq!(select_protocol(&supported, &offered), None);
        assert_eq!(select_protocol(&[], &offered), None);
        assert_eq!(select_protocol(&supported, &[]), None);
    }

    /// Regression test for H-2: an error while receiving a fragmented message must
    /// drop the buffered fragment state so a subsequently received complete frame is
    /// not misclassified as `InvalidFragment` (stale half-finished message).
    #[test]
    fn fragment_state_cleared_after_error() {
        let mut layer = FragmentLayer::new(None, 1, None);

        // First fragment of a message (FIN=false).
        let first = Frame::text("partial").with_fin(false);
        assert!(
            layer
                .assemble_incoming(first)
                .expect("first fragment")
                .is_none()
        );
        assert!(
            layer.incoming_fragment.is_some(),
            "fragment should be buffered"
        );

        // A non-fragment (Text with FIN=true) arriving while a fragment is pending is a
        // protocol violation; the error path must clear the stale buffer.
        let bad = Frame::text("oops").with_fin(true);
        let err = layer.assemble_incoming(bad);
        assert!(err.is_err(), "expected InvalidFragment error");
        assert!(
            layer.incoming_fragment.is_none(),
            "buffered fragment must be cleared after error"
        );

        // A fresh complete message must now succeed instead of being rejected.
        let good = Frame::text("complete").with_fin(true);
        let ok = layer.assemble_incoming(good).expect("recovered frame");
        assert!(ok.is_some());
        assert_eq!(ok.unwrap().payload.as_ref(), b"complete");
    }

    /// Regression test for H-2: a timeout/overflow error during continuation must not
    /// leak the partially-received buffer across reuse.
    #[test]
    fn fragment_state_cleared_on_fragment_timeout() {
        // max_read_buffer = 1 byte forces FrameTooLarge on the second continuation.
        let mut layer = FragmentLayer::new(None, 1, None);

        let first = Frame::binary(bytes::Bytes::from_static(b"a")).with_fin(false);
        assert!(layer.assemble_incoming(first).expect("first").is_none());

        let continuation = Frame::binary(bytes::Bytes::from_static(b"b")).with_fin(false);
        let err = layer.assemble_incoming(continuation);
        assert!(err.is_err(), "expected buffer overflow error");
        assert!(
            layer.incoming_fragment.is_none(),
            "buffered fragment must be cleared after overflow error"
        );
    }

    /// Zero-length continuation frames carry no payload, so payload bytes
    /// alone never reach `max_read_buffer`; each fragment is charged too.
    #[test]
    fn zero_length_continuation_flood_hits_the_read_buffer_limit() {
        let mut layer = FragmentLayer::new(None, 1024, None);
        let first = Frame::text("a").with_fin(false);
        assert!(layer.assemble_incoming(first).expect("first").is_none());

        let mut result = Ok(None);
        for _ in 0..1024 {
            let empty = Frame::continuation(Bytes::new()).with_fin(false);
            result = layer.assemble_incoming(empty);
            if result.is_err() {
                break;
            }
        }
        assert!(matches!(result, Err(WebSocketError::FrameTooLarge)));
        assert!(layer.incoming_fragment.is_none());
    }

    /// A mock duplex stream that wraps tokio's DuplexStream for testing.
    struct MockStream {
        inner: DuplexStream,
    }

    impl MockStream {
        /// Creates a pair of connected mock streams.
        fn pair(buffer_size: usize) -> (Self, Self) {
            let (a, b) = tokio::io::duplex(buffer_size);
            (Self { inner: a }, Self { inner: b })
        }
    }

    impl AsyncRead for MockStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for MockStream {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    /// Helper function to create a WebSocket pair for testing.
    fn create_websocket_pair(buffer_size: usize) -> (WebSocket<MockStream>, WebSocket<MockStream>) {
        create_websocket_pair_with_config(buffer_size, None, None)
    }

    fn create_websocket_pair_with_config(
        buffer_size: usize,
        fragment_size: Option<usize>,
        compression_level: Option<CompressionLevel>,
    ) -> (WebSocket<MockStream>, WebSocket<MockStream>) {
        let (client_stream, server_stream) = MockStream::pair(buffer_size);

        let extensions = compression_level.map(|_level| WebSocketExtensions {
            server_max_window_bits: None,
            client_max_window_bits: None,
            server_no_context_takeover: false,
            client_no_context_takeover: false,
        });

        let negotiation = Negotiation {
            extensions,
            compression_level,
            max_payload_read: MAX_PAYLOAD_READ,
            max_read_buffer: MAX_READ_BUFFER,
            utf8: false,
            protocol: None,
            fragmentation: fragment_size.map(|size| options::Fragmentation {
                timeout: None,
                fragment_size: Some(size),
            }),
            max_backpressure_write_boundary: None,
        };

        let client_ws = WebSocket::new(
            Role::Client,
            client_stream,
            Bytes::new(),
            negotiation.clone(),
        );

        let server_ws = WebSocket::new(Role::Server, server_stream, Bytes::new(), negotiation);

        (client_ws, server_ws)
    }

    #[tokio::test]
    async fn test_send_and_receive_text_frame() {
        let (mut client, mut server) = create_websocket_pair(1024);

        let text = "Hello, WebSocket!";
        client
            .send(Frame::text(text))
            .await
            .expect("Failed to send text frame");

        let frame = server.next_frame().await.expect("Failed to receive frame");

        assert_eq!(frame.opcode(), OpCode::Text);
        assert_eq!(frame.payload(), text.as_bytes());
        assert!(frame.is_fin());
    }

    #[tokio::test]
    async fn test_send_and_receive_binary_frame() {
        let (mut client, mut server) = create_websocket_pair(1024);

        let data = vec![1u8, 2, 3, 4, 5];
        client
            .send(Frame::binary(data.clone()))
            .await
            .expect("Failed to send binary frame");

        let frame = server.next_frame().await.expect("Failed to receive frame");

        assert_eq!(frame.opcode(), OpCode::Binary);
        assert_eq!(frame.payload(), &data[..]);
        assert!(frame.is_fin());
    }

    #[tokio::test]
    async fn test_bidirectional_communication() {
        let (mut client, mut server) = create_websocket_pair(2048);

        client
            .send(Frame::text("Client message"))
            .await
            .expect("Failed to send from client");

        let frame = server
            .next_frame()
            .await
            .expect("Failed to receive at server");
        assert_eq!(frame.payload(), b"Client message" as &[u8]);

        server
            .send(Frame::text("Server response"))
            .await
            .expect("Failed to send from server");

        let frame = client
            .next_frame()
            .await
            .expect("Failed to receive at client");
        assert_eq!(frame.payload(), b"Server response" as &[u8]);
    }

    #[tokio::test]
    async fn test_ping_pong() {
        let (mut client, mut server) = create_websocket_pair(1024);

        // Ping frames are handled automatically by the WebSocket implementation
        // The server will automatically respond with a pong, but we won't receive it via next_frame()
        // Instead, test that we can send and receive pong frames explicitly

        client
            .send(Frame::pong("pong_data"))
            .await
            .expect("Failed to send pong");

        let frame = server.next_frame().await.expect("Failed to receive pong");
        assert_eq!(frame.opcode(), OpCode::Pong);
        assert_eq!(frame.payload(), b"pong_data" as &[u8]);
    }

    #[tokio::test]
    async fn test_close_frame() {
        let (mut client, mut server) = create_websocket_pair(1024);

        client
            .send(Frame::close(CloseCode::Normal, b"Goodbye"))
            .await
            .expect("Failed to send close frame");

        let frame = server
            .next_frame()
            .await
            .expect("Failed to receive close frame");

        assert_eq!(frame.opcode(), OpCode::Close);
        assert_eq!(frame.close_code(), Some(close::CloseCode::Normal));
        assert_eq!(
            frame.close_reason().expect("Invalid close reason"),
            Some("Goodbye")
        );
    }

    #[tokio::test]
    async fn test_large_message() {
        let (mut client, mut server) = create_websocket_pair(65536);

        let large_data = vec![42u8; 10240];
        client
            .send(Frame::binary(large_data.clone()))
            .await
            .expect("Failed to send large message");

        let frame = server
            .next_frame()
            .await
            .expect("Failed to receive large message");

        assert_eq!(frame.opcode(), OpCode::Binary);
        assert_eq!(frame.payload().len(), 10240);
        assert_eq!(frame.payload(), &large_data[..]);
    }

    #[tokio::test]
    async fn test_multiple_messages() {
        let (mut client, mut server) = create_websocket_pair(4096);

        for i in 0..10 {
            let msg = format!("Message {}", i);
            client
                .send(Frame::text(msg.clone()))
                .await
                .expect("Failed to send message");

            let frame = server
                .next_frame()
                .await
                .expect("Failed to receive message");
            assert_eq!(frame.payload(), msg.as_bytes());
        }
    }

    #[tokio::test]
    async fn test_empty_payload() {
        let (mut client, mut server) = create_websocket_pair(1024);

        client
            .send(Frame::text(Bytes::new()))
            .await
            .expect("Failed to send empty frame");

        let frame = server
            .next_frame()
            .await
            .expect("Failed to receive empty frame");

        assert_eq!(frame.opcode(), OpCode::Text);
        assert_eq!(frame.payload().len(), 0);
    }

    #[tokio::test]
    async fn test_fragmented_message() {
        let (mut client, mut server) = create_websocket_pair(2048);

        let mut frame1 = Frame::text("Hello, ");
        frame1.set_fin(false);
        client
            .send(frame1)
            .await
            .expect("Failed to send first fragment");

        let frame2 = Frame::continuation("World!");
        client
            .send(frame2)
            .await
            .expect("Failed to send final fragment");

        // WebSocket automatically reassembles fragments
        // We receive one complete message with the concatenated payload
        let received = server
            .next_frame()
            .await
            .expect("Failed to receive message");
        assert_eq!(received.opcode(), OpCode::Text);
        assert!(received.is_fin());
        assert_eq!(received.payload(), b"Hello, World!" as &[u8]);
    }

    #[tokio::test]
    async fn test_concurrent_send_receive() {
        let (mut client, mut server) = create_websocket_pair(4096);

        let client_task = tokio::spawn(async move {
            for i in 0..5 {
                client
                    .send(Frame::text(format!("Client {}", i)))
                    .await
                    .expect("Failed to send from client");

                let frame = client
                    .next_frame()
                    .await
                    .expect("Failed to receive at client");
                assert_eq!(frame.payload(), format!("Server {}", i).as_bytes());
            }
            client
        });

        let server_task = tokio::spawn(async move {
            for i in 0..5 {
                let frame = server
                    .next_frame()
                    .await
                    .expect("Failed to receive at server");
                assert_eq!(frame.payload(), format!("Client {}", i).as_bytes());

                server
                    .send(Frame::text(format!("Server {}", i)))
                    .await
                    .expect("Failed to send from server");
            }
            server
        });

        client_task.await.expect("Client task failed");
        server_task.await.expect("Server task failed");
    }

    #[tokio::test]
    async fn test_utf8_validation() {
        let (mut client, mut server) = create_websocket_pair(1024);

        let valid_utf8 = "Hello, 世界! 🌍";
        client
            .send(Frame::text(valid_utf8))
            .await
            .expect("Failed to send UTF-8 text");

        let frame = server
            .next_frame()
            .await
            .expect("Failed to receive UTF-8 text");
        assert_eq!(frame.opcode(), OpCode::Text);
        assert!(frame.is_utf8());
        assert_eq!(std::str::from_utf8(frame.payload()).unwrap(), valid_utf8);
    }

    #[tokio::test]
    async fn test_stream_trait_implementation() {
        use futures::StreamExt;

        let (mut client, mut server) = create_websocket_pair(1024);

        tokio::spawn(async move {
            for i in 0..3 {
                client
                    .send(Frame::text(format!("Message {}", i)))
                    .await
                    .expect("Failed to send message");
            }
        });

        let mut count = 0;
        while let Some(frame) = server.next().await {
            assert_eq!(frame.opcode(), OpCode::Text);
            count += 1;
            if count == 3 {
                break;
            }
        }
        assert_eq!(count, 3);
    }

    #[tokio::test]
    async fn test_sink_trait_implementation() {
        use futures::SinkExt;

        let (mut client, mut server) = create_websocket_pair(1024);

        client
            .send(Frame::text("Sink message"))
            .await
            .expect("Failed to send via Sink");

        client.flush().await.expect("Failed to flush");

        let frame = server
            .next_frame()
            .await
            .expect("Failed to receive message");
        assert_eq!(frame.payload(), b"Sink message" as &[u8]);
    }

    #[tokio::test]
    async fn sink_close_sends_queued_frames_first() {
        use futures::{StreamExt, stream};

        let (mut client, mut server) = create_websocket_pair(4096);

        // `forward` never flushes a stream that is always ready: it calls
        // `poll_ready`/`start_send` per item and then `poll_close`.
        stream::iter([Frame::text("one"), Frame::text("two")])
            .map(Ok::<_, WebSocketError>)
            .forward(&mut client)
            .await
            .expect("forward");

        let first = server.next_frame().await.expect("first");
        assert_eq!(first.payload(), b"one" as &[u8]);
        let second = server.next_frame().await.expect("second");
        assert_eq!(second.payload(), b"two" as &[u8]);
        let close = server.next_frame().await.expect("close");
        assert_eq!(close.opcode(), OpCode::Close);
    }

    #[tokio::test]
    async fn sink_poll_ready_drains_queued_fragments() {
        let (mut client, _server) = create_websocket_pair_with_config(4096, Some(10), None);

        // `feed` is `poll_ready` + `start_send` without a flush; each
        // 100-byte message is queued as ten fragments.
        for _ in 0..3 {
            client
                .feed(Frame::binary(vec![0u8; 100]))
                .await
                .expect("feed");
        }

        // Only the last message may still be queued.
        assert_eq!(client.fragment_layer.outgoing_fragments.len(), 10);
    }

    #[tokio::test]
    async fn test_rapid_small_messages() {
        let (mut client, mut server) = create_websocket_pair(8192);

        let count = 100;

        let sender = tokio::spawn(async move {
            for i in 0..count {
                client
                    .send(Frame::text(format!("{}", i)))
                    .await
                    .expect("Failed to send");
            }
            client
        });

        for i in 0..count {
            let frame = server.next_frame().await.expect("Failed to receive");
            assert_eq!(frame.payload(), format!("{}", i).as_bytes());
        }

        sender.await.expect("Sender task failed");
    }

    #[tokio::test]
    async fn test_interleaved_control_and_data_frames() {
        let (mut client, mut server) = create_websocket_pair(2048);

        client
            .send(Frame::text("Data 1"))
            .await
            .expect("Failed to send");

        // Ping frames are handled automatically and don't appear in next_frame()
        // Use pong frames instead to test control frame interleaving
        client
            .send(Frame::pong("pong"))
            .await
            .expect("Failed to send pong");

        client
            .send(Frame::binary(vec![1, 2, 3]))
            .await
            .expect("Failed to send");

        let f1 = server.next_frame().await.expect("Failed to receive");
        assert_eq!(f1.opcode(), OpCode::Text);
        assert_eq!(f1.payload(), b"Data 1" as &[u8]);

        let f2 = server.next_frame().await.expect("Failed to receive");
        assert_eq!(f2.opcode(), OpCode::Pong);

        let f3 = server.next_frame().await.expect("Failed to receive");
        assert_eq!(f3.opcode(), OpCode::Binary);
        assert_eq!(f3.payload(), &[1u8, 2, 3] as &[u8]);
    }

    #[tokio::test]
    async fn test_client_sends_masked_frames() {
        let (mut client, mut _server) = create_websocket_pair(1024);

        // Create a frame and send it through the client
        let frame = Frame::text("test");
        client.send(frame).await.expect("Failed to send");

        // The frame should be automatically masked by the client encoder
        // We can't directly verify this without inspecting the wire format,
        // but the test verifies the codec path works correctly
    }

    #[tokio::test]
    async fn test_server_sends_unmasked_frames() {
        let (mut _client, mut server) = create_websocket_pair(1024);

        // Server frames should not be masked
        let frame = Frame::text("test");
        server.send(frame).await.expect("Failed to send");

        // Similar to above - verifies the codec path
    }

    #[tokio::test]
    async fn test_close_code_variants() {
        let (mut client, mut server) = create_websocket_pair(1024);

        client
            .send(Frame::close(close::CloseCode::Away, b""))
            .await
            .expect("Failed to send close");

        let frame = server.next_frame().await.expect("Failed to receive");
        assert_eq!(frame.close_code(), Some(close::CloseCode::Away));
    }

    #[tokio::test]
    async fn test_multiple_fragments() {
        let (mut client, mut server) = create_websocket_pair(4096);

        // Send 5 fragments
        for i in 0..5 {
            let is_last = i == 4;
            let opcode = if i == 0 {
                OpCode::Text
            } else {
                OpCode::Continuation
            };

            let mut frame = Frame::from((opcode, format!("part{}", i)));
            frame.set_fin(is_last);
            client.send(frame).await.expect("Failed to send fragment");
        }

        // WebSocket automatically reassembles fragments
        // We receive one complete message, not individual fragments
        let frame = server.next_frame().await.expect("Failed to receive");
        assert_eq!(frame.opcode(), OpCode::Text);
        assert!(frame.is_fin());

        // The payload should be the concatenation of all fragments
        let expected = "part0part1part2part3part4";
        assert_eq!(frame.payload(), expected.as_bytes());
    }

    #[tokio::test]
    async fn test_automatic_fragmentation_large_messages() {
        // Create WebSocket pair with fragment_size set to 100 bytes
        let (client_stream, server_stream) = MockStream::pair(8192);

        let negotiation = Negotiation {
            extensions: None,
            compression_level: None,
            max_payload_read: MAX_PAYLOAD_READ,
            max_read_buffer: MAX_READ_BUFFER,
            utf8: false,
            protocol: None,
            fragmentation: Some(options::Fragmentation {
                timeout: None,
                fragment_size: Some(100),
            }),
            max_backpressure_write_boundary: None,
        };

        let mut client_ws = WebSocket::new(
            Role::Client,
            client_stream,
            Bytes::new(),
            negotiation.clone(),
        );

        let mut server_ws = WebSocket::new(Role::Server, server_stream, Bytes::new(), negotiation);

        // Send a large message (300 bytes) from client
        let large_payload = vec![b'A'; 300];
        client_ws
            .send(Frame::binary(large_payload.clone()))
            .await
            .unwrap();

        // Server should receive the complete message (reassembled from fragments)
        let received = server_ws.next_frame().await.unwrap();
        assert_eq!(received.opcode(), OpCode::Binary);
        assert_eq!(received.payload(), large_payload.as_slice());
    }

    #[tokio::test]
    async fn test_automatic_fragmentation_small_messages() {
        // Create WebSocket pair with fragment_size set to 100 bytes
        let (client_stream, server_stream) = MockStream::pair(8192);

        let negotiation = Negotiation {
            extensions: None,
            compression_level: None,
            max_payload_read: MAX_PAYLOAD_READ,
            max_read_buffer: MAX_READ_BUFFER,
            utf8: false,
            protocol: None,
            fragmentation: Some(options::Fragmentation {
                timeout: None,
                fragment_size: Some(100),
            }),
            max_backpressure_write_boundary: None,
        };

        let mut client_ws = WebSocket::new(
            Role::Client,
            client_stream,
            Bytes::new(),
            negotiation.clone(),
        );

        let mut server_ws = WebSocket::new(Role::Server, server_stream, Bytes::new(), negotiation);

        // Send a small message (50 bytes) from client
        let small_payload = vec![b'B'; 50];
        client_ws
            .send(Frame::text(small_payload.clone()))
            .await
            .unwrap();

        // Server should receive the complete message
        let received = server_ws.next_frame().await.unwrap();
        assert_eq!(received.opcode(), OpCode::Text);
        assert_eq!(received.payload(), small_payload.as_slice());
    }

    #[tokio::test]
    async fn test_no_fragmentation_when_not_configured() {
        // Create WebSocket pair WITHOUT fragment_size
        let (client_stream, server_stream) = MockStream::pair(8192);

        let negotiation = Negotiation {
            extensions: None,
            compression_level: None,
            max_payload_read: MAX_PAYLOAD_READ,
            max_read_buffer: MAX_READ_BUFFER,
            utf8: false,
            protocol: None,
            fragmentation: None,
            max_backpressure_write_boundary: None,
        };

        let mut client_ws = WebSocket::new(
            Role::Client,
            client_stream,
            Bytes::new(),
            negotiation.clone(),
        );

        let mut server_ws = WebSocket::new(Role::Server, server_stream, Bytes::new(), negotiation);

        // Send a large message (1000 bytes) without fragmentation config
        let large_payload = vec![b'C'; 1000];
        client_ws
            .send(Frame::binary(large_payload.clone()))
            .await
            .unwrap();

        // Server should receive the complete message
        let received = server_ws.next_frame().await.unwrap();
        assert_eq!(received.opcode(), OpCode::Binary);
        assert_eq!(received.payload(), large_payload.as_slice());
    }

    #[tokio::test]
    async fn test_interleave_control_frames_with_continuation_frames() {
        // Per RFC 6455 Section 5.5:
        // "Control frames themselves MUST NOT be fragmented."
        // "Control frames MAY be injected in the middle of a fragmented message."
        //
        // This test verifies that control frames (ping/pong) can be interleaved
        // with continuation frames during message fragmentation, and that the
        // fragmented message is still correctly reassembled.
        let (mut client, mut server) = create_websocket_pair(4096);

        // Send first fragment of a text message (FIN=0)
        let mut fragment1 = Frame::text("Hello, ");
        fragment1.set_fin(false);
        client
            .send(fragment1)
            .await
            .expect("Failed to send first fragment");

        // Interleave a ping frame in the middle of the fragmented message
        client
            .send(Frame::ping("ping during fragmentation"))
            .await
            .expect("Failed to send ping");

        // Send second continuation fragment (FIN=0)
        let mut fragment2 = Frame::continuation("World");
        fragment2.set_fin(false);
        client
            .send(fragment2)
            .await
            .expect("Failed to send second fragment");

        // Interleave a pong frame
        client
            .send(Frame::pong("pong during fragmentation"))
            .await
            .expect("Failed to send pong");

        // Send final continuation fragment (FIN=1)
        let fragment3 = Frame::continuation("!");
        client
            .send(fragment3)
            .await
            .expect("Failed to send final fragment");

        // Server should receive the ping frame first
        let ping_frame = server
            .next_frame()
            .await
            .expect("Failed to receive ping frame");
        assert_eq!(ping_frame.opcode(), OpCode::Ping);
        assert_eq!(ping_frame.payload(), b"ping during fragmentation" as &[u8]);

        // Server should receive the pong frame
        let pong_frame = server
            .next_frame()
            .await
            .expect("Failed to receive pong frame");
        assert_eq!(pong_frame.opcode(), OpCode::Pong);
        assert_eq!(pong_frame.payload(), b"pong during fragmentation" as &[u8]);

        // Server should receive the complete reassembled message
        let message_frame = server
            .next_frame()
            .await
            .expect("Failed to receive reassembled message");
        assert_eq!(message_frame.opcode(), OpCode::Text);
        assert!(message_frame.is_fin());
        assert_eq!(message_frame.payload(), b"Hello, World!" as &[u8]);
    }

    #[tokio::test]
    async fn test_large_compressed_fragmented_payload() {
        // Test large payload with manual compression and fragmentation
        // Fragment size: 65536 bytes
        // This tests that:
        // 1. User can manually fragment large payloads using set_fin()
        // 2. Compression works across manually created fragments
        // 3. Decompression and reassembly produce the original payload

        const FRAGMENT_SIZE: usize = 65536;
        const PAYLOAD_SIZE: usize = 1024 * 1024; // 1 MB

        use flate2::Compression;

        let (mut client, mut server) = create_websocket_pair_with_config(
            256 * 1024, // 256 KB buffer
            None,       // No automatic fragmentation - we do it manually
            Some(Compression::best()),
        );

        // Create a large payload with repetitive data (compresses well)
        let payload: Vec<u8> = (0..PAYLOAD_SIZE).map(|i| (i % 256) as u8).collect();

        // Manually fragment the payload and send as separate frames
        let total_fragments = PAYLOAD_SIZE.div_ceil(FRAGMENT_SIZE);
        println!(
            "Sending {} bytes in {} fragments of {} bytes each",
            PAYLOAD_SIZE, total_fragments, FRAGMENT_SIZE
        );

        // Spawn server task to receive the message concurrently
        let server_task = tokio::spawn(async move {
            server
                .next_frame()
                .await
                .expect("Failed to receive large payload")
        });

        // Send all fragments from client
        let mut offset = 0;
        let mut fragment_num = 0;

        while offset < PAYLOAD_SIZE {
            let end = std::cmp::min(offset + FRAGMENT_SIZE, PAYLOAD_SIZE);
            let chunk = payload[offset..end].to_vec();
            let is_final = end == PAYLOAD_SIZE;

            let mut frame = if fragment_num == 0 {
                // First frame: use Binary opcode
                Frame::binary(chunk)
            } else {
                // Continuation frames
                Frame::continuation(chunk)
            };

            // Set FIN bit only on the last fragment
            frame.set_fin(is_final);

            println!(
                "Sending fragment {}/{}: {} bytes, OpCode={:?} FIN={}",
                fragment_num + 1,
                total_fragments,
                frame.payload().len(),
                frame.opcode(),
                is_final
            );

            client
                .send(frame)
                .await
                .unwrap_or_else(|_| panic!("Failed to send fragment {}", fragment_num + 1));

            offset = end;
            fragment_num += 1;
        }

        // Wait for server to receive the complete message
        let received_frame = server_task.await.expect("Server task failed");

        // Verify the payload was reassembled correctly
        assert_eq!(received_frame.opcode(), OpCode::Binary);
        assert!(received_frame.is_fin());
        assert_eq!(received_frame.payload().len(), PAYLOAD_SIZE);
        assert_eq!(received_frame.payload().as_ref(), &payload[..]);

        println!(
            "Successfully sent {} manual fragments, compressed, decompressed, and reassembled {} bytes",
            total_fragments, PAYLOAD_SIZE
        );
    }

    #[tokio::test]
    async fn test_compressed_fragmented_with_interleaved_control() {
        // Test compression + fragmentation + interleaved control frames
        // This is the most complex scenario combining:
        // 1. Compression (best quality)
        // 2. Automatic fragmentation
        // 3. Control frames between fragments

        const FRAGMENT_SIZE: usize = 65536;

        use flate2::Compression;

        let (mut client, mut server) = create_websocket_pair_with_config(
            128 * 1024,
            Some(FRAGMENT_SIZE),
            Some(Compression::best()),
        );

        // Create a payload that will span multiple fragments
        let payload = "This is a test payload that should compress well. ".repeat(5000);
        let original_payload = payload.clone();
        let payload_bytes = payload.as_bytes().to_vec();

        // Send the payload (will be fragmented automatically)
        tokio::spawn(async move {
            client
                .send(Frame::binary(payload_bytes))
                .await
                .expect("Failed to send payload");

            // Send a ping after starting the fragmented message
            tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
            client
                .send(Frame::ping("test"))
                .await
                .expect("Failed to send ping");
        });

        // Server should be able to receive the fragmented message and control frames
        let mut received_message = None;
        let mut received_ping = false;

        for _ in 0..2 {
            let frame = server.next_frame().await.expect("Failed to receive frame");

            match frame.opcode() {
                OpCode::Binary => {
                    assert!(frame.is_fin());
                    received_message = Some(frame.payload().to_vec());
                }
                OpCode::Ping => {
                    received_ping = true;
                }
                _ => panic!("Unexpected frame type: {:?}", frame.opcode()),
            }
        }

        assert!(received_message.is_some(), "Message not received");
        assert!(received_ping, "Ping not received");

        let received = String::from_utf8(received_message.unwrap())
            .expect("Invalid UTF-8 in received payload");

        assert_eq!(
            received, original_payload,
            "Compressed fragmented payload mismatch"
        );
    }

    #[test]
    fn test_tls_connector_caching() {
        let first = tls_connector();
        let second = tls_connector();
        let (first, second) = match (first, second) {
            (Ok(first), Ok(second)) => (first, second),
            _ => return, // no crypto provider configured in this build
        };
        assert!(
            std::ptr::eq(first, second),
            "tls_connector() should return the same &'static reference on repeated calls"
        );
    }
    #[test]
    fn buffer_limit_constants_are_exact() {
        // Pin the memory-limit constants: 1 MiB payload, 2 MiB read buffer.
        assert_eq!(MAX_PAYLOAD_READ, 1024 * 1024);
        assert_eq!(MAX_READ_BUFFER, 2 * 1024 * 1024);
    }

    #[test]
    fn expected_accept_matches_rfc6455_example() {
        // RFC 6455 §1.3 open-handshake example vector.
        assert_eq!(
            expected_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn expected_accept_is_deterministic_and_key_sensitive() {
        let a = expected_accept("dGhlIHNhbXBsZSBub25jZQ==");
        let b = expected_accept("dGhlIHNhbXBsZSBub25jZQ==");
        let c = expected_accept("another-key==");
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn role_display_matches_expected_strings() {
        assert_eq!(format!("{}", Role::Server), "server");
        assert_eq!(format!("{}", Role::Client), "client");
    }

    #[test]
    fn negotiation_without_extensions_has_no_codecs() {
        let neg = Negotiation::default();
        assert!(neg.decompressor(Role::Server).is_none());
        assert!(neg.compressor(Role::Server).is_none());
    }

    #[test]
    fn negotiation_with_extensions_builds_codecs() {
        let neg = Negotiation {
            extensions: Some(WebSocketExtensions::default()),
            compression_level: Some(CompressionLevel::default()),
            ..Default::default()
        };
        for role in [Role::Client, Role::Server] {
            assert!(neg.decompressor(role).is_some(), "decompressor for {role}");
            assert!(neg.compressor(role).is_some(), "compressor for {role}");
        }
    }

    /// RFC 7692 lets a peer offer or answer `*_max_window_bits=8`, which
    /// flate2 rejects with a panic; the codecs must clamp it to 9.
    #[cfg(feature = "zlib")]
    #[test]
    fn negotiated_window_bits_8_builds_codecs_without_panicking() {
        let extensions = WebSocketExtensions::from_str(
            "permessage-deflate; server_max_window_bits=8; client_max_window_bits=8",
        )
        .expect("RFC 7692 allows 8");
        let neg = Negotiation {
            extensions: Some(extensions),
            compression_level: Some(CompressionLevel::default()),
            ..Default::default()
        };
        for (sender, receiver) in [(Role::Server, Role::Client), (Role::Client, Role::Server)] {
            let mut compressor = neg.compressor(sender).expect("compressor");
            let mut decompressor = neg.decompressor(receiver).expect("decompressor");
            let compressed = compressor.compress(b"window", true).expect("compress");
            let out = decompressor
                .decompress(&compressed, true)
                .expect("decompress");
            assert_eq!(&out[..], b"window");
        }
    }

    /// `url::Host`'s `Display` keeps the IPv6 brackets, which `ServerName`
    /// rejects; the TLS handshake must still start.
    #[tokio::test]
    async fn wss_connect_to_ipv6_literal_sends_client_hello() {
        use tokio::io::AsyncReadExt;

        if tls_connector().is_err() {
            return; // no crypto provider configured in this build
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut first = [0u8; 1];
            let n = stream.read(&mut first).await.expect("read");
            first[..n].to_vec()
        });

        // `tcp_address` dials the IPv4 listener; the URL host drives SNI.
        let url: Url = "wss://[::1]:8443/".parse().expect("url");
        let result = WebSocket::connect_priv(
            url,
            Some(addr),
            None,
            Options::default(),
            HttpRequest::builder(),
            #[cfg(feature = "proxy")]
            None,
        )
        .await;
        assert!(result.is_err(), "the stub server never answers");

        // 0x16 starts a TLS handshake record (the ClientHello).
        assert_eq!(server.await.expect("server task"), vec![0x16]);
    }

    /// The HTTP/1 proxy path used to send `CONNECT [[::1]]:9000`.
    #[cfg(feature = "proxy")]
    #[tokio::test]
    async fn proxy_connect_brackets_ipv6_literal_once() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let proxy = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut buf = vec![0u8; 1024];
            let n = stream.read(&mut buf).await.expect("read");
            let _ = stream.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });

        let url: Url = "ws://[::1]:9000/".parse().expect("url");
        let proxy_url: Url = format!("http://{addr}").parse().expect("proxy url");
        let result = WebSocket::connect_priv(
            url,
            None,
            None,
            Options::default(),
            HttpRequest::builder(),
            Some(ProxyConfig::Http(proxy_url)),
        )
        .await;
        assert!(result.is_err(), "the stub proxy refuses the tunnel");

        let request = proxy.await.expect("proxy task");
        assert!(
            request.starts_with("CONNECT [::1]:9000 HTTP/1.1\r\n"),
            "{request}"
        );
    }

    #[tokio::test]
    async fn compression_roundtrip_with_asymmetric_no_context_takeover() {
        // `server_no_context_takeover = true` makes the server compressor emit
        // self-contained streams. A role-inverting `==`/`!=` mutation in the
        // compressor makes it keep a persistent dictionary instead; the client
        // decompressor (no_context) then fails to decode the second message,
        // whose compressed bytes reference the first message's dictionary.
        let extensions = WebSocketExtensions {
            server_no_context_takeover: true,
            client_no_context_takeover: false,
            ..Default::default()
        };
        let neg = Negotiation {
            extensions: Some(extensions),
            compression_level: Some(CompressionLevel::default()),
            ..Default::default()
        };
        let mut server_comp = neg.compressor(Role::Server).unwrap();
        let mut client_decomp = neg.decompressor(Role::Client).unwrap();

        for payload in [b"first message".as_slice(), b"second message".as_slice()] {
            let compressed = server_comp.compress(payload, false).unwrap();
            let decompressed = client_decomp.decompress(&compressed, false).unwrap();
            assert_eq!(&decompressed[..], payload);
        }
    }

    #[tokio::test]
    async fn decompressor_persistent_dictionary_survives_shared_prefix() {
        // Mirror configuration: the server keeps a persistent deflate
        // dictionary (`server_no_context_takeover = false`), so consecutive
        // compressed messages reference earlier context. The client
        // decompressor must also use a persistent window; a role-inverting
        // `==`/`!=` mutation in the decompressor makes it reset per-message
        // (`no_context_takeover`) and fail to decode the second message.
        let extensions = WebSocketExtensions {
            server_no_context_takeover: false,
            client_no_context_takeover: true,
            ..Default::default()
        };
        let neg = Negotiation {
            extensions: Some(extensions),
            compression_level: Some(CompressionLevel::default()),
            ..Default::default()
        };
        let mut server_comp = neg.compressor(Role::Server).unwrap();
        let mut client_decomp = neg.decompressor(Role::Client).unwrap();

        // A shared prefix forces the second compressed stream to reference the
        // first message's dictionary (persistent window).
        let prefix = b"common-prefix-that-appears-in-both-messages-";
        for i in 0..2u8 {
            let mut payload = prefix.to_vec();
            payload.push(b'0' + i);
            let compressed = server_comp.compress(&payload, false).unwrap();
            let decompressed = client_decomp.decompress(&compressed, false).unwrap();
            assert_eq!(&decompressed[..], payload.as_slice());
        }
    }
}
