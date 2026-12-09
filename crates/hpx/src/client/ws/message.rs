//! WebSocket message types and utilities
//!
//! This module provides WebSocket message types offering an ergonomic API
//! for working with WebSocket communications.

use std::{fmt, ops::Deref};

use bytes::Bytes;

use crate::Error;

/// UTF-8 wrapper for String.
///
/// An [Utf8Bytes] is always guaranteed to contain valid UTF-8.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Utf8Bytes(String);

impl Utf8Bytes {
    /// Creates from a static str.
    #[inline]
    pub fn from_static(str: &'static str) -> Self {
        Self(str.to_string())
    }

    /// Returns as a string slice.
    #[inline]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Deref for Utf8Bytes {
    type Target = str;

    /// ```
    /// use hpx::ws::message::Utf8Bytes;
    ///
    /// /// Example fn that takes a str slice
    /// fn a(s: &str) {}
    ///
    /// let data = Utf8Bytes::from_static("foo123");
    ///
    /// // auto-deref as arg
    /// a(&data);
    ///
    /// // deref to str methods
    /// assert_eq!(data.len(), 6);
    /// ```
    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

impl fmt::Display for Utf8Bytes {
    #[inline]
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl TryFrom<Bytes> for Utf8Bytes {
    type Error = std::str::Utf8Error;

    #[inline]
    fn try_from(bytes: Bytes) -> Result<Self, Self::Error> {
        let s = std::str::from_utf8(&bytes)?.to_string();
        Ok(Self(s))
    }
}

impl TryFrom<Vec<u8>> for Utf8Bytes {
    type Error = std::str::Utf8Error;

    #[inline]
    fn try_from(v: Vec<u8>) -> Result<Self, Self::Error> {
        let s = String::from_utf8(v).map_err(|e| e.utf8_error())?;
        Ok(Self(s))
    }
}

impl From<String> for Utf8Bytes {
    #[inline]
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for Utf8Bytes {
    #[inline]
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

impl From<&String> for Utf8Bytes {
    #[inline]
    fn from(s: &String) -> Self {
        Self(s.clone())
    }
}

impl From<Utf8Bytes> for Bytes {
    #[inline]
    fn from(val: Utf8Bytes) -> Self {
        Self::from(val.0)
    }
}

impl<T> PartialEq<T> for Utf8Bytes
where
    for<'a> &'a str: PartialEq<T>,
{
    /// ```
    /// use hpx::ws::message::Utf8Bytes;
    /// let payload = Utf8Bytes::from_static("foo123");
    /// assert_eq!(payload, "foo123");
    /// assert_eq!(payload, "foo123".to_string());
    /// assert_eq!(payload, &"foo123".to_string());
    /// assert_eq!(payload, std::borrow::Cow::from("foo123"));
    /// ```
    #[inline]
    fn eq(&self, other: &T) -> bool {
        self.as_str() == *other
    }
}

/// Status code used to indicate why an endpoint is closing the WebSocket connection.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct CloseCode(pub(super) u16);

impl CloseCode {
    //! Constants for [`CloseCode`]s.

    /// Indicates a normal closure, meaning that the purpose for which the connection was
    /// established has been fulfilled.
    pub const NORMAL: Self = Self(1000);

    /// Indicates that an endpoint is "going away", such as a server going down or a browser having
    /// navigated away from a page.
    pub const AWAY: Self = Self(1001);

    /// Indicates that an endpoint is terminating the connection due to a protocol error.
    pub const PROTOCOL: Self = Self(1002);

    /// Indicates that an endpoint is terminating the connection because it has received a type of
    /// data that it cannot accept.
    ///
    /// For example, an endpoint MAY send this if it understands only text data, but receives a
    /// binary message.
    pub const UNSUPPORTED: Self = Self(1003);

    /// Indicates that no status code was included in a closing frame.
    pub const STATUS: Self = Self(1005);

    /// Indicates an abnormal closure.
    pub const ABNORMAL: Self = Self(1006);

    /// Indicates that an endpoint is terminating the connection because it has received data
    /// within a message that was not consistent with the type of the message.
    ///
    /// For example, an endpoint received non-UTF-8 RFC3629 data within a text message.
    pub const INVALID: Self = Self(1007);

    /// Indicates that an endpoint is terminating the connection because it has received a message
    /// that violates its policy.
    ///
    /// This is a generic status code that can be returned when there is
    /// no other more suitable status code (e.g., `UNSUPPORTED` or `SIZE`) or if there is a need to
    /// hide specific details about the policy.
    pub const POLICY: Self = Self(1008);

    /// Indicates that an endpoint is terminating the connection because it has received a message
    /// that is too big for it to process.
    pub const SIZE: Self = Self(1009);

    /// Indicates that an endpoint (client) is terminating the connection because the server
    /// did not respond to extension negotiation correctly.
    ///
    /// Specifically, the client has expected the server to negotiate one or more extension(s),
    /// but the server didn't return them in the response message of the WebSocket handshake.
    /// The list of extensions that are needed should be given as the reason for closing.
    /// Note that this status code is not used by the server,
    /// because it can fail the WebSocket handshake instead.
    pub const EXTENSION: Self = Self(1010);

    /// Indicates that a server is terminating the connection because it encountered an unexpected
    /// condition that prevented it from fulfilling the request.
    pub const ERROR: Self = Self(1011);

    /// Indicates that the server is restarting.
    pub const RESTART: Self = Self(1012);

    /// Indicates that the server is overloaded and the client should either connect to a different
    /// IP (when multiple targets exist), or reconnect to the same IP when a user has performed an
    /// action.
    pub const AGAIN: Self = Self(1013);
}

impl From<CloseCode> for u16 {
    #[inline]
    fn from(code: CloseCode) -> Self {
        code.0
    }
}

impl From<u16> for CloseCode {
    #[inline]
    fn from(code: u16) -> Self {
        Self(code)
    }
}

/// A struct representing the close command.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct CloseFrame {
    /// The reason as a code.
    pub code: CloseCode,
    /// The reason as text string.
    pub reason: Utf8Bytes,
}

/// A WebSocket message.
#[derive(Debug, Eq, PartialEq, Clone)]
pub enum Message {
    /// A text WebSocket message
    Text(Utf8Bytes),
    /// A binary WebSocket message
    Binary(Bytes),
    /// A ping message with the specified payload
    Ping(Bytes),
    /// A pong message with the specified payload
    Pong(Bytes),
    /// A close message with the optional close frame.
    Close(Option<CloseFrame>),
}

impl Message {
    /// Returns the payload length of the message in bytes.
    ///
    /// Text messages count their UTF-8 encoded length, binary/ping/pong
    /// messages count their raw payload, and close frames count their reason.
    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Self::Text(text) => text.as_str().len(),
            Self::Binary(data) | Self::Ping(data) | Self::Pong(data) => data.len(),
            Self::Close(None) => 0,
            Self::Close(Some(frame)) => frame.reason.as_str().len(),
        }
    }

    /// Returns `true` if the message has an empty payload.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Consume the WebSocket and return it as binary data.
    pub fn into_data(self) -> Bytes {
        match self {
            Self::Text(string) => Bytes::from(string),
            Self::Binary(data) | Self::Ping(data) | Self::Pong(data) => data,
            Self::Close(None) => Bytes::new(),
            Self::Close(Some(frame)) => Bytes::from(frame.reason),
        }
    }

    /// Attempt to consume the WebSocket message and convert it to a Utf8Bytes.
    pub fn into_text(self) -> crate::Result<Utf8Bytes> {
        match self {
            Self::Text(string) => Ok(string),
            Self::Binary(data) | Self::Ping(data) | Self::Pong(data) => {
                Utf8Bytes::try_from(data).map_err(Error::decode)
            }
            Self::Close(None) => Ok(Utf8Bytes::default()),
            Self::Close(Some(frame)) => Ok(frame.reason),
        }
    }

    /// Attempt to get a &str from the WebSocket message,
    /// this will try to convert binary data to utf8.
    pub fn to_text(&self) -> crate::Result<&str> {
        match *self {
            Self::Text(ref string) => Ok(string.as_str()),
            Self::Binary(ref data) | Self::Ping(ref data) | Self::Pong(ref data) => {
                std::str::from_utf8(data).map_err(Error::decode)
            }
            Self::Close(None) => Ok(""),
            Self::Close(Some(ref frame)) => Ok(&frame.reason),
        }
    }
}

impl Message {
    /// Create a new text WebSocket message from a stringable.
    pub fn text<S>(string: S) -> Self
    where
        S: Into<Utf8Bytes>,
    {
        Self::Text(string.into())
    }

    /// Create a new binary WebSocket message by converting to `Bytes`.
    pub fn binary<B>(bin: B) -> Self
    where
        B: Into<Bytes>,
    {
        Self::Binary(bin.into())
    }

    /// Create a new ping WebSocket message by converting to `Bytes`.
    pub fn ping<B>(bin: B) -> Self
    where
        B: Into<Bytes>,
    {
        Self::Ping(bin.into())
    }

    /// Create a new pong WebSocket message by converting to `Bytes`.
    pub fn pong<B>(bin: B) -> Self
    where
        B: Into<Bytes>,
    {
        Self::Pong(bin.into())
    }

    /// Create a new close WebSocket message with an optional close frame.
    pub fn close<C>(close: C) -> Self
    where
        C: Into<Option<CloseFrame>>,
    {
        Self::Close(close.into())
    }
}

impl From<String> for Message {
    fn from(string: String) -> Self {
        Self::Text(string.into())
    }
}

impl<'s> From<&'s str> for Message {
    fn from(string: &'s str) -> Self {
        Self::Text(string.into())
    }
}

impl<'b> From<&'b [u8]> for Message {
    fn from(data: &'b [u8]) -> Self {
        Self::Binary(Bytes::copy_from_slice(data))
    }
}

impl From<Vec<u8>> for Message {
    fn from(data: Vec<u8>) -> Self {
        Self::Binary(data.into())
    }
}

impl From<Message> for Vec<u8> {
    fn from(msg: Message) -> Self {
        msg.into_data().to_vec()
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;

    #[test]
    fn utf8_bytes_conversions() {
        let value = Utf8Bytes::from_static("hello");
        assert_eq!(value.as_str(), "hello");
        assert_eq!(value.len(), 5);
        assert_eq!(value.to_string(), "hello");
        assert_eq!(value, "hello");
        assert_eq!(value, "hello".to_string());

        let from_string = Utf8Bytes::from(String::from("owned"));
        assert_eq!(from_string.as_str(), "owned");
        let by_ref = Utf8Bytes::from(&String::from("borrowed"));
        assert_eq!(by_ref.as_str(), "borrowed");
        let from_str: Utf8Bytes = "slice".into();
        assert_eq!(from_str.as_str(), "slice");

        let from_bytes = Utf8Bytes::try_from(Bytes::from_static(b"bytes")).expect("bytes");
        assert_eq!(from_bytes.as_str(), "bytes");
        assert!(Utf8Bytes::try_from(Bytes::from_static(&[0xff])).is_err());

        let from_vec = Utf8Bytes::try_from(b"vector".to_vec()).expect("vector");
        assert_eq!(from_vec.as_str(), "vector");
        assert!(Utf8Bytes::try_from(vec![0xff]).is_err());

        let raw: Bytes = Utf8Bytes::from_static("out").into();
        assert_eq!(raw, Bytes::from_static(b"out"));

        assert_eq!(Utf8Bytes::default(), "");
    }

    #[test]
    fn close_code_conversions_and_constants() {
        assert_eq!(u16::from(CloseCode::NORMAL), 1000);
        assert_eq!(u16::from(CloseCode::AWAY), 1001);
        assert_eq!(u16::from(CloseCode::PROTOCOL), 1002);
        assert_eq!(u16::from(CloseCode::UNSUPPORTED), 1003);
        assert_eq!(u16::from(CloseCode::STATUS), 1005);
        assert_eq!(u16::from(CloseCode::ABNORMAL), 1006);
        assert_eq!(u16::from(CloseCode::INVALID), 1007);
        assert_eq!(u16::from(CloseCode::POLICY), 1008);
        assert_eq!(u16::from(CloseCode::SIZE), 1009);
        assert_eq!(u16::from(CloseCode::EXTENSION), 1010);
        assert_eq!(u16::from(CloseCode::ERROR), 1011);
        assert_eq!(u16::from(CloseCode::RESTART), 1012);
        assert_eq!(u16::from(CloseCode::AGAIN), 1013);
        assert_eq!(CloseCode::from(4321), CloseCode(4321));
    }

    #[test]
    fn message_lengths_and_empty_flags() {
        assert_eq!(Message::text("héllo").len(), 6);
        assert!(!Message::text("x").is_empty());
        assert!(Message::text("").is_empty());
        assert_eq!(Message::binary(Bytes::from_static(b"abc")).len(), 3);
        assert_eq!(Message::ping(Bytes::from_static(b"ab")).len(), 2);
        assert_eq!(Message::pong(Bytes::from_static(b"a")).len(), 1);
        assert_eq!(Message::close(None).len(), 0);
        let frame = CloseFrame {
            code: CloseCode::NORMAL,
            reason: Utf8Bytes::from_static("bye"),
        };
        assert_eq!(Message::Close(Some(frame)).len(), 3);
    }

    #[test]
    fn message_into_data_covers_all_variants() {
        assert_eq!(Message::text("abc").into_data(), Bytes::from_static(b"abc"));
        assert_eq!(
            Message::binary(Bytes::from_static(b"bin")).into_data(),
            Bytes::from_static(b"bin")
        );
        assert_eq!(
            Message::ping(Bytes::from_static(b"ping")).into_data(),
            Bytes::from_static(b"ping")
        );
        assert_eq!(
            Message::pong(Bytes::from_static(b"pong")).into_data(),
            Bytes::from_static(b"pong")
        );
        assert_eq!(Message::close(None).into_data(), Bytes::new());
        let frame = CloseFrame {
            code: CloseCode::AWAY,
            reason: Utf8Bytes::from_static("reason"),
        };
        assert_eq!(
            Message::Close(Some(frame)).into_data(),
            Bytes::from_static(b"reason")
        );
    }

    #[test]
    fn message_into_text_covers_all_variants() {
        assert_eq!(
            Message::text("text").into_text().expect("text").as_str(),
            "text"
        );
        assert_eq!(
            Message::binary(Bytes::from_static(b"utf8"))
                .into_text()
                .expect("binary")
                .as_str(),
            "utf8"
        );
        assert!(
            Message::binary(Bytes::from_static(&[0xff]))
                .into_text()
                .is_err()
        );
        assert!(
            Message::ping(Bytes::from_static(&[0xff]))
                .into_text()
                .is_err()
        );
        assert!(
            Message::pong(Bytes::from_static(&[0xff]))
                .into_text()
                .is_err()
        );
        assert_eq!(
            Message::close(None).into_text().expect("close").as_str(),
            ""
        );
        let frame = CloseFrame {
            code: CloseCode::NORMAL,
            reason: Utf8Bytes::from_static("closed"),
        };
        assert_eq!(
            Message::Close(Some(frame))
                .into_text()
                .expect("close frame")
                .as_str(),
            "closed"
        );
    }

    #[test]
    fn message_to_text_covers_all_variants() {
        assert_eq!(Message::text("text").to_text().expect("text"), "text");
        assert_eq!(
            Message::binary(Bytes::from_static(b"utf8"))
                .to_text()
                .expect("binary"),
            "utf8"
        );
        assert!(
            Message::binary(Bytes::from_static(&[0xff]))
                .to_text()
                .is_err()
        );
        assert!(
            Message::ping(Bytes::from_static(&[0xff]))
                .to_text()
                .is_err()
        );
        assert!(
            Message::pong(Bytes::from_static(&[0xff]))
                .to_text()
                .is_err()
        );
        assert_eq!(Message::close(None).to_text().expect("close"), "");
        let frame = CloseFrame {
            code: CloseCode::NORMAL,
            reason: Utf8Bytes::from_static("closed"),
        };
        assert_eq!(
            Message::Close(Some(frame)).to_text().expect("close frame"),
            "closed"
        );
    }

    #[test]
    fn message_from_impls() {
        assert_eq!(
            Message::from(String::from("owned")),
            Message::Text(Utf8Bytes::from_static("owned"))
        );
        assert_eq!(
            Message::from("borrowed"),
            Message::Text(Utf8Bytes::from_static("borrowed"))
        );
        assert_eq!(
            Message::from(&b"raw"[..]),
            Message::Binary(Bytes::from_static(b"raw"))
        );
        assert_eq!(
            Message::from(vec![1u8, 2, 3]),
            Message::Binary(Bytes::from_static(&[1, 2, 3]))
        );
        let raw: Vec<u8> = Message::text("bytes").into();
        assert_eq!(raw, b"bytes");
    }

    #[test]
    fn constructors_build_expected_variants() {
        assert_eq!(Message::text("t"), Message::Text("t".into()));
        assert_eq!(
            Message::binary(&b"b"[..]),
            Message::Binary(Bytes::from_static(b"b"))
        );
        assert_eq!(
            Message::ping(&b"p"[..]),
            Message::Ping(Bytes::from_static(b"p"))
        );
        assert_eq!(
            Message::pong(&b"p"[..]),
            Message::Pong(Bytes::from_static(b"p"))
        );
        assert_eq!(Message::close(None), Message::Close(None));
    }
}
