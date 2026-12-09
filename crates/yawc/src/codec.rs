//! # codec
//!
//! WebSocket codec implementation for frame encoding and decoding.
//!
//! This module provides the **lowest layer** of the WebSocket processing stack, handling
//! the raw byte-level encoding and decoding of WebSocket frames according to RFC 6455.
//!
//! ## Architecture Layer: Tokio Codec
//!
//! The [`Codec`] layer is responsible for:
//! - **Frame decoding**: Parsing raw bytes from the network into structured [`Frame`] objects
//! - **Frame encoding**: Serializing [`Frame`] objects into raw bytes for network transmission
//! - **Header parsing**: Extracting FIN, RSV1-3, [`OpCode`], and mask bits
//! - **Masking/unmasking**: Applying and removing XOR masks as per RFC 6455
//! - **Payload length handling**: Supporting 7-bit, 16-bit, and 64-bit payload lengths
//!
//! ## What the Codec Does NOT Handle
//!
//! The codec operates at the frame level only. It does **not** handle:
//! - **Fragment assembly**: Handled by [`WebSocket`] layer (automatic reassembly of fragmented messages)
//! - **Compression/Decompression**: Handled by [`Streaming`] and [`WebSocket`] layers
//! - **UTF-8 validation**: Handled by [`WebSocket`] layer for text frames
//! - **Protocol control**: Automatic Ping/Pong/Close handling at [`WebSocket`] layer
//! - **Connection state**: Managed by [`ReadHalf`] and [`WriteHalf`]
//!
//! ## yawc Architecture Stack
//!
//! ```text
//! ┌────────────────────────────────────────────────┐
//! │ Application Layer                              │
//! └────────────────┬───────────────────────────────┘
//!                  │
//! ┌────────────────▼───────────────────────────────┐
//! │ WebSocket Layer                                │
//! │ • Fragment assembly & automatic fragmentation  │
//! │ • UTF-8 validation                             │
//! └────────────────┬───────────────────────────────┘
//!                  │
//! ┌────────────────▼───────────────────────────────┐
//! │ Streaming Layer (optional)                     │
//! │ • Manual fragment control                      │
//! │ • Streaming compression with partial flushes   │
//! │ • Direct frame access                          │
//! │ • Automatic Ping/Pong/Close handling           │
//! └────────────────┬───────────────────────────────┘
//!                  │
//! ┌────────────────▼───────────────────────────────┐
//! │ ReadHalf / WriteHalf                           │
//! │ • Connection state management                  │
//! │ • Buffer coordination                          │
//! └────────────────┬───────────────────────────────┘
//!                  │
//! ┌────────────────▼───────────────────────────────┐
//! │ Codec Layer (this module)                      │
//! │ • Frame encoding/decoding                      │
//! │ • Masking/unmasking                            │
//! │ • Header parsing                               │
//! └────────────────┬───────────────────────────────┘
//!                  │
//!           Network (TCP/TLS)
//! ```
//!
//! ## Components
//!
//! - [`Codec`]: Combined encoder/decoder for bidirectional WebSocket communication
//! - [`Decoder`]: Parses raw bytes into individual WebSocket frames
//! - [`Encoder`]: Serializes WebSocket frames into raw bytes for transmission
//!
//! ## Example Data Flow
//!
//! **Receiving a fragmented compressed message:**
//! ```text
//! Network bytes → Decoder → Frame(OpCode::Text, RSV1=1, FIN=0)
//! Network bytes → Decoder → Frame(OpCode::Continuation, RSV1=0, FIN=0)
//! Network bytes → Decoder → Frame(OpCode::Continuation, RSV1=0, FIN=1)
//!        ↓
//! WebSocket layer assembles fragments and decompresses complete message
//! ```
//!
//! The [`Decoder`] simply returns individual frames. Fragment assembly happens at the
//! [`WebSocket`] layer, and compression/decompression is handled by [`Streaming`]
//! (for streaming compression) or [`WebSocket`] (for message-level compression).
//!
//! [`Frame`]: crate::Frame
//! [`OpCode`]: crate::OpCode
//! [`WebSocket`]: crate::WebSocket
//! [`Streaming`]: crate::streaming::Streaming
//! [`ReadHalf`]: crate::ReadHalf
//! [`WriteHalf`]: crate::WriteHalf

use bytes::{Buf, BytesMut};
use tokio_util::codec;

use crate::{
    Role, WebSocketError,
    close::CloseCode,
    frame::{self, Frame, OpCode},
};

/// Compact reading state using bit packing (like uWebSockets).
/// Total size: 16 bytes on 64-bit (vs 24 bytes before)
#[repr(C)]
struct ReadState {
    /// Packed flags: fin (1 bit) | rsv1 (1 bit) | opcode (4 bits) | has_mask (1 bit)
    flags: u8,
    /// Masking key bytes (4 bytes)
    mask: [u8; 4],
    /// Reserved for alignment (3 bytes)
    _reserved: [u8; 3],
    /// Length of the payload (8 bytes)
    payload_len: usize,
}

impl ReadState {
    #[inline(always)]
    fn new(
        fin: bool,
        rsv1: bool,
        opcode: OpCode,
        mask: Option<[u8; 4]>,
        payload_len: usize,
    ) -> Self {
        let flags = ((fin as u8) << 7)
            | ((rsv1 as u8) << 6)
            | ((opcode as u8) & 0x0F)
            | if mask.is_some() { 0x10 } else { 0 };

        Self {
            flags,
            mask: mask.unwrap_or([0; 4]),
            _reserved: [0; 3],
            payload_len,
        }
    }

    #[inline(always)]
    const fn fin(&self) -> bool {
        self.flags & 0x80 != 0
    }

    #[inline(always)]
    const fn rsv1(&self) -> bool {
        self.flags & 0x40 != 0
    }

    #[inline(always)]
    const fn opcode(&self) -> OpCode {
        // The opcode bits are set from a valid OpCode in ReadState::new,
        // which only stores values from OpCode's u8 representation.
        match self.flags & 0x0F {
            0x0 => OpCode::Continuation,
            0x1 => OpCode::Text,
            0x2 => OpCode::Binary,
            0x8 => OpCode::Close,
            0x9 => OpCode::Ping,
            0xA => OpCode::Pong,
            // ReadState::new only stores valid OpCode values, but fall back to
            // Binary for any unexpected bits rather than panicking.
            _ => OpCode::Binary,
        }
    }

    #[inline(always)]
    const fn mask(&self) -> Option<[u8; 4]> {
        if self.flags & 0x10 != 0 {
            Some(self.mask)
        } else {
            None
        }
    }
}

/// A combined codec that provides both encoding and decoding functionality for WebSocket frames.
///
/// The `Codec` struct combines a `Decoder` for parsing incoming WebSocket frames and an
/// `Encoder` for serializing outgoing frames. This provides a complete interface for
/// bidirectional WebSocket frame processing.
///
/// This codec can be used with Tokio's framed streams to handle WebSocket protocol
/// frame encoding and decoding.
pub struct Codec {
    decoder: Decoder,
    encoder: Encoder,
}

impl From<(Decoder, Encoder)> for Codec {
    fn from((decoder, encoder): (Decoder, Encoder)) -> Self {
        Self { decoder, encoder }
    }
}

impl codec::Decoder for Codec {
    type Item = <Decoder as codec::Decoder>::Item;
    type Error = <Decoder as codec::Decoder>::Error;

    #[inline]
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        self.decoder.decode(src)
    }
}

impl codec::Encoder<Frame> for Codec {
    type Error = <Encoder as codec::Encoder<Frame>>::Error;

    #[inline]
    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "Codec"))]
    fn encode(&mut self, item: Frame, dst: &mut BytesMut) -> Result<(), Self::Error> {
        self.encoder.encode(item, dst)
    }
}

/// A decoder for WebSocket frames, handling state transitions.
///
/// `Decoder` manages WebSocket frame parsing, including tracking the maximum allowed payload size
/// and current state. The decoder state changes as each part of the frame (header and payload) is processed.
pub struct Decoder {
    role: Role,
    /// Current reading state (header or payload).
    state: Option<ReadState>,
    /// Maximum allowed size for the frame payload.
    max_payload_size: usize,
}

impl Decoder {
    /// Creates a new `Decoder` with a specified maximum payload size.
    ///
    /// # Parameters
    /// - `max_payload_size`: The maximum allowed payload size, in bytes.
    ///
    /// # Returns
    /// A `Decoder` instance configured to limit payloads to `max_payload_size`.
    pub const fn new(role: Role, max_payload_size: usize) -> Self {
        Self {
            role,
            state: None,
            max_payload_size,
        }
    }
}

impl codec::Decoder for Decoder {
    type Item = Frame;
    type Error = WebSocketError;

    /// Decodes WebSocket frames from a `BytesMut` buffer, managing header and payload parsing.
    ///
    /// The `decode` function parses the header and payload in stages, maintaining state across calls.
    /// It handles control frame validation, masking, payload length constraints, and checks for
    /// reserved bits. This function transitions between states based on the completeness of the data
    /// in the buffer, returning a decoded `Frame` once all parts are processed.
    ///
    /// # Parameters
    /// - `src`: A mutable reference to a `BytesMut` buffer containing the raw frame data.
    ///
    /// # Returns
    /// - `Ok(Some(Frame))`: Returns a fully decoded `Frame` when successful.
    /// - `Ok(None)`: Indicates more data is needed to complete the frame.
    /// - `Err(WebSocketError)`: If a protocol violation or invalid frame structure is detected.
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        // If we have a partial frame state, try to complete it
        if let Some(state) = self.state.take() {
            if src.remaining() < state.payload_len {
                self.state = Some(state);
                return Ok(None);
            }

            // We have enough data for the payload
            if self.role == Role::Server {
                let Some(mask) = state.mask() else {
                    return Err(WebSocketError::InvalidFragment);
                };
                crate::mask::apply_mask(&mut src[..state.payload_len], mask);
            }

            let payload = src.split_to(state.payload_len).freeze();
            let mut frame = Frame::new(state.fin(), state.opcode(), state.mask(), payload);
            frame.is_compressed = state.rsv1();
            return Ok(Some(frame));
        }

        // Parse new frame header
        if src.remaining() < 2 {
            return Ok(None);
        }

        let fin = src[0] & 0b10000000 != 0;
        let rsv1 = src[0] & 0b01000000 != 0;

        // Check reserved bits
        if src[0] & 0b00110000 != 0 {
            return Err(WebSocketError::ReservedBitsNotZero);
        }

        let opcode = frame::OpCode::try_from(src[0] & 0b00001111)?;

        // RSV1 marks the first frame of a compressed message (RFC 7692 §6.1).
        // On a control or continuation frame no negotiated extension gives it
        // a meaning, so the connection must fail (RFC 6455 §5.2).
        if rsv1 && (opcode.is_control() || opcode == OpCode::Continuation) {
            return Err(WebSocketError::ReservedBitsNotZero);
        }

        let masked = src[1] & 0b10000000 != 0;
        let length_code = src[1] & 0x7F;

        // Determine additional header length
        let extra = match length_code {
            126 => 2,
            127 => 8,
            _ => 0,
        };
        let header_size = 2 + extra + (masked as usize * 4);

        // Check if we have the full header
        if src.remaining() < header_size {
            return Ok(None);
        }

        src.advance(2);

        // Parse payload length
        let payload_len: usize = match extra {
            0 => usize::from(length_code),
            2 => src.get_u16() as usize,
            #[cfg(target_pointer_width = "64")]
            8 => src.get_u64() as usize,
            #[cfg(any(target_pointer_width = "16", target_pointer_width = "32"))]
            8 => match usize::try_from(src.get_u64()) {
                Ok(length) => length,
                Err(_) => return Err(WebSocketError::FrameTooLarge),
            },
            // `extra` is only ever 0, 2, or 8 (derived from `length_code`), so
            // this branch should never be taken. If it ever is, fail gracefully
            // instead of panicking.
            _ => return Err(WebSocketError::InvalidFragment),
        };

        // Parse optional mask
        let mask = masked.then(|| src.get_u32().to_be_bytes());

        // RFC 6455 §5.1: the server MUST NOT mask the frames it sends to the
        // client, so a client that receives a masked frame must fail the
        // connection. (The mirror case — an unmasked frame arriving at a
        // server — is rejected below.)
        if self.role == Role::Client && masked {
            return Err(WebSocketError::MaskedFrameFromServer);
        }

        // Validate control frame requirements (RFC 6455 Section 5.5).
        // Control frames must not be fragmented and their payload is limited
        // to 125 bytes, regardless of opcode (Close, Ping, or Pong).
        if opcode.is_control() && !fin {
            return Err(WebSocketError::ControlFrameFragmented);
        }
        if opcode.is_control() && payload_len > 125 {
            // `PingFrameTooLarge` is retained for a Ping payload violation
            // (source compatibility); Close/Pong report the generic control
            // frame limit violation.
            return if opcode == OpCode::Ping {
                Err(WebSocketError::PingFrameTooLarge)
            } else {
                Err(WebSocketError::ControlFrameTooLarge)
            };
        }
        if payload_len > self.max_payload_size {
            return Err(WebSocketError::FrameTooLarge);
        }

        // Check if we have the full payload
        if src.remaining() < payload_len {
            // Save state and wait for more data
            self.state = Some(ReadState::new(fin, rsv1, opcode, mask, payload_len));
            return Ok(None);
        }

        // We have everything, decode immediately
        if self.role == Role::Server {
            let Some(mask) = mask else {
                return Err(WebSocketError::InvalidFragment);
            };
            crate::mask::apply_mask(&mut src[..payload_len], mask);
        }

        let payload = src.split_to(payload_len).freeze();
        let mut frame = Frame::new(fin, opcode, mask, payload);
        frame.is_compressed = rsv1;
        Ok(Some(frame))
    }
}

/// WebSocket frame encoder for serializing `Frame` instances into a buffer.
///
/// `Encoder` formats a `Frame` header and payload into a `BytesMut` buffer, preparing
/// it for transmission over the network. The encoder is responsible for serializing
/// headers and appending payloads in the correct format.
///
/// # Errors
/// Returns `WebSocketError` if any issues arise during encoding.
pub struct Encoder {
    role: Role,
}

impl Encoder {
    pub const fn new(role: Role) -> Self {
        Self { role }
    }
}

impl codec::Encoder<Frame> for Encoder {
    type Error = WebSocketError;

    /// Encodes a `Frame` into the provided buffer.
    ///
    /// This method formats the frame's header and appends the payload to the destination buffer.
    ///
    /// # Parameters
    /// - `frame`: The `Frame` to be encoded.
    /// - `dst`: A mutable reference to a `BytesMut` buffer where the encoded frame will be written.
    ///
    /// # Returns
    /// - `Ok(())` if encoding is successful.
    /// - `Err(WebSocketError)` if encoding fails.
    #[inline(always)]
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    fn encode(&mut self, mut frame: Frame, dst: &mut BytesMut) -> Result<(), Self::Error> {
        if self.role == Role::Client {
            // ensure the mask is set
            frame.set_random_mask_if_not_set();
        }

        // Reject control frames (Close/Ping/Pong) whose payload exceeds the
        // RFC 6455 Section 5.5 125-byte limit before serializing them.
        if frame.opcode().is_control() && frame.payload.len() > 125 {
            return if frame.opcode() == OpCode::Ping {
                Err(WebSocketError::PingFrameTooLarge)
            } else {
                Err(WebSocketError::ControlFrameTooLarge)
            };
        }

        // RFC 6455 §7.4.1: reserved/status codes must never appear on the
        // wire, and 1010 is client-only.
        if frame.opcode() == OpCode::Close && frame.payload.len() >= 2 {
            let code = u16::from_be_bytes([frame.payload[0], frame.payload[1]]);
            let allowed = match self.role {
                Role::Client => CloseCode::from(code).is_allowed_by_client(),
                Role::Server => CloseCode::from(code).is_allowed_by_server(),
            };
            if !allowed {
                return Err(WebSocketError::InvalidCloseCode);
            }
        }

        // Reserve exactly the bytes this frame needs. Over-reserving by
        // `MAX_HEAD_SIZE` (16) on every frame makes `BytesMut` grow its
        // allocation up to 12 bytes larger than necessary, which on the
        // per-message hot path is pure waste.
        let payload_len = frame.payload.len();
        let head_size =
            2 + if payload_len < 126 {
                0
            } else if payload_len < 65536 {
                2
            } else {
                8
            } + if frame.mask.is_some() { 4 } else { 0 };
        dst.reserve(head_size + payload_len);

        frame.write_head(dst);

        let index = dst.len();
        dst.extend_from_slice(&frame.payload);

        if let Some(mask) = frame.mask {
            crate::mask::apply_mask(&mut dst[index..], mask);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use bytes::BytesMut;
    use tokio_util::codec::{Decoder as _, Encoder as _};

    use super::{Decoder, Encoder};
    use crate::{
        Role, WebSocketError,
        close::CloseCode,
        frame::{Frame, OpCode},
    };

    fn roundtrip(frame: &Frame) -> Frame {
        let mut encoder = Encoder::new(Role::Client);
        let mut buf = BytesMut::new();
        encoder.encode(frame.clone(), &mut buf).unwrap();

        let mut decoder = Decoder::new(Role::Server, 1 << 20);
        decoder.decode(&mut buf).unwrap().unwrap()
    }

    #[test]
    fn text_frame_roundtrip() {
        let frame = Frame::text("hello world");
        let decoded = roundtrip(&frame);
        assert_eq!(decoded.opcode(), OpCode::Text);
        assert!(decoded.is_fin());
        assert_eq!(&decoded.into_payload()[..], b"hello world");
    }

    #[test]
    fn binary_frame_roundtrip() {
        let frame = Frame::binary(vec![0u8, 1, 2, 3, 255]);
        let decoded = roundtrip(&frame);
        assert_eq!(decoded.opcode(), OpCode::Binary);
        assert_eq!(&decoded.into_payload()[..], &[0u8, 1, 2, 3, 255]);
    }

    #[test]
    fn close_frame_roundtrip() {
        let frame = Frame::close(CloseCode::Normal, b"bye");
        let decoded = roundtrip(&frame);
        assert_eq!(decoded.opcode(), OpCode::Close);
        let payload = decoded.into_payload();
        assert_eq!(u16::from_be_bytes([payload[0], payload[1]]), 1000);
        assert_eq!(&payload[2..], b"bye");
    }

    #[test]
    fn ping_pong_roundtrip() {
        let ping = Frame::ping("ping!");
        let decoded = roundtrip(&ping);
        assert_eq!(decoded.opcode(), OpCode::Ping);
        assert_eq!(&decoded.into_payload()[..], b"ping!");

        let pong = Frame::pong("pong!");
        let decoded = roundtrip(&pong);
        assert_eq!(decoded.opcode(), OpCode::Pong);
        assert_eq!(&decoded.into_payload()[..], b"pong!");
    }

    #[test]
    fn payload_len_16bit() {
        let data = vec![42u8; 300]; // > 125, needs 16-bit length
        let frame = Frame::binary(data.clone());
        let decoded = roundtrip(&frame);
        assert_eq!(decoded.into_payload().len(), 300);
    }

    #[test]
    fn payload_len_64bit() {
        let data = vec![7u8; 70000]; // > 65535, needs 64-bit length
        let frame = Frame::binary(data.clone());
        let decoded = roundtrip(&frame);
        assert_eq!(decoded.into_payload().len(), 70000);
    }

    #[test]
    fn max_payload_size_boundary_exact() {
        let mut encoder = Encoder::new(Role::Client);
        let mut buf = BytesMut::new();
        let frame = Frame::binary(vec![42u8; 100]);
        encoder.encode(frame, &mut buf).unwrap();

        // max_payload_size = 100 => payload_len (100) > 100 is false => accepted
        let mut decoder = Decoder::new(Role::Server, 100);
        let result = decoder.decode(&mut buf).unwrap();
        assert!(result.is_some());
        assert_eq!(result.unwrap().into_payload().len(), 100);
    }

    #[test]
    fn max_payload_size_boundary_rejects() {
        let mut encoder = Encoder::new(Role::Client);
        let mut buf = BytesMut::new();
        let frame = Frame::binary(vec![42u8; 101]);
        encoder.encode(frame, &mut buf).unwrap();

        // max_payload_size = 100 => payload_len (101) > 100 => error
        let mut decoder = Decoder::new(Role::Server, 100);
        let result = decoder.decode(&mut buf);
        assert!(result.is_err());
    }

    #[test]
    fn rsv2_or_rsv3_set_returns_error() {
        // Manually construct a frame with RSV2 bit set
        let mut buf = BytesMut::new();
        // First byte: FIN=1, RSV1=0, RSV2=1, RSV3=0, opcode=Text(0x1)
        buf.extend_from_slice(&[0b10100001, 0b00000000]); // RSV2 set, no mask, len=0

        let mut decoder = Decoder::new(Role::Client, 1 << 20);
        let result = decoder.decode(&mut buf);
        assert!(result.is_err());
        assert!(matches!(
            result,
            Err(crate::WebSocketError::ReservedBitsNotZero)
        ));
    }

    #[test]
    fn rsv3_set_returns_error() {
        // Manually construct a frame with RSV3 bit set
        let mut buf = BytesMut::new();
        // First byte: FIN=1, RSV1=0, RSV2=0, RSV3=1, opcode=Text(0x1)
        buf.extend_from_slice(&[0b10010001, 0b00000000]); // RSV3 set, no mask, len=0

        let mut decoder = Decoder::new(Role::Client, 1 << 20);
        let result = decoder.decode(&mut buf);
        assert!(result.is_err());
    }

    #[test]
    fn empty_buffer_returns_none() {
        let mut decoder = Decoder::new(Role::Client, 1 << 20);
        let mut buf = BytesMut::new();
        let result = decoder.decode(&mut buf).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn incomplete_header_returns_none() {
        let mut decoder = Decoder::new(Role::Client, 1 << 20);
        let mut buf = BytesMut::from(&[0x81u8][..]); // Only 1 byte
        let result = decoder.decode(&mut buf).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn server_requires_mask() {
        let mut encoder = Encoder::new(Role::Client);
        let mut buf = BytesMut::new();
        let frame = Frame::text("test");
        encoder.encode(frame, &mut buf).unwrap();

        // Server decoder should unmask correctly
        let mut decoder = Decoder::new(Role::Server, 1 << 20);
        let result = decoder.decode(&mut buf).unwrap();
        assert!(result.is_some());
        assert_eq!(result.unwrap().into_payload().as_ref(), b"test");
    }

    #[test]
    fn server_rejects_unmasked_frame() {
        // Manually construct an unmasked text frame
        let mut buf = BytesMut::new();
        buf.extend_from_slice(&[0x81, 0x05]); // FIN=1, no mask, len=5
        buf.extend_from_slice(b"hello");

        let mut decoder = Decoder::new(Role::Server, 1 << 20);
        let result = decoder.decode(&mut buf);
        assert!(result.is_err());
    }

    #[test]
    fn client_rejects_masked_frame() {
        // RFC 6455 §5.1: the server must not mask the frames it sends, so a
        // client that receives a masked frame must fail the connection.
        let mut buf = BytesMut::new();
        buf.extend_from_slice(&[0x81, 0x85]); // FIN=1, MASK=1, len=5
        buf.extend_from_slice(&[0x01, 0x02, 0x03, 0x04]); // masking key
        buf.extend_from_slice(b"hello");

        let mut decoder = Decoder::new(Role::Client, 1 << 20);
        match decoder.decode(&mut buf) {
            Err(WebSocketError::MaskedFrameFromServer) => {}
            Err(other) => panic!("unexpected error: {other:?}"),
            Ok(_) => panic!("a masked frame from the server must be rejected"),
        }
    }

    #[test]
    fn client_accepts_unmasked_frame() {
        // The mirror case must keep working: servers send unmasked frames.
        let mut buf = BytesMut::new();
        buf.extend_from_slice(&[0x81, 0x05]); // FIN=1, no mask, len=5
        buf.extend_from_slice(b"hello");

        let mut decoder = Decoder::new(Role::Client, 1 << 20);
        let frame = match decoder.decode(&mut buf) {
            Ok(Some(frame)) => frame,
            Ok(None) => panic!("the frame must be complete"),
            Err(err) => panic!("unmasked frame must be accepted: {err:?}"),
        };
        assert_eq!(frame.into_payload().as_ref(), b"hello");
    }

    #[test]
    fn ping_frame_with_125_byte_payload() {
        let mut encoder = Encoder::new(Role::Client);
        let mut buf = BytesMut::new();
        let frame = Frame::ping(vec![42u8; 125]);
        encoder.encode(frame, &mut buf).unwrap();

        let mut decoder = Decoder::new(Role::Server, 1 << 20);
        let result = decoder.decode(&mut buf).unwrap();
        assert!(result.is_some());
        assert_eq!(result.unwrap().into_payload().len(), 125);
    }

    #[test]
    fn ping_frame_exceeding_125_bytes_rejected() {
        // Encoding a control frame with a >125-byte payload is now a protocol
        // error (RFC 6455 Section 5.5) caught at the encoder.
        let mut encoder = Encoder::new(Role::Client);
        let mut buf = BytesMut::new();
        let frame = Frame::ping(vec![42u8; 126]);
        assert!(matches!(
            encoder.encode(frame, &mut buf),
            Err(crate::WebSocketError::PingFrameTooLarge)
        ));

        // A malformed oversized ping frame arriving on the wire is rejected by
        // the decoder too.
        let mut raw = BytesMut::new();
        raw.extend_from_slice(&[0x89, 126]); // FIN=1, Ping, extended len marker
        raw.extend_from_slice(&126u16.to_be_bytes());
        raw.extend_from_slice(&[0x00u8; 126]);
        let mut decoder = Decoder::new(Role::Server, 1 << 20);
        let result = decoder.decode(&mut raw);
        assert!(matches!(
            result,
            Err(crate::WebSocketError::PingFrameTooLarge)
        ));
    }

    #[test]
    fn pong_frame_exceeding_125_bytes_rejected() {
        let mut encoder = Encoder::new(Role::Client);
        let mut buf = BytesMut::new();
        let frame = Frame::pong(vec![42u8; 126]);
        // Encoding a control frame with a >125-byte payload is a protocol error.
        assert!(matches!(
            encoder.encode(frame, &mut buf),
            Err(crate::WebSocketError::ControlFrameTooLarge)
        ));
    }

    #[test]
    fn close_frame_exceeding_125_bytes_rejected() {
        let mut encoder = Encoder::new(Role::Client);
        let mut buf = BytesMut::new();
        // A Close frame reason >123 bytes (plus the 2-byte code) exceeds 125.
        let reason = vec![b'a'; 124];
        let frame = Frame::close(crate::close::CloseCode::Normal, reason);
        assert!(matches!(
            encoder.encode(frame, &mut buf),
            Err(crate::WebSocketError::ControlFrameTooLarge)
        ));
    }

    #[test]
    fn encoder_rejects_close_codes_that_must_never_be_sent() {
        // 1004 is reserved, 1005/1006/1015 are status-only pseudo codes.
        for code in [
            CloseCode::Reserved1004,
            CloseCode::Status,
            CloseCode::Abnormal,
            CloseCode::Tls,
        ] {
            let mut encoder = Encoder::new(Role::Client);
            let mut buf = BytesMut::new();
            assert!(
                matches!(
                    encoder.encode(Frame::close(code, ""), &mut buf),
                    Err(WebSocketError::InvalidCloseCode)
                ),
                "{code:?} must never appear on the wire"
            );
        }
    }

    #[test]
    fn encoder_rejects_client_only_close_code_from_the_server() {
        let mut encoder = Encoder::new(Role::Server);
        let mut buf = BytesMut::new();
        assert!(matches!(
            encoder.encode(Frame::close(CloseCode::Extension, ""), &mut buf),
            Err(WebSocketError::InvalidCloseCode)
        ));

        // The same code is legal from a client.
        let mut encoder = Encoder::new(Role::Client);
        let mut buf = BytesMut::new();
        encoder
            .encode(Frame::close(CloseCode::Extension, ""), &mut buf)
            .expect("1010 is a client-only but valid code");
    }

    #[test]
    fn oversized_pong_decode_rejected() {
        // Manually construct a Pong frame with a 126-byte payload (invalid).
        let mut buf = BytesMut::new();
        buf.extend_from_slice(&[0x8A, 126]); // FIN=1, Pong, extended len marker
        buf.extend_from_slice(&126u16.to_be_bytes()); // payload length 126 (> 125 limit)
        buf.extend_from_slice(&[0x00u8; 126]);

        let mut decoder = Decoder::new(Role::Client, 1 << 20);
        assert!(matches!(
            decoder.decode(&mut buf),
            Err(crate::WebSocketError::ControlFrameTooLarge)
        ));
    }

    #[test]
    fn oversized_close_decode_rejected() {
        // Manually construct a Close frame with a 126-byte payload (invalid).
        let mut buf = BytesMut::new();
        buf.extend_from_slice(&[0x88, 126]); // FIN=1, Close, extended len marker
        buf.extend_from_slice(&126u16.to_be_bytes()); // payload length 126 (> 125 limit)
        buf.extend_from_slice(&[0x00u8; 126]);

        let mut decoder = Decoder::new(Role::Client, 1 << 20);
        assert!(matches!(
            decoder.decode(&mut buf),
            Err(crate::WebSocketError::ControlFrameTooLarge)
        ));
    }

    #[test]
    fn control_frame_must_be_fin() {
        // Manually construct a fragmented ping (FIN=0)
        let mut buf = BytesMut::new();
        // First byte: FIN=0, opcode=Ping(0x9)
        buf.extend_from_slice(&[0x09, 0x00]); // No mask, len=0

        let mut decoder = Decoder::new(Role::Client, 1 << 20);
        let result = decoder.decode(&mut buf);
        assert!(result.is_err());
        assert!(matches!(
            result,
            Err(crate::WebSocketError::ControlFrameFragmented)
        ));
    }

    #[test]
    fn invalid_opcode_returns_error() {
        // Opcode 0x3 is reserved
        let mut buf = BytesMut::new();
        buf.extend_from_slice(&[0x83, 0x00]); // FIN=1, opcode=0x3

        let mut decoder = Decoder::new(Role::Client, 1 << 20);
        let result = decoder.decode(&mut buf);
        assert!(result.is_err());
    }

    #[test]
    fn rsv1_on_non_compressed_frame_still_decodes() {
        // RSV1 is allowed (it marks compression), codec just sets is_compressed
        let mut encoder = Encoder::new(Role::Client);
        let mut buf = BytesMut::new();
        let mut frame = Frame::text("compressed");
        frame.is_compressed = true;
        encoder.encode(frame, &mut buf).unwrap();

        let mut decoder = Decoder::new(Role::Server, 1 << 20);
        let result = decoder.decode(&mut buf).unwrap();
        assert!(result.is_some());
        let decoded = result.unwrap();
        assert!(decoded.is_compressed);
    }

    #[test]
    fn rsv1_on_control_or_continuation_frame_is_rejected() {
        // FIN/RSV1 set on Close, Ping, Pong and Continuation, plus a non-final
        // Continuation with RSV1; all unmasked with an empty payload.
        for first_byte in [0xC8u8, 0xC9, 0xCA, 0xC0, 0x40] {
            let mut buf = BytesMut::from(&[first_byte, 0x00][..]);
            let mut decoder = Decoder::new(Role::Client, 1 << 20);
            assert!(
                matches!(
                    decoder.decode(&mut buf),
                    Err(WebSocketError::ReservedBitsNotZero)
                ),
                "first byte {first_byte:#04x}"
            );
        }
    }

    #[test]
    fn incremental_decode_small_frames() {
        let mut encoder = Encoder::new(Role::Client);
        let frame1 = Frame::text("first");
        let frame2 = Frame::text("second");
        let mut buf = BytesMut::new();
        encoder.encode(frame1, &mut buf).unwrap();
        encoder.encode(frame2, &mut buf).unwrap();

        let mut decoder = Decoder::new(Role::Server, 1 << 20);
        let r1 = decoder.decode(&mut buf).unwrap().unwrap();
        assert_eq!(r1.into_payload().as_ref(), b"first");
        let r2 = decoder.decode(&mut buf).unwrap().unwrap();
        assert_eq!(r2.into_payload().as_ref(), b"second");
        assert!(decoder.decode(&mut buf).unwrap().is_none());
    }
}
