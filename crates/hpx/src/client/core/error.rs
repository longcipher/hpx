//! Error and Result module.
use std::{error::Error as StdError, fmt};

/// Result type often returned from methods that can have crate::core: `Error`s.
pub(crate) type Result<T> = std::result::Result<T, Error>;

pub(crate) type BoxError = Box<dyn StdError + Send + Sync>;

type Cause = BoxError;

/// Represents errors that can occur handling HTTP streams.
///
/// # Formatting
///
/// The `Display` implementation of this type will only print the details of
/// this level of error, even though it may have been caused by another error
/// and contain that error in its source. To print all the relevant
/// information, including the source chain, using something like
/// `std::error::Report`, or equivalent 3rd party types.
///
/// The contents of the formatted error message of this specific `Error` type
/// is unspecified. **You must not depend on it.** The wording and details may
/// change in any version, with the goal of improving error messages.
///
/// # Source
///
/// A `crate::core::Error` may be caused by another error. To aid in debugging,
/// those are exposed in `Error::source()` as erased types. While it is
/// possible to check the exact type of the sources, they **can not be depended
/// on**. They may come from private internal dependencies, and are subject to
/// change at any moment.
pub struct Error {
    inner: Box<ErrorImpl>,
}

struct ErrorImpl {
    kind: Kind,
    cause: Option<Cause>,
}

#[derive(Debug)]
pub(super) enum Kind {
    Parse(Parse),
    User(User),
    /// A message reached EOF, but is not complete.
    IncompleteMessage,
    /// A connection received a message (or bytes) when not waiting for one.
    UnexpectedMessage,
    /// A pending item was dropped before ever being processed.
    Canceled,
    /// Indicates a channel (client or body sender) is closed.
    ChannelClosed,
    /// An `io::Error` that occurred while trying to read or write to a network stream.
    Io,
    /// Error while reading a body from connection.
    Body,
    /// Error while writing a body to connection.
    BodyWrite,
    /// Error calling AsyncWrite::shutdown()
    Shutdown,
    /// A general error from h2.
    Http2,
}

#[derive(Debug)]
pub(crate) enum Parse {
    Method,
    Version,
    VersionH2,
    Uri,
    Header(Header),
    TooLarge,
    Status,
    Internal,
}

#[derive(Debug)]
pub(crate) enum Header {
    Token,
    ContentLengthInvalid,
    TransferEncodingUnexpected,
    /// Transfer-Encoding and Content-Length both present (RFC 9112 §3.3.3 smuggling rejection)
    TransferEncodingAndContentLength,
    /// Duplicate "chunked" in Transfer-Encoding (RFC 9112 §3.3)
    DuplicateChunkedInTransferEncoding,
}

#[derive(Debug)]
pub(super) enum User {
    /// Error calling user's Body::poll_data().
    Body,
    /// The user aborted writing of the outgoing body.
    BodyWriteAborted,

    /// User tried to send a connect request with a nonzero body
    InvalidConnectWithBody,

    /// Error from future of user's Service.
    Service,

    /// User tried polling for an upgrade that doesn't exist.
    NoUpgrade,

    /// User polled for an upgrade, but low-level API is not using upgrades.
    ManualUpgrade,

    /// The dispatch task is gone.
    DispatchGone,
}

// Sentinel type to indicate the error was caused by a timeout.
#[derive(Debug)]
pub(super) struct TimedOut;

impl Error {
    /// Returns true if this was an HTTP parse error.
    pub fn is_parse(&self) -> bool {
        matches!(self.inner.kind, Kind::Parse(_))
    }

    /// Returns true if this was an HTTP parse error caused by an invalid response status code or
    /// reason phrase.
    pub fn is_parse_status(&self) -> bool {
        matches!(self.inner.kind, Kind::Parse(Parse::Status))
    }

    /// Returns true if this error was caused by user code.
    pub fn is_user(&self) -> bool {
        matches!(self.inner.kind, Kind::User(_))
    }

    /// Returns true if this was about a `Request` that was canceled.
    pub fn is_canceled(&self) -> bool {
        matches!(self.inner.kind, Kind::Canceled)
    }

    /// Returns true if a sender's channel is closed.
    pub fn is_closed(&self) -> bool {
        matches!(self.inner.kind, Kind::ChannelClosed)
    }

    /// Returns true if the connection closed before a message could complete.
    pub fn is_incomplete_message(&self) -> bool {
        matches!(self.inner.kind, Kind::IncompleteMessage)
    }

    /// Returns true if the error is from reading a body.
    pub fn is_body(&self) -> bool {
        matches!(self.inner.kind, Kind::Body)
    }

    /// Returns true if the error is an I/O error.
    pub(crate) fn is_io(&self) -> bool {
        matches!(self.inner.kind, Kind::Io)
    }

    /// Returns true if the error is a body write error.
    pub(crate) fn is_body_write(&self) -> bool {
        matches!(self.inner.kind, Kind::BodyWrite)
    }

    /// Returns true if the error is a graceful-shutdown error.
    pub(crate) fn is_shutdown(&self) -> bool {
        matches!(self.inner.kind, Kind::Shutdown)
    }

    /// Returns true if the error is an HTTP/2 protocol error.
    pub(crate) fn is_http2(&self) -> bool {
        matches!(self.inner.kind, Kind::Http2)
    }

    /// Returns true if the body write was aborted.
    pub fn is_body_write_aborted(&self) -> bool {
        matches!(self.inner.kind, Kind::User(User::BodyWriteAborted))
    }

    /// Returns true if the error was caused by a timeout.
    pub fn is_timeout(&self) -> bool {
        self.find_source::<TimedOut>().is_some()
    }

    pub(super) fn new(kind: Kind) -> Self {
        Self {
            inner: Box::new(ErrorImpl { kind, cause: None }),
        }
    }

    pub(super) fn with<C: Into<Cause>>(mut self, cause: C) -> Self {
        self.inner.cause = Some(cause.into());
        self
    }

    pub(crate) fn find_source<E: StdError + 'static>(&self) -> Option<&E> {
        let mut cause = self.source();
        while let Some(err) = cause {
            if let Some(typed) = err.downcast_ref() {
                return Some(typed);
            }
            cause = err.source();
        }

        // else
        None
    }

    #[cfg(feature = "http2")]
    pub(super) fn h2_reason(&self) -> http2::Reason {
        // Find an http2::Reason somewhere in the cause stack, if it exists,
        // otherwise assume an INTERNAL_ERROR.
        self.find_source::<http2::Error>()
            .and_then(|h2_err| h2_err.reason())
            .unwrap_or(http2::Reason::INTERNAL_ERROR)
    }

    pub(super) fn new_canceled() -> Self {
        Self::new(Kind::Canceled)
    }

    pub(super) fn new_incomplete() -> Self {
        Self::new(Kind::IncompleteMessage)
    }

    pub(super) fn new_too_large() -> Self {
        Self::new(Kind::Parse(Parse::TooLarge))
    }

    pub(super) fn new_version_h2() -> Self {
        Self::new(Kind::Parse(Parse::VersionH2))
    }

    pub(super) fn new_unexpected_message() -> Self {
        Self::new(Kind::UnexpectedMessage)
    }

    pub(crate) fn new_io(cause: std::io::Error) -> Self {
        Self::new(Kind::Io).with(cause)
    }

    pub(super) fn new_closed() -> Self {
        Self::new(Kind::ChannelClosed)
    }

    pub(super) fn new_body<E: Into<Cause>>(cause: E) -> Self {
        Self::new(Kind::Body).with(cause)
    }

    pub(super) fn new_body_write<E: Into<Cause>>(cause: E) -> Self {
        Self::new(Kind::BodyWrite).with(cause)
    }

    pub(super) fn new_body_write_aborted() -> Self {
        Self::new(Kind::User(User::BodyWriteAborted))
    }

    fn new_user(user: User) -> Self {
        Self::new(Kind::User(user))
    }

    pub(super) fn new_user_no_upgrade() -> Self {
        Self::new_user(User::NoUpgrade)
    }

    pub(super) fn new_user_manual_upgrade() -> Self {
        Self::new_user(User::ManualUpgrade)
    }

    pub(crate) fn new_user_service<E: Into<Cause>>(cause: E) -> Self {
        Self::new_user(User::Service).with(cause)
    }

    pub(super) fn new_user_body<E: Into<Cause>>(cause: E) -> Self {
        Self::new_user(User::Body).with(cause)
    }

    pub(super) fn new_user_invalid_connect() -> Self {
        Self::new_user(User::InvalidConnectWithBody)
    }

    pub(super) fn new_shutdown(cause: std::io::Error) -> Self {
        Self::new(Kind::Shutdown).with(cause)
    }

    pub(super) fn new_user_dispatch_gone() -> Self {
        Self::new(Kind::User(User::DispatchGone))
    }

    #[cfg(feature = "http2")]
    #[expect(
        clippy::expect_used,
        reason = "into_io() returns Some when is_io() is true (h2 invariant)"
    )]
    pub(super) fn new_h2(cause: ::http2::Error) -> Self {
        if cause.is_io() {
            Self::new_io(cause.into_io().expect("http2::Error::is_io"))
        } else {
            Self::new(Kind::Http2).with(cause)
        }
    }

    fn description(&self) -> &str {
        match self.inner.kind {
            Kind::Parse(Parse::Method) => "invalid HTTP method parsed",
            Kind::Parse(Parse::Version) => "invalid HTTP version parsed",
            Kind::Parse(Parse::VersionH2) => "invalid HTTP version parsed (found HTTP2 preface)",
            Kind::Parse(Parse::Uri) => "invalid URI",
            Kind::Parse(Parse::Header(Header::Token)) => "invalid HTTP header parsed",
            Kind::Parse(Parse::Header(Header::ContentLengthInvalid)) => {
                "invalid content-length parsed"
            }
            Kind::Parse(Parse::Header(Header::TransferEncodingUnexpected)) => {
                "unexpected transfer-encoding parsed"
            }
            Kind::Parse(Parse::Header(Header::TransferEncodingAndContentLength)) => {
                "transfer-encoding and content-length both present (request smuggling rejected)"
            }
            Kind::Parse(Parse::Header(Header::DuplicateChunkedInTransferEncoding)) => {
                "duplicate chunked in transfer-encoding"
            }
            Kind::Parse(Parse::TooLarge) => {
                "message head is too large (raise `Http1Options::max_headers` / `max_buf_size` for header-heavy responses)"
            }
            Kind::Parse(Parse::Status) => "invalid HTTP status-code parsed",
            Kind::Parse(Parse::Internal) => {
                "internal error inside hpx and/or its dependencies, please report"
            }

            Kind::IncompleteMessage => "connection closed before message completed",
            Kind::UnexpectedMessage => "received unexpected message from connection",
            Kind::ChannelClosed => "channel closed",
            Kind::Canceled => "operation was canceled",
            Kind::Body => "error reading a body from connection",
            Kind::BodyWrite => "error writing a body to connection",
            Kind::Shutdown => "error shutting down connection",
            Kind::Http2 => "http2 error",
            Kind::Io => "connection error",

            Kind::User(User::Body) => "error from user's Body stream",
            Kind::User(User::BodyWriteAborted) => "user body write aborted",
            Kind::User(User::InvalidConnectWithBody) => {
                "user sent CONNECT request with non-zero body"
            }
            Kind::User(User::Service) => "error from user's Service",
            Kind::User(User::NoUpgrade) => "no upgrade available",
            Kind::User(User::ManualUpgrade) => "upgrade expected but low level API in use",
            Kind::User(User::DispatchGone) => "dispatch task is gone",
        }
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut f = f.debug_tuple("crate::core::Error");
        f.field(&self.inner.kind);
        if let Some(ref cause) = self.inner.cause {
            f.field(cause);
        }
        f.finish()
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.description())
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.inner
            .cause
            .as_ref()
            .map(|cause| &**cause as &(dyn StdError + 'static))
    }
}

#[doc(hidden)]
impl From<Parse> for Error {
    fn from(err: Parse) -> Self {
        Self::new(Kind::Parse(err))
    }
}

impl Parse {
    pub(crate) const fn content_length_invalid() -> Self {
        Self::Header(Header::ContentLengthInvalid)
    }

    pub(crate) const fn transfer_encoding_unexpected() -> Self {
        Self::Header(Header::TransferEncodingUnexpected)
    }

    pub(crate) const fn transfer_encoding_and_content_length() -> Self {
        Self::Header(Header::TransferEncodingAndContentLength)
    }

    pub(crate) const fn duplicate_chunked_in_transfer_encoding() -> Self {
        Self::Header(Header::DuplicateChunkedInTransferEncoding)
    }
}

#[cfg(feature = "http1")]
impl From<httparse::Error> for Parse {
    fn from(err: httparse::Error) -> Self {
        match err {
            httparse::Error::HeaderName
            | httparse::Error::HeaderValue
            | httparse::Error::NewLine
            | httparse::Error::Token => Self::Header(Header::Token),
            httparse::Error::Status => Self::Status,
            httparse::Error::TooManyHeaders => Self::TooLarge,
            httparse::Error::Version => Self::Version,
        }
    }
}

impl From<http::method::InvalidMethod> for Parse {
    fn from(_: http::method::InvalidMethod) -> Self {
        Self::Method
    }
}

impl From<http::status::InvalidStatusCode> for Parse {
    fn from(_: http::status::InvalidStatusCode) -> Self {
        Self::Status
    }
}

impl From<http::uri::InvalidUri> for Parse {
    fn from(_: http::uri::InvalidUri) -> Self {
        Self::Uri
    }
}

impl From<http::uri::InvalidUriParts> for Parse {
    fn from(_: http::uri::InvalidUriParts) -> Self {
        Self::Uri
    }
}

// ===== impl TimedOut ====

impl fmt::Display for TimedOut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("operation timed out")
    }
}

impl StdError for TimedOut {}

#[cfg(test)]
mod tests {
    use std::mem;

    use super::*;

    fn assert_send_sync<T: Send + Sync + 'static>() {}

    #[test]
    fn error_satisfies_send_sync() {
        assert_send_sync::<Error>();
    }

    #[test]
    fn error_size_of() {
        assert_eq!(mem::size_of::<Error>(), mem::size_of::<usize>());
    }

    #[test]
    fn h2_reason_unknown() {
        let closed = Error::new_closed();
        assert_eq!(closed.h2_reason(), http2::Reason::INTERNAL_ERROR);
    }

    #[test]
    fn h2_reason_one_level() {
        let body_err = Error::new_user_body(http2::Error::from(http2::Reason::ENHANCE_YOUR_CALM));
        assert_eq!(body_err.h2_reason(), http2::Reason::ENHANCE_YOUR_CALM);
    }

    #[test]
    fn h2_reason_nested() {
        let recvd = Error::new_h2(http2::Error::from(http2::Reason::HTTP_1_1_REQUIRED));
        // Suppose a user were proxying the received error
        let svc_err = Error::new_user_service(recvd);
        assert_eq!(svc_err.h2_reason(), http2::Reason::HTTP_1_1_REQUIRED);
    }
    #[test]
    fn parse_error_variants() {
        for parse in [
            Parse::Method,
            Parse::Version,
            Parse::VersionH2,
            Parse::Uri,
            Parse::Header(Header::Token),
            Parse::Header(Header::ContentLengthInvalid),
            Parse::Header(Header::TransferEncodingUnexpected),
            Parse::Header(Header::TransferEncodingAndContentLength),
            Parse::Header(Header::DuplicateChunkedInTransferEncoding),
            Parse::TooLarge,
            Parse::Status,
            Parse::Internal,
        ] {
            let err = Error::from(parse);
            assert!(err.is_parse());
            assert!(!err.is_user());
            assert!(!err.to_string().is_empty());
            let _ = format!("{err:?}");
        }
        assert!(Error::from(Parse::Status).is_parse_status());
        assert!(!Error::from(Parse::Method).is_parse_status());

        assert!(matches!(
            Parse::content_length_invalid(),
            Parse::Header(Header::ContentLengthInvalid)
        ));
        assert!(matches!(
            Parse::transfer_encoding_unexpected(),
            Parse::Header(Header::TransferEncodingUnexpected)
        ));
        assert!(matches!(
            Parse::transfer_encoding_and_content_length(),
            Parse::Header(Header::TransferEncodingAndContentLength)
        ));
        assert!(matches!(
            Parse::duplicate_chunked_in_transfer_encoding(),
            Parse::Header(Header::DuplicateChunkedInTransferEncoding)
        ));
    }

    #[cfg(feature = "http1")]
    #[test]
    fn httparse_errors_map_to_parse() {
        for err in [
            httparse::Error::HeaderName,
            httparse::Error::HeaderValue,
            httparse::Error::NewLine,
            httparse::Error::Token,
            httparse::Error::Status,
            httparse::Error::TooManyHeaders,
            httparse::Error::Version,
        ] {
            let parse: Parse = err.into();
            let _ = Error::from(parse);
        }
    }

    #[test]
    fn kind_constructors_and_predicates() {
        let canceled = Error::new_canceled();
        assert!(canceled.is_canceled());
        let incomplete = Error::new_incomplete();
        assert!(incomplete.is_incomplete_message());
        let too_large = Error::new_too_large();
        assert!(too_large.is_parse());
        let version_h2 = Error::new_version_h2();
        assert!(version_h2.is_parse());
        let unexpected = Error::new_unexpected_message();
        assert!(!unexpected.is_parse());
        let closed = Error::new_closed();
        assert!(closed.is_closed());
        let body = Error::new_body("body error");
        assert!(body.is_body());
        assert!(body.source().is_some());
        let body_write = Error::new_body_write("write error");
        assert!(!body_write.is_body());
        let aborted = Error::new_body_write_aborted();
        assert!(aborted.is_body_write_aborted());
        let no_upgrade = Error::new_user_no_upgrade();
        assert!(no_upgrade.is_user());
        let manual = Error::new_user_manual_upgrade();
        assert!(manual.is_user());
        let invalid_connect = Error::new_user_invalid_connect();
        assert!(invalid_connect.is_user());
        let dispatch = Error::new_user_dispatch_gone();
        assert!(dispatch.is_user());
        let service = Error::new_user_service("service error");
        assert!(service.is_user());
        let user_body = Error::new_user_body("user body");
        assert!(user_body.is_user());

        let io = Error::new_io(std::io::Error::other("io"));
        assert!(!io.is_parse());
        assert!(io.source().is_some());
        let shutdown = Error::new_shutdown(std::io::Error::other("shutdown"));
        assert!(shutdown.source().is_some());

        let timed = Error::new_body(TimedOut);
        assert!(timed.is_timeout());
    }

    #[test]
    fn public_error_preserves_transport_kinds() {
        let io = crate::Error::from(Error::new_io(std::io::Error::other("io")));
        assert!(io.is_io());
        assert!(!io.is_request(), "I/O errors keep Kind::Io");

        let body_write = crate::Error::from(Error::new_body_write("write"));
        assert!(body_write.is_body_write());
        assert!(!body_write.is_request());

        let shutdown = crate::Error::from(Error::new_shutdown(std::io::Error::other("shutdown")));
        assert!(shutdown.is_shutdown());
        assert!(!shutdown.is_request());
    }
}
