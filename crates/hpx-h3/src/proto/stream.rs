use std::{
    convert::TryFrom,
    fmt::{self, Display},
    ops::Add,
};

use bytes::{Buf, BufMut};

use super::{
    coding::{BufExt, BufMutExt, Decode, Encode, UnexpectedEnd},
    varint::VarInt,
};
use crate::webtransport::SessionId;

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct StreamType(u64);

macro_rules! stream_types {
    {$($name:ident = $val:expr,)*} => {
        impl StreamType {
            $(pub const $name: StreamType = StreamType($val);)*
        }
    }
}

stream_types! {
    CONTROL = 0x00,
    PUSH = 0x01,
    ENCODER = 0x02,
    DECODER = 0x03,
    WEBTRANSPORT_BIDI = 0x41,
    WEBTRANSPORT_UNI = 0x54,
}

impl StreamType {
    pub const MAX_ENCODED_SIZE: usize = VarInt::MAX_SIZE;

    pub const fn value(&self) -> u64 {
        self.0
    }
    /// returns a StreamType type with random number of the 0x1f * N + 0x21
    /// format within the range of the Varint implementation
    pub fn grease() -> Self {
        StreamType(fastrand::u64(0..0x210842108421083) * 0x1f + 0x21)
    }

    pub const fn from_value(value: u64) -> Self {
        StreamType(value)
    }
}

impl Decode for StreamType {
    fn decode<B: Buf>(buf: &mut B) -> Result<Self, UnexpectedEnd> {
        Ok(StreamType(buf.get_var()?))
    }
}

impl Encode for StreamType {
    fn encode<W: BufMut>(&self, buf: &mut W) {
        buf.write_var(self.0);
    }
}

impl fmt::Display for StreamType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            &StreamType::CONTROL => write!(f, "Control"),
            &StreamType::ENCODER => write!(f, "Encoder"),
            &StreamType::DECODER => write!(f, "Decoder"),
            &StreamType::WEBTRANSPORT_UNI => write!(f, "WebTransportUni"),
            x => write!(f, "StreamType({})", x.0),
        }
    }
}

/// Identifier for a stream
#[derive(Debug, Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct StreamId(#[cfg(not(test))] u64, #[cfg(test)] pub(crate) u64);

impl fmt::Display for StreamId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let initiator = match self.initiator() {
            Side::Client => "client",
            Side::Server => "server",
        };
        let dir = match self.dir() {
            Dir::Uni => "uni",
            Dir::Bi => "bi",
        };
        write!(
            f,
            "{} {}directional stream {}",
            initiator,
            dir,
            self.index()
        )
    }
}

impl StreamId {
    pub(crate) const FIRST_REQUEST: Self = Self::new(0, Dir::Bi, Side::Client);

    /// Is this a client-initiated request?
    pub fn is_request(&self) -> bool {
        self.dir() == Dir::Bi && self.initiator() == Side::Client
    }

    /// Is this a server push?
    pub fn is_push(&self) -> bool {
        self.dir() == Dir::Uni && self.initiator() == Side::Server
    }

    /// Which side of a connection initiated the stream
    pub(crate) const fn initiator(self) -> Side {
        if self.0 & 0x1 == 0 {
            Side::Client
        } else {
            Side::Server
        }
    }

    /// Create a new StreamId
    const fn new(index: u64, dir: Dir, initiator: Side) -> Self {
        StreamId((index) << 2 | (dir as u64) << 1 | initiator as u64)
    }

    /// Distinguishes streams of the same initiator and directionality
    pub const fn index(self) -> u64 {
        self.0 >> 2
    }

    /// Which directions data flows in
    const fn dir(self) -> Dir {
        if self.0 & 0x2 == 0 { Dir::Bi } else { Dir::Uni }
    }

    #[allow(missing_docs)]
    pub const fn into_inner(self) -> u64 {
        self.0
    }
}

impl TryFrom<u64> for StreamId {
    type Error = InvalidStreamId;
    fn try_from(v: u64) -> Result<Self, Self::Error> {
        if v > VarInt::MAX.0 {
            return Err(InvalidStreamId(v));
        }
        Ok(Self(v))
    }
}

impl From<VarInt> for StreamId {
    fn from(v: VarInt) -> Self {
        Self(v.0)
    }
}

impl From<StreamId> for VarInt {
    fn from(v: StreamId) -> Self {
        Self(v.0)
    }
}

/// Invalid StreamId, for example because it's too large
#[derive(Debug, PartialEq)]
pub struct InvalidStreamId(pub(crate) u64);

impl Display for InvalidStreamId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid stream id: {:x}", self.0)
    }
}

impl Encode for StreamId {
    fn encode<B: bytes::BufMut>(&self, buf: &mut B) {
        VarInt::from_u64(self.0).unwrap().encode(buf);
    }
}

impl Add<usize> for StreamId {
    type Output = StreamId;

    #[allow(clippy::suspicious_arithmetic_impl)]
    fn add(self, rhs: usize) -> Self::Output {
        let index = u64::min(
            u64::saturating_add(self.index(), rhs as u64),
            VarInt::MAX.0 >> 2,
        );
        Self::new(index, self.dir(), self.initiator())
    }
}

impl From<SessionId> for StreamId {
    fn from(value: SessionId) -> Self {
        Self(value.into_inner())
    }
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum Side {
    /// The initiator of a connection
    Client = 0,
    /// The acceptor of a connection
    Server = 1,
}

/// Whether a stream communicates data in both directions or only from the initiator
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
enum Dir {
    /// Data flows in both directions
    Bi = 0,
    /// Data flows only from the stream's initiator
    Uni = 1,
}

#[cfg(test)]
mod tests {
    use bytes::{Buf, BytesMut};

    use super::*;

    #[test]
    fn stream_type_values_and_display() {
        assert_eq!(StreamType::CONTROL.value(), 0x00);
        assert_eq!(StreamType::PUSH.value(), 0x01);
        assert_eq!(StreamType::ENCODER.value(), 0x02);
        assert_eq!(StreamType::DECODER.value(), 0x03);
        assert_eq!(StreamType::WEBTRANSPORT_BIDI.value(), 0x41);
        assert_eq!(StreamType::WEBTRANSPORT_UNI.value(), 0x54);
        assert_eq!(StreamType::from_value(42).value(), 42);

        assert_eq!(StreamType::CONTROL.to_string(), "Control");
        assert_eq!(StreamType::ENCODER.to_string(), "Encoder");
        assert_eq!(StreamType::DECODER.to_string(), "Decoder");
        assert_eq!(StreamType::WEBTRANSPORT_UNI.to_string(), "WebTransportUni");
        assert_eq!(StreamType::PUSH.to_string(), "StreamType(1)");
        assert_eq!(StreamType::MAX_ENCODED_SIZE, VarInt::MAX_SIZE);
    }

    #[test]
    fn grease_stream_types_follow_the_reserved_pattern() {
        for _ in 0..64 {
            let value = StreamType::grease().value();
            assert_eq!(value % 0x1f, 0x21 % 0x1f);
        }
    }

    #[test]
    fn stream_type_encodes_and_decodes() {
        let mut buf = BytesMut::new();
        StreamType::WEBTRANSPORT_UNI.encode(&mut buf);
        let decoded = StreamType::decode(&mut buf.freeze()).expect("decode");
        assert_eq!(decoded, StreamType::WEBTRANSPORT_UNI);

        let mut empty = BytesMut::new().freeze();
        assert!(StreamType::decode(&mut empty).is_err());
    }

    #[test]
    fn stream_id_try_from_rejects_too_large_values() {
        assert_eq!(StreamId::try_from(4).expect("valid").into_inner(), 4);
        assert!(matches!(
            StreamId::try_from(VarInt::MAX.0 + 1),
            Err(InvalidStreamId(value)) if value == VarInt::MAX.0 + 1
        ));
        assert_eq!(
            InvalidStreamId(VarInt::MAX.0 + 1).to_string(),
            format!("invalid stream id: {:x}", VarInt::MAX.0 + 1)
        );
    }

    #[test]
    fn stream_id_direction_and_display() {
        let client_bidi = StreamId::try_from(0).expect("client bidi");
        assert!(client_bidi.is_request());
        assert!(!client_bidi.is_push());
        assert_eq!(client_bidi.index(), 0);
        assert_eq!(client_bidi.to_string(), "client bidirectional stream 0");

        let client_uni = StreamId::try_from(0b10).expect("client uni");
        assert!(!client_uni.is_request());
        assert!(!client_uni.is_push());
        assert_eq!(client_uni.to_string(), "client unidirectional stream 0");

        let server_bidi = StreamId::try_from(0b01).expect("server bidi");
        assert!(!server_bidi.is_request());
        assert!(!server_bidi.is_push());
        assert_eq!(server_bidi.to_string(), "server bidirectional stream 0");

        let server_uni = StreamId::try_from(0b11).expect("server uni");
        assert!(!server_uni.is_request());
        assert!(server_uni.is_push());
        assert_eq!(server_uni.to_string(), "server unidirectional stream 0");

        let request = StreamId::try_from(5 << 2).expect("request");
        assert_eq!(request.index(), 5);
        assert_eq!(request.into_inner(), 20);
    }

    #[test]
    fn stream_id_add_saturates() {
        let id = StreamId::try_from(0).expect("id");
        assert_eq!((id + 3).index(), 3);
        let saturated = id + usize::MAX;
        assert_eq!(saturated.index(), VarInt::MAX.0 >> 2);
    }

    #[test]
    fn stream_id_round_trips_through_varint_and_bytes() {
        let id = StreamId::try_from(8).expect("id");
        let varint = VarInt::from(id);
        assert_eq!(varint.0, 8);
        assert_eq!(StreamId::from(varint), id);

        let mut buf = BytesMut::new();
        id.encode(&mut buf);
        assert_eq!(buf.freeze().remaining(), 1);

        let session = SessionId::try_from(8).expect("session");
        assert_eq!(StreamId::from(session), id);
        assert_eq!(
            SessionId::try_from(VarInt::MAX.0)
                .expect("max")
                .into_inner(),
            VarInt::MAX.0
        );
        assert!(SessionId::try_from(VarInt::MAX.0 + 1).is_err());
    }
}
