mod bitwin;
mod decode;
mod encode;

use std::{convert::TryInto, fmt, num::TryFromIntError};

use bytes::{Buf, BufMut};

use self::encode::encode_into;
pub use self::{
    bitwin::BitWindow,
    decode::{Error as HuffmanDecodingError, HpackStringDecode},
    encode::Error as HuffmanEncodingError,
};
use crate::qpack::prefix_int::{self, Error as IntegerError};

#[derive(Debug, PartialEq)]
pub enum Error {
    UnexpectedEnd,
    Integer(IntegerError),
    HuffmanDecoding(HuffmanDecodingError),
    HuffmanEncoding(HuffmanEncodingError),
    BufSize(TryFromIntError),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::UnexpectedEnd => write!(f, "unexpected end"),
            Error::Integer(e) => write!(f, "could not parse integer: {}", e),
            Error::HuffmanDecoding(e) => write!(f, "Huffman decode failed: {:?}", e),
            Error::HuffmanEncoding(e) => write!(f, "Huffman encode failed: {:?}", e),
            Error::BufSize(_) => write!(f, "number in buffer wrong size"),
        }
    }
}

pub fn decode<B: Buf>(size: u8, buf: &mut B) -> Result<Vec<u8>, Error> {
    let (flags, len) = prefix_int::decode(size - 1, buf)?;
    let len: usize = len.try_into()?;
    if buf.remaining() < len {
        return Err(Error::UnexpectedEnd);
    }

    let payload = buf.copy_to_bytes(len);
    let value = if flags & 1 == 0 {
        payload.to_vec()
    } else {
        // A Huffman symbol is at least 5 bits, so decoding expands at most to
        // 8/5 of the payload. Pre-sizing avoids the two allocations the old
        // path made (a Vec copy of the payload plus a growing output Vec).
        let mut decoded = Vec::with_capacity(payload.len().saturating_mul(2));
        for byte in payload.as_ref().hpack_decode() {
            decoded.push(byte?);
        }
        decoded
    };
    Ok(value)
}

pub fn encode<B: BufMut>(
    size: u8,
    flags: u8,
    value: &[u8],
    scratch: &mut Vec<u8>,
    buf: &mut B,
) -> Result<(), Error> {
    encode_into(value, scratch)?;
    let len: u64 = match scratch.len().try_into() {
        Ok(len) => len,
        Err(error) => {
            scratch.clear();
            return Err(error.into());
        }
    };
    prefix_int::encode(size - 1, flags << 1 | 1, len, buf);
    buf.put_slice(scratch);
    scratch.clear();
    Ok(())
}

impl From<HuffmanEncodingError> for Error {
    fn from(error: HuffmanEncodingError) -> Self {
        Error::HuffmanEncoding(error)
    }
}

impl From<IntegerError> for Error {
    fn from(error: IntegerError) -> Self {
        match error {
            IntegerError::UnexpectedEnd => Error::UnexpectedEnd,
            e => Error::Integer(e),
        }
    }
}

impl From<HuffmanDecodingError> for Error {
    fn from(error: HuffmanDecodingError) -> Self {
        Error::HuffmanDecoding(error)
    }
}

impl From<TryFromIntError> for Error {
    fn from(error: TryFromIntError) -> Self {
        Error::BufSize(error)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use assert_matches::assert_matches;

    use super::*;

    #[test]
    fn codec_6() {
        let mut buf = Vec::new();
        let mut scratch = Vec::new();
        encode(6, 0b01, b"name without ref", &mut scratch, &mut buf).unwrap();
        let mut read = Cursor::new(&buf);
        assert_eq!(
            &buf,
            &[
                0b0110_1100,
                168,
                116,
                149,
                79,
                6,
                76,
                231,
                181,
                42,
                88,
                89,
                127
            ]
        );
        assert_eq!(decode(6, &mut read).unwrap(), b"name without ref");
    }

    #[test]
    fn codec_8() {
        let mut buf = Vec::new();
        let mut scratch = Vec::new();
        encode(8, 0b01, b"name with ref", &mut scratch, &mut buf).unwrap();
        let mut read = Cursor::new(&buf);
        assert_eq!(
            &buf,
            &[0b1000_1010, 168, 116, 149, 79, 6, 76, 234, 88, 89, 127]
        );
        assert_eq!(decode(8, &mut read).unwrap(), b"name with ref");
    }

    #[test]
    fn codec_8_empty() {
        let mut buf = Vec::new();
        let mut scratch = Vec::new();
        encode(8, 0b01, b"", &mut scratch, &mut buf).unwrap();
        let mut read = Cursor::new(&buf);
        assert_eq!(&buf, &[0b1000_0000]);
        assert_eq!(decode(8, &mut read).unwrap(), b"");
    }

    #[test]
    fn decode_non_huffman() {
        let buf = vec![0b0100_0011, b'b', b'a', b'r'];
        let mut read = Cursor::new(&buf);
        assert_eq!(decode(6, &mut read).unwrap(), b"bar");
    }

    #[test]
    fn decode_too_short() {
        let buf = vec![0b0100_0011, b'b', b'a'];
        let mut read = Cursor::new(&buf);
        assert_matches!(decode(6, &mut read), Err(Error::UnexpectedEnd));
    }

    #[test]
    fn encode_reuses_its_scratch_buffer_without_leaking() {
        let mut scratch = Vec::new();
        let mut first = Vec::new();
        encode(6, 0, b"first", &mut scratch, &mut first).unwrap();
        let mut second = Vec::new();
        encode(6, 0, b"second", &mut scratch, &mut second).unwrap();

        let mut first_read = Cursor::new(&first);
        assert_eq!(decode(6, &mut first_read).unwrap(), b"first");
        let mut second_read = Cursor::new(&second);
        assert_eq!(decode(6, &mut second_read).unwrap(), b"second");
    }

    #[test]
    fn encode_with_explicit_scratch_is_stable_and_cleared() {
        let mut scratch = Vec::new();
        let mut first = Vec::new();
        encode(6, 0b01, b"name without ref", &mut scratch, &mut first).unwrap();
        let reused_capacity = scratch.capacity();
        assert!(reused_capacity > 0);
        assert!(scratch.is_empty());

        let mut second = Vec::new();
        encode(8, 0b01, b"name with ref", &mut scratch, &mut second).unwrap();
        assert_eq!(scratch.capacity(), reused_capacity);
        assert!(scratch.is_empty());

        let mut third = Vec::new();
        encode(6, 0b01, b"name without ref", &mut scratch, &mut third).unwrap();
        assert_eq!(scratch.capacity(), reused_capacity);
        assert!(scratch.is_empty());

        let expected_first = [
            0b0110_1100,
            168,
            116,
            149,
            79,
            6,
            76,
            231,
            181,
            42,
            88,
            89,
            127,
        ];
        let expected_second = [0b1000_1010, 168, 116, 149, 79, 6, 76, 234, 88, 89, 127];
        assert_eq!(&first, &expected_first);
        assert_eq!(&second, &expected_second);
        assert_eq!(&third, &expected_first);
    }

    #[test]
    fn error_display_and_conversions_cover_their_variants() {
        assert_eq!(Error::UnexpectedEnd.to_string(), "unexpected end");
        assert_eq!(
            Error::from(IntegerError::Overflow).to_string(),
            "could not parse integer: value overflow"
        );
        assert_eq!(
            Error::from(u8::try_from(300u16).unwrap_err()).to_string(),
            "number in buffer wrong size"
        );

        let decoding = Error::HuffmanDecoding(HuffmanDecodingError::MissingBits(BitWindow::new()));
        assert!(decoding.to_string().starts_with("Huffman decode failed:"));
    }
}
