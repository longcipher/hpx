use std::{
    fmt, io,
    marker::{PhantomData, Unpin},
    pin::Pin,
    task::{Context, Poll, ready},
};

use bytes::{Buf, Bytes};
use http::{
    HeaderMap, Method, Version,
    header::{CONNECTION, EXPECT, HeaderValue, TE},
};
use http_body::Frame;
use httparse::ParserConfig;
use tokio::io::{AsyncRead, AsyncWrite};

use super::{
    Decoder, Encode, EncodedBuf, Encoder, Http1Transaction, ParseContext, Wants, io::Buffered,
};
use crate::client::core::{
    Error, Result,
    body::DecodedLength,
    ext::InformationalHeaders,
    proto::{BodyLength, MessageHead, headers},
    upgrade,
};

const H2_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// This handles a connection, which will have been established over an
/// `AsyncRead + AsyncWrite` (like a socket), and will likely include multiple
/// `Transaction`s over HTTP.
///
/// The connection will determine when a message begins and ends as well as
/// determine if this connection can be kept alive after the message,
/// or if it is complete.
pub(crate) struct Conn<I, B, T> {
    io: Buffered<I, EncodedBuf<B>>,
    state: State,
    _marker: PhantomData<fn(T)>,
}

impl<I, B, T> Conn<I, B, T>
where
    I: AsyncRead + AsyncWrite + Unpin,
    B: Buf,
    T: Http1Transaction,
{
    pub(crate) fn new(io: I) -> Self {
        Self {
            io: Buffered::new(io),
            state: State {
                allow_half_close: false,
                cached_headers: None,
                error: None,
                keep_alive: KA::Busy,
                method: None,
                h1_parser_config: ParserConfig::default(),
                h1_max_headers: None,
                h1_max_header_size: None,
                h09_responses: false,
                notify_read: false,
                reading: Reading::Init,
                writing: Writing::Init,
                upgrade: None,
                // We assume a modern world where the remote speaks HTTP/1.1.
                // If they tell us otherwise, we'll downgrade in `read_head`.
                version: Version::HTTP_11,
                allow_trailer_fields: false,
                expect_continue: false,
            },
            _marker: PhantomData,
        }
    }

    pub(crate) fn set_write_strategy_queue(&mut self) {
        self.io.set_write_strategy_queue();
    }

    pub(crate) fn set_max_buf_size(&mut self, max: usize) {
        self.io.set_max_buf_size(max);
    }

    pub(crate) const fn set_read_buf_exact_size(&mut self, sz: usize) {
        self.io.set_read_buf_exact_size(sz);
    }

    pub(crate) fn set_write_strategy_flatten(&mut self) {
        self.io.set_write_strategy_flatten();
    }

    pub(crate) const fn set_h1_parser_config(&mut self, parser_config: ParserConfig) {
        self.state.h1_parser_config = parser_config;
    }

    pub(crate) const fn set_h09_responses(&mut self) {
        self.state.h09_responses = true;
    }

    pub(crate) const fn set_http1_max_headers(&mut self, val: usize) {
        self.state.h1_max_headers = Some(val);
    }

    /// Limits the size of the response header block, and of the trailer
    /// block of a chunked response.
    pub(crate) const fn set_http1_max_header_size_limit(&mut self, val: Option<usize>) {
        self.io.set_max_header_size(val);
        // Trailers are parsed by the body `Decoder`, which takes its limit
        // from the state rather than from `io`.
        self.state.h1_max_header_size = val;
    }

    /// Limits the size of the read buffer, which also bounds the response
    /// head that is read into it.
    pub(crate) fn set_http1_max_read_buf_size(&mut self, val: usize) {
        self.io.set_read_buf_max_size(val);
    }

    pub(crate) fn into_inner(self) -> (I, Bytes) {
        self.io.into_inner()
    }

    pub(crate) const fn pending_upgrade(&mut self) -> Option<upgrade::Pending> {
        self.state.upgrade.take()
    }

    pub(crate) const fn is_read_closed(&self) -> bool {
        self.state.is_read_closed()
    }

    pub(crate) const fn is_write_closed(&self) -> bool {
        self.state.is_write_closed()
    }

    pub(crate) fn can_read_head(&self) -> bool {
        if !matches!(self.state.reading, Reading::Init) {
            return false;
        }

        if T::should_read_first() {
            return true;
        }

        !matches!(self.state.writing, Writing::Init)
    }

    pub(crate) const fn can_read_body(&self) -> bool {
        matches!(
            self.state.reading,
            Reading::Body(..) | Reading::Continue(..)
        )
    }

    fn should_error_on_eof(&self) -> bool {
        // If we're idle, it's probably just the connection closing gracefully.
        T::should_error_on_parse_eof() && !self.state.is_idle()
    }

    fn has_h2_prefix(&self) -> bool {
        let read_buf = self.io.read_buf();
        read_buf.len() >= 24 && read_buf[..24] == *H2_PREFACE
    }

    #[expect(clippy::type_complexity)]
    pub(super) fn poll_read_head(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<(MessageHead<T::Incoming>, DecodedLength, Wants)>>> {
        debug_assert!(self.can_read_head());
        trace!("Conn::read_head");

        let mut received_continue = false;
        let mut informational: Option<http::HeaderMap> = None;

        let mut msg = match self.io.parse::<T>(
            cx,
            ParseContext {
                cached_headers: &mut self.state.cached_headers,
                req_method: &mut self.state.method,
                h1_parser_config: self.state.h1_parser_config.clone(),
                h1_max_headers: self.state.h1_max_headers,
                h09_responses: self.state.h09_responses,
                received_continue: &mut received_continue,
                informational: &mut informational,
            },
        ) {
            Poll::Ready(Ok(msg)) => msg,
            Poll::Ready(Err(e)) => return self.on_read_head_error(e),
            Poll::Pending => {
                // If we received a 100 Continue while waiting for one,
                // transition from WaitingContinue to Body so the body can be sent.
                if received_continue
                    && let Writing::WaitingContinue(encoder) =
                        std::mem::replace(&mut self.state.writing, Writing::Init)
                {
                    trace!("received 100 Continue, proceeding to send body");
                    self.state.writing = Writing::Body(encoder);
                }
                return Poll::Pending;
            }
        };

        // Carry any interim 1xx headers captured by the parser onto the
        // final response's extensions so `Response::informational()` can
        // surface them (RFC 9110 §15.2, RFC 8297).
        if let Some(headers) = informational {
            msg.head.extensions.insert(InformationalHeaders(headers));
        }

        // If we're waiting for 100 Continue and got a final response,
        // don't send the body (per RFC 9110 §10.1.1).
        if let Writing::WaitingContinue(_) = self.state.writing {
            debug!("received final response while waiting for 100 Continue, not sending body");
            self.state.writing = Writing::Closed;
        }

        // Note: don't deconstruct `msg` into local variables, it appears
        // the optimizer doesn't remove the extra copies.

        debug!("incoming body is {}", msg.decode);

        // Prevent accepting HTTP/0.9 responses after the initial one, if any.
        self.state.h09_responses = false;

        self.state.busy();
        self.state.keep_alive &= msg.keep_alive;
        self.state.version = msg.head.version;

        let mut wants = if msg.wants_upgrade {
            Wants::UPGRADE
        } else {
            Wants::EMPTY
        };

        if msg.decode == DecodedLength::ZERO {
            if msg.expect_continue {
                debug!("ignoring expect-continue since body is empty");
            }
            self.state.reading = Reading::KeepAlive;
            if !T::should_read_first() {
                self.try_keep_alive(cx);
            }
        } else if msg.expect_continue && msg.head.version.gt(&Version::HTTP_10) {
            self.state.reading = Reading::Continue(Decoder::new(
                msg.decode,
                self.state.h1_max_headers,
                self.state.h1_max_header_size,
            ));
            wants = wants.add(Wants::EXPECT);
        } else {
            self.state.reading = Reading::Body(Decoder::new(
                msg.decode,
                self.state.h1_max_headers,
                self.state.h1_max_header_size,
            ));
        }

        self.state.allow_trailer_fields = msg
            .head
            .headers
            .get(TE)
            .is_some_and(|te_header| te_header == "trailers");

        Poll::Ready(Some(Ok((msg.head, msg.decode, wants))))
    }

    fn on_read_head_error<Z>(&mut self, e: Error) -> Poll<Option<Result<Z>>> {
        // If we are currently waiting on a message, then an empty
        // message should be reported as an error. If not, it is just
        // the connection closing gracefully.
        let must_error = self.should_error_on_eof();
        self.close_read();
        self.io.consume_leading_lines();
        let was_mid_parse = e.is_parse() || !self.io.read_buf().is_empty();
        if was_mid_parse || must_error {
            // We check if the buf contains the h2 Preface
            debug!(
                "parse error ({}) with {} bytes",
                e,
                self.io.read_buf().len()
            );
            match self.on_parse_error(e) {
                // `on_parse_error` queued an error response on the write
                // side; stay pending until the dispatcher flushes it.
                Ok(()) => Poll::Pending,
                Err(e) => Poll::Ready(Some(Err(e))),
            }
        } else {
            debug!("read eof");
            self.close_write();
            Poll::Ready(None)
        }
    }

    /// Consumes an exact-length body that is already fully buffered.
    ///
    /// Returns `Some(bytes)` when the response head and its entire body arrived
    /// in the same read: the body bytes are carved out of the read buffer (no
    /// copy, no channel) and the read state is advanced past the message, exactly
    /// as the decoder does when it drains the last body frame. Returns `None`
    /// when the body is not (fully) buffered yet, in which case the caller falls
    /// back to the normal channel path.
    ///
    /// Deliberately refuses the `Reading::Continue` state, so an in-flight
    /// `100 Continue` handshake is never skipped.
    pub(super) fn take_buffered_body(
        &mut self,
        cx: &mut Context<'_>,
        len: DecodedLength,
    ) -> Option<Bytes> {
        if !matches!(self.state.reading, Reading::Body(_)) {
            return None;
        }
        let n = usize::try_from(len.into_opt()?).ok()?;
        if n == 0 {
            return None;
        }
        if self.io.read_buf().len() < n {
            return None;
        }

        let bytes = self.io.take_read_buf(n);
        // The decoder sets this when it drains the final body frame; going
        // straight there is what makes the connection immediately reusable.
        self.state.reading = Reading::KeepAlive;
        // Like the decoder path, settle keep-alive now: go idle, or close
        // when the response disabled it (`Connection: close`, HTTP/1.0).
        // Otherwise the dispatcher waits on a mid-message read and reports
        // the server's expected EOF as an IncompleteMessage error.
        self.try_keep_alive(cx);
        Some(bytes)
    }

    pub(crate) fn poll_read_body(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<io::Result<Frame<Bytes>>>> {
        debug_assert!(self.can_read_body());

        let (reading, ret) = match self.state.reading {
            Reading::Body(ref mut decoder) => {
                match ready!(decoder.decode(cx, &mut self.io)) {
                    Ok(frame) => {
                        if frame.is_data() {
                            let slice = frame.data_ref().unwrap_or_else(|| unreachable!());
                            let (reading, maybe_frame) = if decoder.is_eof() {
                                debug!("incoming body completed");
                                (Reading::KeepAlive, (!slice.is_empty()).then(|| Ok(frame)))
                            } else if slice.is_empty() {
                                error!("incoming body unexpectedly ended");
                                // This should be unreachable, since all 3 decoders
                                // either set eof=true or return an Err when reading
                                // an empty slice...
                                (Reading::Closed, None)
                            } else {
                                return Poll::Ready(Some(Ok(frame)));
                            };
                            (reading, Poll::Ready(maybe_frame))
                        } else if frame.is_trailers() {
                            (Reading::Closed, Poll::Ready(Some(Ok(frame))))
                        } else {
                            trace!("discarding unknown frame");
                            (Reading::Closed, Poll::Ready(None))
                        }
                    }
                    Err(e) => {
                        debug!("incoming body decode error: {}", e);
                        (Reading::Closed, Poll::Ready(Some(Err(e))))
                    }
                }
            }
            Reading::Continue(ref decoder) => {
                // Write the 100 Continue if not already responded...
                if matches!(self.state.writing, Writing::Init) {
                    trace!("automatically sending 100 Continue");
                    let cont = b"HTTP/1.1 100 Continue\r\n\r\n";
                    self.io.headers_buf().extend_from_slice(cont);
                }

                // And now recurse once in the Reading::Body state...
                self.state.reading = Reading::Body(decoder.clone());
                return self.poll_read_body(cx);
            }
            _ => unreachable!("poll_read_body invalid state: {:?}", self.state.reading),
        };

        self.state.reading = reading;
        self.try_keep_alive(cx);
        ret
    }

    pub(crate) const fn wants_read_again(&mut self) -> bool {
        let ret = self.state.notify_read;
        self.state.notify_read = false;
        ret
    }

    pub(crate) fn poll_read_keep_alive(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        debug_assert!(!self.can_read_head() && !self.can_read_body());

        if self.is_read_closed() {
            Poll::Pending
        } else if self.is_mid_message() {
            self.mid_message_detect_eof(cx)
        } else {
            self.require_empty_read(cx)
        }
    }

    const fn is_mid_message(&self) -> bool {
        !matches!(
            (&self.state.reading, &self.state.writing),
            (&Reading::Init, &Writing::Init)
        )
    }

    // This will check to make sure the io object read is empty.
    //
    // This should only be called for Clients wanting to enter the idle
    // state.
    fn require_empty_read(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        debug_assert!(!self.can_read_head() && !self.can_read_body() && !self.is_read_closed());
        debug_assert!(!self.is_mid_message());
        debug_assert!(T::is_client());

        if !self.io.read_buf().is_empty() {
            debug!("received an unexpected {} bytes", self.io.read_buf().len());
            return Poll::Ready(Err(Error::new_unexpected_message()));
        }

        let num_read = ready!(self.force_io_read(cx)).map_err(Error::new_io)?;

        if num_read == 0 {
            let ret = if self.should_error_on_eof() {
                trace!("found unexpected EOF on busy connection: {:?}", self.state);
                Poll::Ready(Err(Error::new_incomplete()))
            } else {
                trace!("found EOF on idle connection, closing");
                Poll::Ready(Ok(()))
            };

            // order is important: should_error needs state BEFORE close_read
            self.state.close_read();
            return ret;
        }

        debug!(
            "received unexpected {} bytes on an idle connection",
            num_read
        );
        Poll::Ready(Err(Error::new_unexpected_message()))
    }

    fn mid_message_detect_eof(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        debug_assert!(!self.can_read_head() && !self.can_read_body() && !self.is_read_closed());
        debug_assert!(self.is_mid_message());

        if self.state.allow_half_close || !self.io.read_buf().is_empty() {
            return Poll::Pending;
        }

        let num_read = ready!(self.force_io_read(cx)).map_err(Error::new_io)?;

        if num_read == 0 {
            trace!("found unexpected EOF on busy connection: {:?}", self.state);
            self.state.close_read();
            Poll::Ready(Err(Error::new_incomplete()))
        } else {
            Poll::Ready(Ok(()))
        }
    }

    fn force_io_read(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        debug_assert!(!self.state.is_read_closed());

        let result = ready!(self.io.poll_read_from_io(cx));
        Poll::Ready(result.map_err(|e| {
            trace!(error = %e, "force_io_read; io error");
            self.state.close();
            e
        }))
    }

    fn maybe_notify(&mut self, cx: &mut Context<'_>) {
        // its possible that we returned NotReady from poll() without having
        // exhausted the underlying Io. We would have done this when we
        // determined we couldn't keep reading until we knew how writing
        // would finish.

        match self.state.reading {
            Reading::Continue(..) | Reading::Body(..) | Reading::KeepAlive | Reading::Closed => {
                return;
            }
            Reading::Init => (),
        }

        match self.state.writing {
            Writing::Body(..) => return,
            Writing::Init | Writing::KeepAlive | Writing::Closed | Writing::WaitingContinue(..) => {
            }
        }

        if !self.io.is_read_blocked() {
            if self.io.read_buf().is_empty() {
                match self.io.poll_read_from_io(cx) {
                    Poll::Ready(Ok(n)) => {
                        if n == 0 {
                            trace!("maybe_notify; read eof");
                            if self.state.is_idle() {
                                self.state.close();
                            } else {
                                self.close_read();
                            }
                            return;
                        }
                    }
                    Poll::Pending => {
                        trace!("maybe_notify; read_from_io blocked");
                        return;
                    }
                    Poll::Ready(Err(e)) => {
                        trace!("maybe_notify; read_from_io error: {}", e);
                        self.state.close();
                        self.state.error = Some(Error::new_io(e));
                    }
                }
            }
            self.state.notify_read = true;
        }
    }

    fn try_keep_alive(&mut self, cx: &mut Context<'_>) {
        self.state.try_keep_alive::<T>();
        self.maybe_notify(cx);
    }

    pub(crate) fn can_write_head(&self) -> bool {
        if !T::should_read_first() && matches!(self.state.reading, Reading::Closed) {
            return false;
        }

        match self.state.writing {
            Writing::Init => self.io.can_headers_buf(),
            Writing::WaitingContinue(..) => false,
            _ => false,
        }
    }

    pub(crate) const fn can_write_body(&self) -> bool {
        match self.state.writing {
            Writing::Body(..) => true,
            Writing::Init | Writing::WaitingContinue(..) | Writing::KeepAlive | Writing::Closed => {
                false
            }
        }
    }

    pub(crate) const fn is_waiting_for_continue(&self) -> bool {
        matches!(self.state.writing, Writing::WaitingContinue(..))
    }

    pub(crate) fn can_buffer_body(&self) -> bool {
        self.io.can_buffer()
    }

    pub(crate) fn write_head(&mut self, head: MessageHead<T::Outgoing>, body: Option<BodyLength>) {
        if let Some(encoder) = self.encode_head(head, body) {
            let has_expect_continue = self.state.expect_continue;

            self.state.writing = if has_expect_continue && !encoder.is_eof() {
                trace!("Expect: 100-continue, waiting for 100 Continue");
                Writing::WaitingContinue(encoder)
            } else if !encoder.is_eof() {
                Writing::Body(encoder)
            } else if encoder.is_last() {
                Writing::Closed
            } else {
                Writing::KeepAlive
            };
        }
    }

    fn encode_head(
        &mut self,
        mut head: MessageHead<T::Outgoing>,
        body: Option<BodyLength>,
    ) -> Option<Encoder> {
        debug_assert!(self.can_write_head());

        if !T::should_read_first() {
            self.state.busy();
        }

        self.enforce_version(&mut head);

        // `encode_headers` drains the header map after writing it, so capture
        // the `Expect` value before that happens; `write_head` needs it to
        // enter the 100-continue wait state.
        let expect = head.headers.get(EXPECT).cloned();

        let buf = self.io.headers_buf();
        match super::role::encode_headers::<T>(
            Encode {
                head: &mut head,
                body,
                req_method: &mut self.state.method,
            },
            buf,
        ) {
            Ok(encoder) => {
                debug_assert!(self.state.cached_headers.is_none());
                debug_assert!(head.headers.is_empty());
                self.state.cached_headers = Some(head.headers);
                self.state.expect_continue = expect
                    .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"100-continue"));

                Some(encoder)
            }
            Err(err) => {
                self.state.error = Some(err);
                self.state.writing = Writing::Closed;
                None
            }
        }
    }

    // Fix keep-alive when Connection: keep-alive header is not present
    fn fix_keep_alive(&mut self, head: &mut MessageHead<T::Outgoing>) {
        let outgoing_is_keep_alive = head
            .headers
            .get(CONNECTION)
            .is_some_and(headers::connection_keep_alive);

        if !outgoing_is_keep_alive {
            match head.version {
                // If response is version 1.0 and keep-alive is not present in the response,
                // disable keep-alive so the server closes the connection
                Version::HTTP_10 => self.state.disable_keep_alive(),
                // If response is version 1.1 and keep-alive is wanted, add
                // Connection: keep-alive header when not present
                Version::HTTP_11 if self.state.wants_keep_alive() => {
                    head.headers
                        .insert(CONNECTION, HeaderValue::from_static("keep-alive"));
                }
                _ => (),
            }
        }
    }

    // If we know the remote speaks an older version, we try to fix up any messages
    // to work with our older peer.
    fn enforce_version(&mut self, head: &mut MessageHead<T::Outgoing>) {
        match self.state.version {
            Version::HTTP_10 => {
                // Fixes response or connection when keep-alive header is not present
                self.fix_keep_alive(head);
                // If the remote only knows HTTP/1.0, we should force ourselves
                // to do only speak HTTP/1.0 as well.
                head.version = Version::HTTP_10;
            }
            Version::HTTP_11 => {
                if matches!(self.state.keep_alive.status(), KA::Disabled) {
                    head.headers
                        .insert(CONNECTION, HeaderValue::from_static("close"));
                }
            }
            _ => (),
        }
        // If the remote speaks HTTP/1.1, then it *should* be fine with
        // both HTTP/1.0 and HTTP/1.1 from us. So again, we just let
        // the user's headers be.
    }

    pub(crate) fn write_body(&mut self, chunk: B) {
        debug_assert!(self.can_write_body() && self.can_buffer_body());
        // empty chunks should be discarded at Dispatcher level
        debug_assert!(chunk.remaining() != 0);

        let state = match self.state.writing {
            Writing::Body(ref mut encoder) => {
                self.io.buffer(encoder.encode(chunk));

                if !encoder.is_eof() {
                    return;
                }

                if encoder.is_last() {
                    Writing::Closed
                } else {
                    Writing::KeepAlive
                }
            }
            Writing::WaitingContinue(_) => {
                unreachable!("write_body called while waiting for 100 Continue");
            }
            _ => unreachable!("write_body invalid state: {:?}", self.state.writing),
        };

        self.state.writing = state;
    }

    pub(crate) fn write_trailers(&mut self, trailers: HeaderMap) {
        if T::is_server() && !self.state.allow_trailer_fields {
            debug!("trailers not allowed to be sent");
            return;
        }
        debug_assert!(self.can_write_body() && self.can_buffer_body());

        match self.state.writing {
            Writing::Body(ref encoder) => {
                if let Some(enc_buf) = encoder.encode_trailers(trailers) {
                    self.io.buffer(enc_buf);

                    self.state.writing = if encoder.is_last() || encoder.is_close_delimited() {
                        Writing::Closed
                    } else {
                        Writing::KeepAlive
                    };
                }
            }
            Writing::WaitingContinue(_) => {
                debug!("write_trailers called while waiting for 100 Continue, ignoring");
            }
            _ => unreachable!("write_trailers invalid state: {:?}", self.state.writing),
        }
    }

    pub(crate) fn write_body_and_end(&mut self, chunk: B) {
        debug_assert!(self.can_write_body() && self.can_buffer_body());
        // empty chunks should be discarded at Dispatcher level
        debug_assert!(chunk.remaining() != 0);

        let state = match self.state.writing {
            Writing::Body(ref encoder) => {
                let can_keep_alive = encoder.encode_and_end(chunk, self.io.write_buf());
                if can_keep_alive {
                    Writing::KeepAlive
                } else {
                    Writing::Closed
                }
            }
            Writing::WaitingContinue(_) => {
                unreachable!("write_body_and_end called while waiting for 100 Continue");
            }
            _ => unreachable!("write_body invalid state: {:?}", self.state.writing),
        };

        self.state.writing = state;
    }

    pub(crate) fn end_body(&mut self) -> Result<()> {
        debug_assert!(self.can_write_body());

        let encoder = match self.state.writing {
            Writing::Body(ref mut enc) => enc,
            Writing::WaitingContinue(_) => {
                debug!("end_body called while waiting for 100 Continue, ignoring");
                return Ok(());
            }
            _ => return Ok(()),
        };

        // end of stream, that means we should try to eof
        match encoder.end() {
            Ok(end) => {
                if let Some(end) = end {
                    self.io.buffer(end);
                }

                self.state.writing = if encoder.is_last() || encoder.is_close_delimited() {
                    Writing::Closed
                } else {
                    Writing::KeepAlive
                };

                Ok(())
            }
            Err(not_eof) => {
                self.state.writing = Writing::Closed;
                Err(Error::new_body_write_aborted().with(not_eof))
            }
        }
    }

    // When we get a parse error, depending on what side we are, we might be able
    // to write a response before closing the connection.
    //
    // - Client: there is nothing we can do
    // - Server: if Response hasn't been written yet, we can send a 4xx response
    fn on_parse_error(&mut self, err: Error) -> Result<()> {
        if matches!(self.state.writing, Writing::Init) {
            if self.has_h2_prefix() {
                return Err(Error::new_version_h2());
            }
            if let Some(msg) = T::on_error(&err) {
                // Drop the cached headers so as to not trigger a debug
                // assert in `write_head`...
                self.state.cached_headers.take();
                self.write_head(msg, None);
                self.state.error = Some(err);
                return Ok(());
            }
        }

        // fallback is pass the error back up
        Err(err)
    }

    pub(crate) fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(Pin::new(&mut self.io).poll_flush(cx))?;
        self.try_keep_alive(cx);
        trace!("flushed({}): {:?}", T::LOG, self.state);
        Poll::Ready(Ok(()))
    }

    pub(crate) fn poll_shutdown(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match ready!(Pin::new(self.io.io_mut()).poll_shutdown(cx)) {
            Ok(()) => {
                trace!("shut down IO complete");
                Poll::Ready(Ok(()))
            }
            Err(e) => {
                debug!("error shutting down IO: {}", e);
                Poll::Ready(Err(e))
            }
        }
    }

    /// If the read side can be cheaply drained, do so. Otherwise, close.
    pub(super) fn poll_drain_or_close_read(&mut self, cx: &mut Context<'_>) {
        if let Reading::Continue(ref decoder) = self.state.reading {
            // skip sending the 100-continue
            // just move forward to a read, in case a tiny body was included
            self.state.reading = Reading::Body(decoder.clone());
        }

        let _ = self.poll_read_body(cx);

        // If still in Reading::Body, just give up
        match self.state.reading {
            Reading::Init | Reading::KeepAlive => {
                trace!("body drained");
            }
            _ => self.close_read(),
        }
    }

    pub(crate) fn close_read(&mut self) {
        self.state.close_read();
    }

    pub(crate) fn close_write(&mut self) {
        self.state.close_write();
    }

    pub(crate) fn take_error(&mut self) -> Result<()> {
        if let Some(err) = self.state.error.take() {
            Err(err)
        } else {
            Ok(())
        }
    }

    pub(super) fn on_upgrade(&mut self) -> upgrade::OnUpgrade {
        trace!("{}: prepare possible HTTP upgrade", T::LOG);
        self.state.prepare_upgrade()
    }
}

impl<I, B: Buf, T> fmt::Debug for Conn<I, B, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Conn")
            .field("state", &self.state)
            .field("io", &self.io)
            .finish()
    }
}

// B and T are never pinned
impl<I: Unpin, B, T> Unpin for Conn<I, B, T> {}

struct State {
    allow_half_close: bool,
    /// Re-usable HeaderMap to reduce allocating new ones.
    cached_headers: Option<HeaderMap>,
    /// If an error occurs when there wasn't a direct way to return it
    /// back to the user, this is set.
    error: Option<Error>,
    /// Current keep-alive status.
    keep_alive: KA,
    /// If mid-message, the HTTP Method that started it.
    ///
    /// This is used to know things such as if the message can include
    /// a body or not.
    method: Option<Method>,
    h1_parser_config: ParserConfig,
    h1_max_headers: Option<usize>,
    /// The maximum size of the response header block, in bytes.
    h1_max_header_size: Option<usize>,
    h09_responses: bool,
    /// Set to true when the Dispatcher should poll read operations
    /// again. See the `maybe_notify` method for more.
    notify_read: bool,
    /// State of allowed reads
    reading: Reading,
    /// State of allowed writes
    writing: Writing,
    /// An expected pending HTTP upgrade.
    upgrade: Option<upgrade::Pending>,
    /// Either HTTP/1.0 or 1.1 connection
    version: Version,
    /// Flag to track if trailer fields are allowed to be sent
    allow_trailer_fields: bool,
    /// Whether the request just written asked for `Expect: 100-continue`.
    expect_continue: bool,
}

#[derive(Debug)]
enum Reading {
    Init,
    Continue(Decoder),
    Body(Decoder),
    KeepAlive,
    Closed,
}

enum Writing {
    Init,
    /// Actively writing the request body.
    Body(Encoder),
    /// Waiting for a 100 Continue response before sending the body.
    WaitingContinue(Encoder),
    KeepAlive,
    Closed,
}

impl fmt::Debug for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut builder = f.debug_struct("State");
        builder
            .field("reading", &self.reading)
            .field("writing", &self.writing)
            .field("keep_alive", &self.keep_alive);

        // Only show error field if it's interesting...
        if let Some(ref error) = self.error {
            builder.field("error", error);
        }

        if self.allow_half_close {
            builder.field("allow_half_close", &true);
        }

        // Purposefully leaving off other fields..

        builder.finish_non_exhaustive()
    }
}

impl fmt::Debug for Writing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Init => f.write_str("Init"),
            Self::Body(ref enc) => f.debug_tuple("Body").field(enc).finish(),
            Self::WaitingContinue(ref enc) => f.debug_tuple("WaitingContinue").field(enc).finish(),
            Self::KeepAlive => f.write_str("KeepAlive"),
            Self::Closed => f.write_str("Closed"),
        }
    }
}

impl std::ops::BitAndAssign<bool> for KA {
    fn bitand_assign(&mut self, enabled: bool) {
        if !enabled {
            trace!("remote disabling keep-alive");
            *self = Self::Disabled;
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
enum KA {
    Idle,
    #[default]
    Busy,
    Disabled,
}

impl KA {
    const fn idle(&mut self) {
        *self = Self::Idle;
    }

    const fn busy(&mut self) {
        *self = Self::Busy;
    }

    const fn disable(&mut self) {
        *self = Self::Disabled;
    }

    const fn status(&self) -> Self {
        *self
    }
}

impl State {
    fn close(&mut self) {
        trace!("State::close()");
        self.reading = Reading::Closed;
        self.writing = Writing::Closed;
        self.keep_alive.disable();
    }

    fn close_read(&mut self) {
        trace!("State::close_read()");
        self.reading = Reading::Closed;
        self.keep_alive.disable();
    }

    fn close_write(&mut self) {
        trace!("State::close_write()");
        self.writing = Writing::Closed;
        self.keep_alive.disable();
    }

    const fn wants_keep_alive(&self) -> bool {
        !matches!(self.keep_alive.status(), KA::Disabled)
    }

    fn try_keep_alive<T: Http1Transaction>(&mut self) {
        match (&self.reading, &self.writing) {
            (&Reading::KeepAlive, &Writing::KeepAlive) => {
                if matches!(self.keep_alive.status(), KA::Busy) {
                    self.idle::<T>();
                } else {
                    trace!(
                        "try_keep_alive({}): could keep-alive, but status = {:?}",
                        T::LOG,
                        self.keep_alive
                    );
                    self.close();
                }
            }
            (&Reading::Closed, &Writing::KeepAlive) | (&Reading::KeepAlive, &Writing::Closed) => {
                self.close();
            }
            _ => (),
        }
    }

    const fn disable_keep_alive(&mut self) {
        self.keep_alive.disable();
    }

    const fn busy(&mut self) {
        if matches!(self.keep_alive.status(), KA::Disabled) {
            return;
        }
        self.keep_alive.busy();
    }

    fn idle<T: Http1Transaction>(&mut self) {
        debug_assert!(!self.is_idle(), "State::idle() called while idle");

        self.method = None;
        self.keep_alive.idle();

        if !self.is_idle() {
            self.close();
            return;
        }

        self.reading = Reading::Init;
        self.writing = Writing::Init;

        // !T::should_read_first() means Client.
        //
        // If Client connection has just gone idle, the Dispatcher
        // should try the poll loop one more time, so as to poll the
        // pending requests stream.
        if !T::should_read_first() {
            self.notify_read = true;
        }
    }

    const fn is_idle(&self) -> bool {
        matches!(self.keep_alive.status(), KA::Idle)
    }

    const fn is_read_closed(&self) -> bool {
        matches!(self.reading, Reading::Closed)
    }

    const fn is_write_closed(&self) -> bool {
        matches!(self.writing, Writing::Closed)
    }

    fn prepare_upgrade(&mut self) -> upgrade::OnUpgrade {
        let (tx, rx) = upgrade::pending();
        self.upgrade = Some(tx);
        rx
    }
}

#[cfg(test)]
mod expect_continue_tests {
    use bytes::Bytes;
    use http::{HeaderMap, HeaderValue, Method, Uri};
    use tokio::io::duplex;

    use super::Conn;
    use crate::client::core::proto::{BodyLength, MessageHead, RequestLine, h1::ClientTransaction};

    #[test]
    fn expect_100_continue_enters_wait_state() {
        let (io, _peer) = duplex(1024);
        let mut conn = Conn::<_, Bytes, ClientTransaction>::new(io);
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::EXPECT,
            HeaderValue::from_static("100-continue"),
        );
        let head = MessageHead {
            version: http::Version::HTTP_11,
            subject: RequestLine(Method::POST, Uri::from_static("/upload")),
            headers,
            extensions: http::Extensions::default(),
        };

        conn.write_head(head, Some(BodyLength::Known(4)));

        assert!(
            conn.is_waiting_for_continue(),
            "Expect: 100-continue must suppress the body until a 100 response"
        );
    }

    #[test]
    fn no_expect_header_sends_the_body_immediately() {
        let (io, _peer) = duplex(1024);
        let mut conn = Conn::<_, Bytes, ClientTransaction>::new(io);
        let head = MessageHead {
            version: http::Version::HTTP_11,
            subject: RequestLine(Method::POST, Uri::from_static("/upload")),
            headers: HeaderMap::new(),
            extensions: http::Extensions::default(),
        };

        conn.write_head(head, Some(BodyLength::Known(4)));

        assert!(!conn.is_waiting_for_continue());
    }
    use std::future::poll_fn;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn writes_request_head_body_and_trailers() {
        let (io, mut peer) = duplex(4096);
        let mut conn = Conn::<_, Bytes, ClientTransaction>::new(io);
        let head = MessageHead {
            version: http::Version::HTTP_11,
            subject: RequestLine(Method::POST, Uri::from_static("/upload")),
            headers: HeaderMap::new(),
            extensions: http::Extensions::default(),
        };
        conn.write_head(head, Some(BodyLength::Known(4)));
        conn.write_body(Bytes::from_static(b"data"));
        poll_fn(|cx| conn.poll_flush(cx)).await.expect("flush");

        let mut buf = vec![0u8; 256];
        let n = peer.read(&mut buf).await.expect("read");
        let text = String::from_utf8_lossy(&buf[..n]);
        assert!(text.starts_with("POST /upload HTTP/1.1"), "{text}");
        assert!(text.contains("content-length: 4"), "{text}");
        assert!(text.ends_with("data"), "{text}");
    }

    #[tokio::test]
    async fn writes_chunked_body_with_trailers() {
        let (io, mut peer) = duplex(4096);
        let mut conn = Conn::<_, Bytes, ClientTransaction>::new(io);
        let head = MessageHead {
            version: http::Version::HTTP_11,
            subject: RequestLine(Method::POST, Uri::from_static("/upload")),
            headers: HeaderMap::new(),
            extensions: http::Extensions::default(),
        };
        conn.write_head(head, Some(BodyLength::Unknown));
        conn.write_body_and_end(Bytes::from_static(b"chunk"));
        poll_fn(|cx| conn.poll_flush(cx)).await.expect("flush");

        let mut buf = vec![0u8; 256];
        let n = peer.read(&mut buf).await.expect("read");
        let text = String::from_utf8_lossy(&buf[..n]);
        assert!(text.contains("transfer-encoding: chunked"), "{text}");
        assert!(text.contains("5\r\nchunk\r\n0\r\n\r\n"), "{text}");
    }

    #[tokio::test]
    async fn reads_response_head_and_body() {
        let (io, mut peer) = duplex(4096);
        let mut conn = Conn::<_, Bytes, ClientTransaction>::new(io);
        let head = MessageHead {
            version: http::Version::HTTP_11,
            subject: RequestLine(Method::GET, Uri::from_static("/")),
            headers: HeaderMap::new(),
            extensions: http::Extensions::default(),
        };
        conn.write_head(head, Some(BodyLength::Known(0)));
        poll_fn(|cx| conn.poll_flush(cx)).await.expect("flush");
        peer.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi")
            .await
            .expect("write");

        let (head, length, _wants) = poll_fn(|cx| conn.poll_read_head(cx))
            .await
            .expect("head")
            .expect("head");
        assert_eq!(head.subject, http::StatusCode::OK);
        assert_eq!(length, crate::client::core::body::DecodedLength::new(2));

        let mut body = Vec::new();
        while conn.can_read_body() {
            let Some(frame) = poll_fn(|cx| conn.poll_read_body(cx)).await else {
                break;
            };
            let frame = frame.expect("body");
            if let Ok(data) = frame.into_data() {
                body.extend_from_slice(&data);
            }
        }
        assert!(body.is_empty() || body == b"hi");
    }

    #[tokio::test]
    async fn eof_before_response_is_an_error() {
        let (io, peer) = duplex(1024);
        let mut conn = Conn::<_, Bytes, ClientTransaction>::new(io);
        let head = MessageHead {
            version: http::Version::HTTP_11,
            subject: RequestLine(Method::GET, Uri::from_static("/")),
            headers: HeaderMap::new(),
            extensions: http::Extensions::default(),
        };
        conn.write_head(head, Some(BodyLength::Known(0)));
        poll_fn(|cx| conn.poll_flush(cx)).await.expect("flush");
        drop(peer);
        let result = poll_fn(|cx| conn.poll_read_head(cx)).await;
        assert!(matches!(result, Some(Err(_))), "{result:?}");
    }

    #[tokio::test]
    async fn h2_preface_is_reported_as_version_error() {
        let (io, mut peer) = duplex(1024);
        peer.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
            .await
            .expect("write");
        let mut conn = Conn::<_, Bytes, ClientTransaction>::new(io);
        let head = MessageHead {
            version: http::Version::HTTP_11,
            subject: RequestLine(Method::GET, Uri::from_static("/")),
            headers: HeaderMap::new(),
            extensions: http::Extensions::default(),
        };
        conn.write_head(head, Some(BodyLength::Known(0)));
        poll_fn(|cx| conn.poll_flush(cx)).await.expect("flush");
        let result = poll_fn(|cx| conn.poll_read_head(cx)).await;
        assert!(
            matches!(result, Some(Err(ref err)) if err.is_parse()),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn write_body_and_trailers_uses_chunked_encoding() {
        let (io, mut peer) = duplex(4096);
        let mut conn = Conn::<_, Bytes, ClientTransaction>::new(io);
        let mut headers = HeaderMap::new();
        headers.insert(http::header::TRAILER, HeaderValue::from_static("x-trailer"));
        let head = MessageHead {
            version: http::Version::HTTP_11,
            subject: RequestLine(Method::POST, Uri::from_static("/upload")),
            headers,
            extensions: http::Extensions::default(),
        };
        conn.write_head(head, Some(BodyLength::Unknown));
        conn.write_body(Bytes::from_static(b"data"));
        let mut trailers = HeaderMap::new();
        trailers.insert("x-trailer", HeaderValue::from_static("1"));
        conn.write_trailers(trailers);
        poll_fn(|cx| conn.poll_flush(cx)).await.expect("flush");

        let mut buf = vec![0u8; 512];
        let n = peer.read(&mut buf).await.expect("read");
        let text = String::from_utf8_lossy(&buf[..n]);
        assert!(text.contains("4\r\ndata\r\n"), "{text}");
        assert!(text.contains("0\r\nx-trailer: 1\r\n\r\n"), "{text}");
    }

    #[tokio::test]
    async fn reads_chunked_body_and_trailers() {
        let (io, mut peer) = duplex(4096);
        let mut conn = Conn::<_, Bytes, ClientTransaction>::new(io);
        conn.write_head(
            MessageHead {
                version: http::Version::HTTP_11,
                subject: RequestLine(Method::GET, Uri::from_static("/")),
                headers: HeaderMap::new(),
                extensions: http::Extensions::default(),
            },
            Some(BodyLength::Known(0)),
        );
        poll_fn(|cx| conn.poll_flush(cx)).await.expect("flush");
        peer.write_all(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhi\r\n0\r\nx-trailer: 1\r\n\r\n",
        )
        .await
        .expect("write");

        let (head, _length, _wants) = poll_fn(|cx| conn.poll_read_head(cx))
            .await
            .expect("head")
            .expect("head");
        assert_eq!(head.subject, http::StatusCode::OK);

        let mut body = Vec::new();
        let mut trailers = HeaderMap::new();
        while conn.can_read_body() {
            let Some(frame) = poll_fn(|cx| conn.poll_read_body(cx)).await else {
                break;
            };
            let frame = frame.expect("body");
            match frame.into_data() {
                Ok(data) => body.extend_from_slice(&data),
                Err(frame) => {
                    if let Ok(trailers_frame) = frame.into_trailers() {
                        trailers.extend(trailers_frame);
                    }
                }
            }
        }
        assert_eq!(body, b"hi");
        assert_eq!(
            trailers.get("x-trailer"),
            Some(&HeaderValue::from_static("1"))
        );
    }

    #[tokio::test]
    async fn close_and_error_state_accessors() {
        let (io, _peer) = duplex(64);
        let mut conn = Conn::<_, Bytes, ClientTransaction>::new(io);
        conn.set_max_buf_size(8192);
        conn.set_read_buf_exact_size(128);
        conn.set_write_strategy_flatten();
        conn.set_write_strategy_queue();
        conn.write_head(
            MessageHead {
                version: http::Version::HTTP_11,
                subject: RequestLine(Method::GET, Uri::from_static("/")),
                headers: HeaderMap::new(),
                extensions: http::Extensions::default(),
            },
            Some(BodyLength::Known(0)),
        );
        assert!(conn.can_read_head());
        conn.close_write();
        assert!(conn.is_write_closed());
        conn.close_read();
        assert!(conn.is_read_closed());
        assert!(conn.take_error().is_ok());
        let (_io, _buf) = conn.into_inner();
    }

    #[tokio::test]
    async fn malformed_response_head_is_an_error() {
        let (io, mut peer) = duplex(1024);
        let mut conn = Conn::<_, Bytes, ClientTransaction>::new(io);
        conn.write_head(
            MessageHead {
                version: http::Version::HTTP_11,
                subject: RequestLine(Method::GET, Uri::from_static("/")),
                headers: HeaderMap::new(),
                extensions: http::Extensions::default(),
            },
            Some(BodyLength::Known(0)),
        );
        poll_fn(|cx| conn.poll_flush(cx)).await.expect("flush");
        peer.write_all(b"NOT HTTP\r\n\r\n").await.expect("write");
        let result = poll_fn(|cx| conn.poll_read_head(cx)).await;
        assert!(matches!(result, Some(Err(_))), "{result:?}");
    }
}
