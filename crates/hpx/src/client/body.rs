use std::{
    fmt,
    pin::Pin,
    task::{Context, Poll, ready},
};

use bytes::Bytes;
use http_body::{Body as HttpBody, SizeHint};
use http_body_util::{BodyExt, combinators::BoxBody};
use pin_project_lite::pin_project;
#[cfg(feature = "stream")]
use {tokio::fs::File, tokio_util::io::ReaderStream};

use super::http::InnerResponseBody;
use crate::error::{BoxError, Error};

pin_project! {
    /// An request body.
    pub struct Body {
        #[pin]
        inner: BodyInner,
    }
}

pin_project! {
    /// A stable, erased response body type for client middleware boundaries.
    pub struct ClientResponseBody {
        #[pin]
        inner: ClientResponseBodyInner,
    }
}

pin_project! {
    #[project = BodyInnerProj]
    enum BodyInner {
        Reusable {
            bytes: Bytes,
        },
        Client {
            #[pin]
            body: Pin<Box<ClientResponseBody>>,
        },
        Boxed {
            #[pin]
            body: BoxBody<Bytes, BoxError>,
        },
    }
}

pin_project! {
    #[project = ClientResponseBodyInnerProj]
    enum ClientResponseBodyInner {
        Reusable {
            bytes: Bytes,
        },
        Inner {
            #[pin]
            body: InnerResponseBody,
        },
        Boxed {
            #[pin]
            body: BoxBody<Bytes, BoxError>,
        },
    }
}

/// Generates the common methods shared between `Body` and `ClientResponseBody`.
/// Both types follow the same three-variant pattern (Reusable / Streaming / Boxed)
/// with identical logic for the reusable variant.
macro_rules! impl_body_common {
    ($ty:ident, $inner:ident) => {
        impl $ty {
            /// Returns the reusable bytes if the body is an in-memory buffer.
            #[inline]
            const fn reusable_bytes(&self) -> Option<&Bytes> {
                match &self.inner {
                    $inner::Reusable { bytes } => Some(bytes),
                    _ => None,
                }
            }

            /// Clones the body if it is a reusable buffer.
            #[inline]
            pub(crate) fn try_clone_inner(&self) -> Option<Bytes> {
                self.reusable_bytes().cloned()
            }
        }
    };
}

impl_body_common!(Body, BodyInner);
impl_body_common!(ClientResponseBody, ClientResponseBodyInner);

// Body::as_bytes also checks the Client variant, which wraps a
// ClientResponseBody that may itself hold reusable bytes.
impl Body {
    #[cfg_attr(not(test), expect(dead_code))]
    pub(crate) fn as_bytes(&self) -> Option<&[u8]> {
        if let Some(bytes) = self.reusable_bytes() {
            return Some(bytes.as_ref());
        }
        match &self.inner {
            BodyInner::Client { body } => body.as_ref().get_ref().as_bytes(),
            _ => None,
        }
    }
}

// ClientResponseBody::as_bytes only needs to check the reusable variant.
impl ClientResponseBody {
    #[cfg_attr(not(test), expect(dead_code))]
    pub(crate) fn as_bytes(&self) -> Option<&[u8]> {
        self.reusable_bytes().map(Bytes::as_ref)
    }
}

pin_project! {
    /// We can't use `map_frame()` because that loses the hint data (for good reason).
    /// But we aren't transforming the data.
    struct IntoBytesBody<B> {
        #[pin]
        inner: B,
    }
}

// ===== impl Body =====

impl Body {
    /// Wrap a [`HttpBody`] in a box inside `Body`.
    ///
    /// # Example
    ///
    /// ```
    /// # use hpx::Body;
    /// # use futures_util;
    /// # fn main() {
    /// let content = "hello,world!".to_string();
    ///
    /// let body = Body::wrap(content);
    /// # }
    /// ```
    pub fn wrap<B>(inner: B) -> Self
    where
        B: HttpBody + Send + Sync + 'static,
        B::Data: Into<Bytes>,
        B::Error: Into<BoxError>,
    {
        Self::boxed(IntoBytesBody { inner }.map_err(Into::into).boxed())
    }

    /// Wrap a futures `Stream` in a box inside `Body`.
    ///
    /// # Example
    ///
    /// ```
    /// # use hpx::Body;
    /// # use futures_util;
    /// # fn main() {
    /// let chunks: Vec<Result<_, ::std::io::Error>> = vec![Ok("hello"), Ok(" "), Ok("world")];
    ///
    /// let stream = futures_util::stream::iter(chunks);
    ///
    /// let body = Body::wrap_stream(stream);
    /// # }
    /// ```
    ///
    /// # Optional
    ///
    /// This requires the `stream` feature to be enabled.
    #[cfg(feature = "stream")]
    #[cfg_attr(docsrs, doc(cfg(feature = "stream")))]
    pub fn wrap_stream<S>(stream: S) -> Self
    where
        S: futures_util::stream::TryStream + Send + 'static,
        S::Error: Into<BoxError>,
        Bytes: From<S::Ok>,
    {
        Self::stream(stream)
    }

    #[cfg(any(feature = "stream", feature = "multipart"))]
    pub(crate) fn stream<S>(stream: S) -> Self
    where
        S: futures_util::stream::TryStream + Send + 'static,
        S::Error: Into<BoxError>,
        Bytes: From<S::Ok>,
    {
        use futures_util::TryStreamExt;
        use http_body::Frame;
        use http_body_util::StreamBody;
        use sync_wrapper::SyncStream;

        let body = StreamBody::new(SyncStream::new(
            stream
                .map_ok(Bytes::from)
                .map_ok(Frame::data)
                .map_err(Into::into),
        ));
        Self::boxed(body.boxed())
    }

    #[inline]
    pub(crate) const fn empty() -> Self {
        Self::reusable(Bytes::new())
    }

    #[inline]
    pub(crate) const fn reusable(chunk: Bytes) -> Self {
        Self {
            inner: BodyInner::Reusable { bytes: chunk },
        }
    }

    #[inline]
    fn boxed(body: BoxBody<Bytes, BoxError>) -> Self {
        Self {
            inner: BodyInner::Boxed { body },
        }
    }

    #[cfg(feature = "multipart")]
    pub(crate) fn content_length(&self) -> Option<u64> {
        match &self.inner {
            BodyInner::Reusable { bytes } => Some(bytes.len() as u64),
            BodyInner::Client { body } => body.size_hint().exact(),
            BodyInner::Boxed { body } => body.size_hint().exact(),
        }
    }

    pub(crate) fn try_clone(&self) -> Option<Self> {
        if let Some(bytes) = self.try_clone_inner() {
            return Some(Self::reusable(bytes));
        }
        match &self.inner {
            BodyInner::Client { body } => body.as_ref().get_ref().try_clone().map(Self::from),
            _ => None,
        }
    }

    /// Get an [`tokio::io::AsyncRead`] adapter for the body.
    ///
    /// This enables efficient streaming of the body using standard async I/O traits.
    ///
    /// # Example
    ///
    /// ```
    /// use hpx::Body;
    /// use tokio::io::AsyncReadExt;
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let body = Body::from("hello world");
    /// let mut reader = body.reader();
    ///
    /// let mut buffer = Vec::new();
    /// reader.read_to_end(&mut buffer).await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Optional
    ///
    /// This requires the optional `stream` feature to be enabled.
    #[cfg(feature = "stream")]
    #[cfg_attr(docsrs, doc(cfg(feature = "stream")))]
    pub fn reader(self) -> impl tokio::io::AsyncRead {
        use futures_util::TryStreamExt;

        tokio_util::io::StreamReader::new(
            http_body_util::BodyDataStream::new(self).map_err(std::io::Error::other),
        )
    }
}

impl Default for Body {
    #[inline]
    fn default() -> Self {
        Self::empty()
    }
}

impl fmt::Debug for Body {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.inner {
            BodyInner::Reusable { bytes } => f.debug_tuple("Body").field(bytes).finish(),
            BodyInner::Client { .. } => f.write_str("Body(ClientResponseBody(..))"),
            BodyInner::Boxed { .. } => f.write_str("Body(..)"),
        }
    }
}

impl ClientResponseBody {
    /// Wrap any compatible HTTP body into the stable client response body type.
    pub fn wrap<B>(inner: B) -> Self
    where
        B: HttpBody + Send + Sync + 'static,
        B::Data: Into<Bytes>,
        B::Error: Into<BoxError>,
    {
        Self::boxed(IntoBytesBody { inner }.map_err(Into::into).boxed())
    }

    #[inline]
    pub(crate) const fn from_inner_response(body: InnerResponseBody) -> Self {
        Self {
            inner: ClientResponseBodyInner::Inner { body },
        }
    }

    #[inline]
    fn boxed(body: BoxBody<Bytes, BoxError>) -> Self {
        Self {
            inner: ClientResponseBodyInner::Boxed { body },
        }
    }

    #[inline]
    const fn reusable(bytes: Bytes) -> Self {
        Self {
            inner: ClientResponseBodyInner::Reusable { bytes },
        }
    }

    #[inline]
    pub(crate) fn try_clone(&self) -> Option<Self> {
        self.try_clone_inner().map(Self::reusable)
    }
}

impl fmt::Debug for ClientResponseBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ClientResponseBody(..)")
    }
}

impl Default for ClientResponseBody {
    fn default() -> Self {
        Self::from(Bytes::new())
    }
}

impl From<BoxBody<Bytes, BoxError>> for ClientResponseBody {
    fn from(body: BoxBody<Bytes, BoxError>) -> Self {
        Self::boxed(body)
    }
}

impl From<Bytes> for ClientResponseBody {
    fn from(bytes: Bytes) -> Self {
        Self::reusable(bytes)
    }
}

impl From<Vec<u8>> for ClientResponseBody {
    fn from(vec: Vec<u8>) -> Self {
        Self::from(Bytes::from(vec))
    }
}

impl From<String> for ClientResponseBody {
    fn from(string: String) -> Self {
        Self::from(Bytes::from(string))
    }
}

impl From<&'static [u8]> for ClientResponseBody {
    fn from(bytes: &'static [u8]) -> Self {
        Self::from(Bytes::from_static(bytes))
    }
}

impl From<&'static str> for ClientResponseBody {
    fn from(string: &'static str) -> Self {
        Self::from(string.as_bytes())
    }
}

impl From<BoxBody<Bytes, BoxError>> for Body {
    #[inline]
    fn from(body: BoxBody<Bytes, BoxError>) -> Self {
        Self::boxed(body)
    }
}

impl From<ClientResponseBody> for Body {
    #[inline]
    fn from(body: ClientResponseBody) -> Self {
        Self {
            inner: BodyInner::Client {
                body: Box::pin(body),
            },
        }
    }
}

impl From<Bytes> for Body {
    #[inline]
    fn from(bytes: Bytes) -> Self {
        Self::reusable(bytes)
    }
}

impl From<Vec<u8>> for Body {
    #[inline]
    fn from(vec: Vec<u8>) -> Self {
        Self::reusable(vec.into())
    }
}

impl From<&'static [u8]> for Body {
    #[inline]
    fn from(s: &'static [u8]) -> Self {
        Self::reusable(Bytes::from_static(s))
    }
}

impl From<String> for Body {
    #[inline]
    fn from(s: String) -> Self {
        Self::reusable(s.into())
    }
}

impl From<&'static str> for Body {
    #[inline]
    fn from(s: &'static str) -> Self {
        s.as_bytes().into()
    }
}

#[cfg(feature = "stream")]
impl From<File> for Body {
    #[inline]
    fn from(file: File) -> Self {
        Self::wrap_stream(ReaderStream::new(file))
    }
}

impl HttpBody for Body {
    type Data = Bytes;
    type Error = Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        match self.as_mut().project().inner.project() {
            BodyInnerProj::Reusable { bytes } => {
                let out = bytes.split_off(0);
                if out.is_empty() {
                    Poll::Ready(None)
                } else {
                    Poll::Ready(Some(Ok(http_body::Frame::data(out))))
                }
            }
            BodyInnerProj::Client { body } => {
                let mut body = body.get_mut().as_mut();
                Poll::Ready(ready!(body.as_mut().poll_frame(cx)).map(|opt_chunk| {
                    opt_chunk.map_err(|err| match err.downcast::<Error>() {
                        Ok(err) => *err,
                        Err(err) => Error::body(err),
                    })
                }))
            }
            BodyInnerProj::Boxed { body } => {
                Poll::Ready(ready!(body.poll_frame(cx)).map(|opt_chunk| {
                    opt_chunk.map_err(|err| match err.downcast::<Error>() {
                        Ok(err) => *err,
                        Err(err) => Error::body(err),
                    })
                }))
            }
        }
    }

    #[inline]
    fn size_hint(&self) -> SizeHint {
        match &self.inner {
            BodyInner::Reusable { bytes } => SizeHint::with_exact(bytes.len() as u64),
            BodyInner::Client { body } => body.size_hint(),
            BodyInner::Boxed { body } => body.size_hint(),
        }
    }

    #[inline]
    fn is_end_stream(&self) -> bool {
        match &self.inner {
            BodyInner::Reusable { bytes } => bytes.is_empty(),
            BodyInner::Client { body } => body.is_end_stream(),
            BodyInner::Boxed { body } => body.is_end_stream(),
        }
    }
}

impl HttpBody for ClientResponseBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        match self.as_mut().project().inner.project() {
            ClientResponseBodyInnerProj::Reusable { bytes } => {
                let out = bytes.split_off(0);
                if out.is_empty() {
                    Poll::Ready(None)
                } else {
                    Poll::Ready(Some(Ok(http_body::Frame::data(out))))
                }
            }
            ClientResponseBodyInnerProj::Inner { body } => body.poll_frame(cx),
            ClientResponseBodyInnerProj::Boxed { body } => body.poll_frame(cx),
        }
    }

    fn size_hint(&self) -> SizeHint {
        match &self.inner {
            ClientResponseBodyInner::Reusable { bytes } => SizeHint::with_exact(bytes.len() as u64),
            ClientResponseBodyInner::Inner { body } => body.size_hint(),
            ClientResponseBodyInner::Boxed { body } => body.size_hint(),
        }
    }

    fn is_end_stream(&self) -> bool {
        match &self.inner {
            ClientResponseBodyInner::Reusable { bytes } => bytes.is_empty(),
            ClientResponseBodyInner::Inner { body } => body.is_end_stream(),
            ClientResponseBodyInner::Boxed { body } => body.is_end_stream(),
        }
    }
}

// ===== impl IntoBytesBody =====

impl<B> HttpBody for IntoBytesBody<B>
where
    B: HttpBody,
    B::Data: Into<Bytes>,
{
    type Data = Bytes;
    type Error = B::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        match ready!(self.project().inner.poll_frame(cx)) {
            Some(Ok(f)) => Poll::Ready(Some(Ok(f.map_data(Into::into)))),
            Some(Err(e)) => Poll::Ready(Some(Err(e))),
            None => Poll::Ready(None),
        }
    }

    #[inline]
    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }

    #[inline]
    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }
}

// ===== AsSendBody trait =====

/// A trait for types that can be converted into an HTTP request body
/// with optional size information.
///
/// Implementations return `Some(len)` when the body size is known
/// ahead of time (allowing `Content-Length` to be set), or `None` when
/// the size is unknown (requiring `Transfer-Encoding: chunked`).
pub trait AsSendBody {
    /// Convert this value into a [`Body`].
    fn into_send_body(self) -> Body;

    /// Returns the content length if known ahead of time.
    fn content_length(&self) -> Option<u64> {
        None
    }
}

/// A request body that can be duplicated so a request can be replayed.
///
/// Some responses require the request to be sent again — a proxy that
/// answers with `407 Proxy Authentication Required` is the common case. The
/// body of such a request must be available twice, which is only possible
/// when it is fully buffered.
///
/// The trait is implemented for [`Body`]. A custom body type that can be
/// duplicated should implement it as well, otherwise requests sent through
/// such a body cannot be replayed.
pub trait ReplayBody: HttpBody + Sized {
    /// Duplicates the body, or returns `None` when it cannot be duplicated.
    fn try_replay(&self) -> Option<Self>;
}

impl ReplayBody for Body {
    #[inline]
    fn try_replay(&self) -> Option<Self> {
        self.try_clone()
    }
}

impl AsSendBody for Body {
    #[inline]
    fn into_send_body(self) -> Body {
        self
    }

    #[inline]
    fn content_length(&self) -> Option<u64> {
        self.size_hint().exact()
    }
}

impl AsSendBody for Bytes {
    #[inline]
    fn into_send_body(self) -> Body {
        Body::from(self)
    }

    #[inline]
    fn content_length(&self) -> Option<u64> {
        Some(self.len() as u64)
    }
}

impl AsSendBody for Vec<u8> {
    #[inline]
    fn into_send_body(self) -> Body {
        Body::from(self)
    }

    #[inline]
    fn content_length(&self) -> Option<u64> {
        Some(self.len() as u64)
    }
}

impl AsSendBody for String {
    #[inline]
    fn into_send_body(self) -> Body {
        Body::from(self)
    }

    #[inline]
    fn content_length(&self) -> Option<u64> {
        Some(self.len() as u64)
    }
}

impl AsSendBody for &'static str {
    #[inline]
    fn into_send_body(self) -> Body {
        Body::from(self)
    }

    #[inline]
    fn content_length(&self) -> Option<u64> {
        Some(self.len() as u64)
    }
}

impl AsSendBody for &'static [u8] {
    #[inline]
    fn into_send_body(self) -> Body {
        Body::from(self)
    }

    #[inline]
    fn content_length(&self) -> Option<u64> {
        Some(self.len() as u64)
    }
}

impl AsSendBody for () {
    #[inline]
    fn into_send_body(self) -> Body {
        Body::empty()
    }

    #[inline]
    fn content_length(&self) -> Option<u64> {
        Some(0)
    }
}

// Note: &str and &[u8] impls are intentionally omitted to avoid
// conflicting implementations with &'static str and &'static [u8].
// Use .to_owned() or Body::from() directly for non-static references.

#[cfg(test)]
mod tests {
    use http_body::Body as _;

    use super::{Body, ClientResponseBody};

    #[test]
    fn test_as_bytes() {
        let test_data = b"Test body";
        let body = Body::from(&test_data[..]);
        assert_eq!(body.as_bytes(), Some(&test_data[..]));
    }

    #[test]
    fn body_exact_length() {
        let empty_body = Body::empty();
        assert!(empty_body.is_end_stream());
        assert_eq!(empty_body.size_hint().exact(), Some(0));

        let bytes_body = Body::reusable("abc".into());
        assert!(!bytes_body.is_end_stream());
        assert_eq!(bytes_body.size_hint().exact(), Some(3));

        // can delegate even when wrapped
        let stream_body = Body::wrap(empty_body);
        assert!(stream_body.is_end_stream());
        assert_eq!(stream_body.size_hint().exact(), Some(0));
    }
    #[tokio::test]
    async fn reader_and_stream_bodies() {
        use std::io;

        use bytes::Bytes;
        use futures_util::stream;
        use http_body_util::BodyExt;
        use tokio::io::AsyncReadExt;

        let body = Body::from("hello world");
        let mut reader = body.reader();
        let mut out = Vec::new();
        reader.read_to_end(&mut out).await.expect("read");
        assert_eq!(out, b"hello world");

        let stream = stream::iter(vec![
            Ok::<_, io::Error>(Bytes::from_static(b"ab")),
            Ok(Bytes::from_static(b"cd")),
        ]);
        let body = Body::wrap_stream(stream);
        let bytes = body.collect().await.expect("collect").to_bytes();
        assert_eq!(&bytes[..], b"abcd");

        let failing = stream::iter(vec![Err::<Bytes, _>(io::Error::other("boom"))]);
        let body = Body::wrap_stream(failing);
        assert!(body.collect().await.is_err());

        #[derive(Debug)]
        struct Failing;
        impl http_body::Body for Failing {
            type Data = Bytes;
            type Error = io::Error;
            fn poll_frame(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>>
            {
                std::task::Poll::Ready(Some(Err(io::Error::other("fail"))))
            }
        }
        let body = Body::wrap(Failing);
        assert!(body.collect().await.is_err());
    }

    #[test]
    fn body_conversions_and_clones() {
        use bytes::Bytes;

        for body in [
            Body::from(String::from("owned")),
            Body::from(Bytes::from_static(b"bytes")),
            Body::from(vec![1u8, 2, 3]),
            Body::from("static"),
            Body::default(),
        ] {
            let _ = format!("{body:?}");
            let _ = body.try_clone();
        }
        let body = Body::from("clone me");
        let clone = body.try_clone().expect("clone");
        assert_eq!(clone.as_bytes(), body.as_bytes());

        let response = ClientResponseBody::from(String::from("resp"));
        let cloned = response.try_clone().expect("response clone");
        assert_eq!(cloned.as_bytes(), Some(&b"resp"[..]));
        let body = Body::from(ClientResponseBody::from(vec![9u8, 8]));
        assert_eq!(body.as_bytes(), Some(&[9, 8][..]));
        let _ = format!("{:?}", ClientResponseBody::from(Bytes::new()));
        assert_eq!(
            ClientResponseBody::wrap(http_body_util::Full::new(Bytes::from_static(b"x")))
                .size_hint()
                .exact(),
            Some(1)
        );
    }

    #[cfg(feature = "stream")]
    #[tokio::test]
    async fn file_body_streams() {
        use http_body_util::BodyExt;
        use tokio::io::AsyncWriteExt;

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "hpx-body-file-test-{}-{unique}.txt",
            std::process::id()
        ));
        let mut file = tokio::fs::File::create(&path).await.expect("create");
        file.write_all(b"file-body").await.expect("write");
        drop(file);
        let file = tokio::fs::File::open(&path).await.expect("open");
        let body = Body::from(file);
        let bytes = body.collect().await.expect("collect").to_bytes();
        assert_eq!(&bytes[..], b"file-body");
        let _ = tokio::fs::remove_file(path).await;
    }
}
