use std::{
    convert::TryFrom,
    marker::PhantomData,
    sync::Arc,
    task::{Context, Poll},
};

use bytes::{Buf, Bytes, BytesMut};
use futures_util::{future, ready};
use http::HeaderMap;
use stream::WriteBuf;
#[cfg(feature = "tracing")]
use tracing::{instrument, warn};

/// Upper bound for partially received QPACK encoder/decoder instructions.
///
/// The peer controls instruction lengths, so an unfinished instruction must
/// not be allowed to grow these buffers without bound.
const MAX_QPACK_INSTRUCTION_BUFFER: usize = 16 * 1024 * 1024;

use crate::{
    config::Config,
    error::{
        Code, ConnectionError, StreamError,
        connection_error_creators::{
            CloseRawQuicConnection, CloseStream, HandleFrameStreamErrorOnRequestStream,
        },
        internal_error::InternalConnectionError,
    },
    frame::{FrameStream, FrameStreamError},
    proto::{
        frame::{self, Frame, PayloadLen},
        headers::Header,
        stream::StreamType,
        varint::VarInt,
    },
    qpack,
    quic::{self, RecvStream, SendStream, StreamErrorIncoming},
    shared_state::{ConnectionState, SharedState},
    stream::{self, AcceptRecvStream, AcceptedRecvStream, BufRecvStream, UniStreamHeader},
    webtransport::SessionId,
};

#[allow(missing_docs)]
pub struct AcceptedStreams<C, B>
where
    C: quic::Connection<B>,
    B: Buf,
{
    #[allow(missing_docs)]
    pub wt_uni_streams: Vec<(SessionId, BufRecvStream<C::RecvStream, B>)>,
}

impl<B, C> Default for AcceptedStreams<C, B>
where
    C: quic::Connection<B>,
    B: Buf,
{
    fn default() -> Self {
        Self {
            wt_uni_streams: Default::default(),
        }
    }
}

struct QpackStreams<C, B>
where
    C: quic::Connection<B>,
    B: Buf,
{
    decoder_send: Option<C::SendStream>,
    decoder_recv: Option<AcceptedRecvStream<C::RecvStream, B>>,
    encoder_send: Option<C::SendStream>,
    encoder_recv: Option<AcceptedRecvStream<C::RecvStream, B>>,
}

#[allow(missing_docs)]
pub struct ConnectionInner<C, B>
where
    C: quic::Connection<B>,
    B: Buf,
{
    pub shared: Arc<SharedState>,
    /// TODO: breaking encapsulation just to see if we can get this to work, will fix before merging
    pub conn: C,
    control_send: C::SendStream,
    control_recv: Option<FrameStream<C::RecvStream, B>>,
    qpack_streams: QpackStreams<C, B>,
    /// Partial QPACK encoder instructions read from the peer.
    qpack_encoder_buf: BytesMut,
    /// Partial QPACK decoder instructions read from the peer.
    qpack_decoder_buf: BytesMut,
    /// Buffers incoming uni/recv streams which have yet to be claimed.
    ///
    /// This is opposed to discarding them by returning in `poll_accept_recv`, which may cause them to be missed by something else polling.
    ///
    /// See: <https://datatracker.ietf.org/doc/html/draft-ietf-webtrans-http3/#section-4.5>
    ///
    /// In WebTransport over HTTP/3, the client MAY send its SETTINGS frame, as well as
    /// multiple WebTransport CONNECT requests, WebTransport data streams and WebTransport
    /// datagrams, all within a single flight. As those can arrive out of order, a WebTransport
    /// server could be put into a situation where it receives a stream or a datagram without a
    /// corresponding session. Similarly, a client may receive a server-initiated stream or a
    /// datagram before receiving the CONNECT response headers from the server.To handle this
    /// case, WebTransport endpoints SHOULD buffer streams and datagrams until those can be
    /// associated with an established session. To avoid resource exhaustion, the endpoints
    /// MUST limit the number of buffered streams and datagrams. When the number of buffered
    /// streams is exceeded, a stream SHALL be closed by sending a RESET_STREAM and/or
    /// STOP_SENDING with the H3_WEBTRANSPORT_BUFFERED_STREAM_REJECTED error code. When the
    /// number of buffered datagrams is exceeded, a datagram SHALL be dropped. It is up to an
    /// implementation to choose what stream or datagram to discard.
    accepted_streams: AcceptedStreams<C, B>,
    pending_recv_streams: Vec<Option<AcceptRecvStream<C::RecvStream, B>>>,
    got_peer_settings: bool,
    pub(crate) handled_connection_error: Option<ConnectionError>,
    pub send_grease_frame: bool,
    // tells if the grease steam should be sent
    send_grease_stream_flag: bool,
    // step of the grease sending poll fn
    grease_step: GreaseStatus<C::SendStream, B>,
    pub config: Config,
}

impl<B, C> ConnectionState for ConnectionInner<C, B>
where
    C: quic::Connection<B>,
    B: Buf,
{
    fn shared_state(&self) -> &SharedState {
        &self.shared
    }
}

enum GreaseStatus<S, B>
where
    S: SendStream<B>,
    B: Buf,
{
    /// Grease stream is not started
    NotStarted(PhantomData<B>),
    /// Grease steam is started without data
    Started(Option<S>),
    /// Grease stream is started with data
    DataPrepared(Option<S>),
    /// Data is sent on grease stream
    DataSent(S),
    /// Grease stream is finished
    Finished,
}

impl<B, C> ConnectionInner<C, B>
where
    C: quic::Connection<B>,
    B: Buf,
{
    /// Sends the settings and initializes the control streams
    #[cfg_attr(feature = "tracing", instrument(skip_all, level = "trace"))]
    pub async fn send_control_stream_headers(&mut self) -> Result<(), ConnectionError> {
        #[cfg(test)]
        if !self.config.send_settings {
            return Ok(());
        }

        let settings = frame::Settings::try_from(self.config).map_err(|_err| {
            // TODO: converting a config to settings should never fail
            //       it should be impossible to construct a config which cannot be represented as settings
            self.handle_connection_error(InternalConnectionError::new(
                Code::H3_INTERNAL_ERROR,
                "error when creating settings frame".to_string(),
            ))
        })?;

        #[cfg(feature = "tracing")]
        tracing::debug!("Sending server settings: {:#x?}", settings);

        //= https://www.rfc-editor.org/rfc/rfc9114#section-3.2
        //# After the QUIC connection is
        //# established, a SETTINGS frame MUST be sent by each endpoint as the
        //# initial frame of their respective HTTP control stream.

        //= https://www.rfc-editor.org/rfc/rfc9114#section-6.2.1
        //# Each side MUST initiate a single control stream at the beginning of
        //# the connection and send its SETTINGS frame as the first frame on this
        //# stream.

        //= https://www.rfc-editor.org/rfc/rfc9114#section-7.2.4
        //# A SETTINGS frame MUST be sent as the first frame of
        //# each control stream (see Section 6.2.1) by each peer, and it MUST NOT
        //# be sent subsequently.

        //= https://www.rfc-editor.org/rfc/rfc9114#section-7.2.4
        //= type=implication
        //# SETTINGS frames MUST NOT be sent on any stream other than the control
        //# stream.

        //= https://www.rfc-editor.org/rfc/rfc9114#section-7.2.4.2
        //= type=implication
        //# Endpoints MUST NOT require any data to be received from
        //# the peer prior to sending the SETTINGS frame; settings MUST be sent
        //# as soon as the transport is ready to send data.

        let mut decoder_send = Option::take(&mut self.qpack_streams.decoder_send);
        let mut encoder_send = Option::take(&mut self.qpack_streams.encoder_send);

        let (control, ..) = future::join3(
            stream::write(
                &mut self.control_send,
                WriteBuf::from(UniStreamHeader::Control(settings)),
            ),
            async {
                if let Some(stream) = &mut decoder_send {
                    let _ = stream::write(stream, WriteBuf::from(UniStreamHeader::Decoder)).await;
                }
            },
            async {
                if let Some(stream) = &mut encoder_send {
                    let _ = stream::write(stream, WriteBuf::from(UniStreamHeader::Encoder)).await;
                }
            },
        )
        .await;

        self.qpack_streams.decoder_send = decoder_send;
        self.qpack_streams.encoder_send = encoder_send;

        match control {
            Ok(control) => Ok(control),
            Err(StreamErrorIncoming::ConnectionErrorIncoming { connection_error }) => {
                Err(self.handle_connection_error(connection_error))
            }
            Err(StreamErrorIncoming::StreamTerminated { error_code: err }) => Err(self
                //= https://www.rfc-editor.org/rfc/rfc9114#section-6.2.1
                //# If either control
                //# stream is closed at any point, this MUST be treated as a connection
                //# error of type H3_CLOSED_CRITICAL_STREAM.
                .handle_connection_error(InternalConnectionError::new(
                    Code::H3_CLOSED_CRITICAL_STREAM,
                    format!(
                        "control stream was requested to stop sending with error code {}",
                        err
                    ),
                ))),
            Err(StreamErrorIncoming::Unknown(error)) => {
                Err(self.handle_connection_error(InternalConnectionError::new(
                    Code::H3_CLOSED_CRITICAL_STREAM,
                    format!("an error occurred on the control stream {}", error),
                )))
            }
        }
    }

    /// Initiates the connection and opens a control stream
    #[cfg_attr(feature = "tracing", instrument(skip_all, level = "trace"))]
    pub async fn new(
        mut conn: C,
        shared: Arc<SharedState>,
        config: Config,
    ) -> Result<Self, ConnectionError> {
        //= https://www.rfc-editor.org/rfc/rfc9114#section-6.2
        //# Endpoints SHOULD create the HTTP control stream as well as the
        //# unidirectional streams required by mandatory extensions (such as the
        //# QPACK encoder and decoder streams) first, and then create additional

        // start streams
        let (control_send, qpack_encoder, qpack_decoder) = (
            future::poll_fn(|cx| conn.poll_open_send(cx)).await,
            future::poll_fn(|cx| conn.poll_open_send(cx)).await,
            future::poll_fn(|cx| conn.poll_open_send(cx)).await,
        );

        let control_send = match control_send {
            Err(StreamErrorIncoming::ConnectionErrorIncoming { connection_error }) => {
                return Err(conn.handle_quic_error_raw(connection_error));
            }
            Err(StreamErrorIncoming::StreamTerminated { error_code: err }) => {
                return Err(
                    //= https://www.rfc-editor.org/rfc/rfc9114#section-6.2.1
                    //# If either control
                    //# stream is closed at any point, this MUST be treated as a connection
                    //# error of type H3_CLOSED_CRITICAL_STREAM.
                    conn.close_raw_connection_with_h3_error(InternalConnectionError::new(
                        Code::H3_CLOSED_CRITICAL_STREAM,
                        format!(
                            "control stream was requested to stop sending with error code {}",
                            err,
                        ),
                    )),
                );
            }
            Err(StreamErrorIncoming::Unknown(error)) => {
                return Err(
                    conn.close_raw_connection_with_h3_error(InternalConnectionError::new(
                        Code::H3_CLOSED_CRITICAL_STREAM,
                        format!("an error occurred on the control stream {}", error),
                    )),
                );
            }
            Ok(control_send) => control_send,
        };

        let qpack_streams = QpackStreams {
            decoder_send: qpack_decoder.ok(),
            decoder_recv: None,
            encoder_send: qpack_encoder.ok(),
            encoder_recv: None,
        };

        //= https://www.rfc-editor.org/rfc/rfc9114#section-6.2.1
        //= type=implication
        //# The
        //# sender MUST NOT close the control stream, and the receiver MUST NOT
        //# request that the sender close the control stream.
        let mut conn_inner = Self {
            shared,
            conn,
            control_send,
            control_recv: None,
            qpack_streams,
            qpack_encoder_buf: BytesMut::new(),
            qpack_decoder_buf: BytesMut::new(),
            handled_connection_error: None,
            pending_recv_streams: Vec::with_capacity(3),
            got_peer_settings: false,
            send_grease_frame: config.send_grease,
            config,
            accepted_streams: Default::default(),
            // send grease stream if configured
            send_grease_stream_flag: config.send_grease,
            // start at first step
            grease_step: GreaseStatus::NotStarted(PhantomData),
        };
        conn_inner.send_control_stream_headers().await?;

        Ok(conn_inner)
    }

    /// Send GOAWAY with specified max_id, iff max_id is smaller than the previous one.
    #[cfg_attr(feature = "tracing", instrument(skip_all, level = "trace"))]
    pub async fn shutdown<T>(
        &mut self,
        sent_closing: &mut Option<T>,
        max_id: T,
    ) -> Result<(), ConnectionError>
    where
        T: From<VarInt> + PartialOrd<T> + Copy,
        VarInt: From<T>,
    {
        if let Some(sent_id) = sent_closing {
            if *sent_id <= max_id {
                return Ok(());
            }
        }

        *sent_closing = Some(max_id);
        self.set_closing();

        //= https://www.rfc-editor.org/rfc/rfc9114#section-3.3
        //# When either endpoint chooses to close the HTTP/3
        //# connection, the terminating endpoint SHOULD first send a GOAWAY frame
        //# (Section 5.2) so that both endpoints can reliably determine whether
        //# previously sent frames have been processed and gracefully complete or
        //# terminate any necessary remaining tasks.
        match stream::write(&mut self.control_send, Frame::Goaway(max_id.into())).await {
            Ok(()) => Ok(()),
            Err(StreamErrorIncoming::ConnectionErrorIncoming { connection_error }) => {
                Err(self.handle_connection_error(connection_error))
            }
            Err(StreamErrorIncoming::StreamTerminated { error_code: err }) => Err(self
                //= https://www.rfc-editor.org/rfc/rfc9114#section-6.2.1
                //# If either control
                //# stream is closed at any point, this MUST be treated as a connection
                //# error of type H3_CLOSED_CRITICAL_STREAM.
                .handle_connection_error(InternalConnectionError::new(
                    Code::H3_CLOSED_CRITICAL_STREAM,
                    format!(
                        "control stream was requested to stop sending with error code {}",
                        err
                    ),
                ))),
            Err(StreamErrorIncoming::Unknown(error)) => {
                Err(self.handle_connection_error(InternalConnectionError::new(
                    Code::H3_CLOSED_CRITICAL_STREAM,
                    format!("an error occurred on the control stream {}", error),
                )))
            }
        }
    }

    #[allow(missing_docs)]
    #[cfg_attr(feature = "tracing", instrument(skip_all, level = "trace"))]
    pub fn poll_accept_bi(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<C::BidiStream, ConnectionError>> {
        let _ = self.poll_connection_error(cx)?;

        // Accept the request by accepting the next bidirectional stream
        // .into().into() converts the impl QuicError into crate::error::Error.
        // The `?` operator doesn't work here for some reason.
        self.conn
            .poll_accept_bidi(cx)
            .map_err(|e| self.handle_connection_error(e))
    }

    /// Polls incoming streams
    ///
    /// Accepted streams which are not control, decoder, or encoder streams are buffer in `accepted_recv_streams`
    #[cfg_attr(feature = "tracing", instrument(skip_all, level = "trace"))]
    pub fn poll_accept_recv(&mut self, cx: &mut Context<'_>) -> Result<(), ConnectionError> {
        let _ = self.poll_connection_error(cx)?;

        // Get all currently pending streams
        while let Poll::Ready(stream) = self
            .conn
            .poll_accept_recv(cx)
            .map_err(|e| self.handle_connection_error(e))?
        {
            self.pending_recv_streams
                .push(Some(AcceptRecvStream::new(stream)))
        }

        for stream in self.pending_recv_streams.iter_mut().filter(|s| s.is_some()) {
            // Defensive: the `filter` above guarantees `Some`, but use a match
            // instead of `expect` so a vendored fork cannot panic if the
            // invariant ever breaks.
            let poll_result = match stream.as_mut() {
                Some(s) => s.poll_type(cx),
                None => continue,
            };
            let resolved = match poll_result {
                Poll::Ready(Err(stream::PollTypeError::IncomingError(e))) => {
                    return Err(self.handle_connection_error(e));
                }
                Poll::Ready(Err(stream::PollTypeError::InternalError(e))) => {
                    return Err(self.handle_connection_error(e));
                }
                Poll::Ready(Err(stream::PollTypeError::EndOfStream)) =>
                //= https://www.rfc-editor.org/rfc/rfc9114#section-6.2
                //# A receiver MUST tolerate unidirectional streams being
                //# closed or reset prior to the reception of the unidirectional stream
                //# header.
                {
                    // remove the stream if it was closed before the header was received
                    let _ = stream.take();
                    continue;
                }
                // Defensive: `filter` guarantees `Some`, so `take` returns the
                // value. Guard against `None` defensively instead of `expect`.
                Poll::Ready(Ok(())) => match stream.take() {
                    Some(r) => r,
                    None => continue,
                },
                Poll::Pending => continue,
            };

            match resolved.into_stream() {
                //= https://www.rfc-editor.org/rfc/rfc9114#section-6.2.1
                //# Only one control stream per peer is permitted;
                //# receipt of a second stream claiming to be a control stream MUST be
                //# treated as a connection error of type H3_STREAM_CREATION_ERROR.
                AcceptedRecvStream::Control(s) => {
                    if self.control_recv.is_some() {
                        return Err(self.handle_connection_error(InternalConnectionError::new(
                            Code::H3_STREAM_CREATION_ERROR,
                            "got two control streams".to_string(),
                        )));
                    }
                    self.control_recv = Some(s);
                }
                enc @ AcceptedRecvStream::Encoder(_) => {
                    if let Some(_prev) = self.qpack_streams.encoder_recv.replace(enc) {
                        return Err(self.handle_connection_error(InternalConnectionError::new(
                            Code::H3_STREAM_CREATION_ERROR,
                            "got two encoder streams".to_string(),
                        )));
                    }
                }
                dec @ AcceptedRecvStream::Decoder(_) => {
                    if let Some(_prev) = self.qpack_streams.decoder_recv.replace(dec) {
                        return Err(self.handle_connection_error(InternalConnectionError::new(
                            Code::H3_STREAM_CREATION_ERROR,
                            "got two decoder streams".to_string(),
                        )));
                    }
                }
                AcceptedRecvStream::WebTransportUni(id, s)
                    if self.config.settings.enable_webtransport =>
                {
                    // Store until someone else picks it up, like a webtransport session which is
                    // not yet established.
                    self.accepted_streams.wt_uni_streams.push((id, s))
                }

                //= https://www.rfc-editor.org/rfc/rfc9114#section-6.2.3
                //= type=implication
                //# Endpoints MUST NOT consider these streams to have any meaning upon
                //# receipt.
                AcceptedRecvStream::Unknown(mut stream) => {
                    //= https://www.rfc-editor.org/rfc/rfc9114#section-6.2
                    //# Recipients of unknown stream types MUST
                    //# either abort reading of the stream or discard incoming data without
                    //# further processing.

                    //= https://www.rfc-editor.org/rfc/rfc9114#section-6.2
                    //# If reading is aborted, the recipient SHOULD use
                    //# the H3_STREAM_CREATION_ERROR error code or a reserved error code
                    //# (Section 8.1).

                    //= https://www.rfc-editor.org/rfc/rfc9114#section-6.2
                    //= type=implication
                    //# The recipient MUST NOT consider unknown stream types
                    //# to be a connection error of any kind.

                    stream.stop_sending(Code::H3_STREAM_CREATION_ERROR.value());
                }
                AcceptedRecvStream::Push(mut stream) => {
                    // A conforming server must not push without a MAX_PUSH_ID.
                    // Reject instead of retaining an unread stream forever.
                    stream.stop_sending(Code::H3_ID_ERROR);
                    return Err(self.handle_connection_error(InternalConnectionError::new(
                        Code::H3_ID_ERROR,
                        "received a push stream without advertising MAX_PUSH_ID".to_string(),
                    )));
                }
                _ => (),
            };
        }

        // Remove all None values
        self.pending_recv_streams.retain(|s| s.is_some());

        Ok(())
    }

    /// Poll the QPACK encoder/decoder streams and flush pending acks.
    ///
    /// The decoder stream writes are best-effort: QUIC buffers them and
    /// `poll_ready` provides backpressure. Encoder instructions are applied to
    /// the shared dynamic decoder immediately so blocked response streams can
    /// make progress.
    #[cfg_attr(feature = "tracing", instrument(skip_all, level = "trace"))]
    fn poll_qpack(&mut self, cx: &mut Context<'_>) -> Result<(), ConnectionError> {
        // Flush decoder instructions (HeaderAck / InsertCountIncrement).
        let acks = {
            let mut pending = self
                .shared
                .qpack_acks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if pending.is_empty() {
                None
            } else {
                Some(Bytes::from(std::mem::take(&mut *pending)))
            }
        };
        if let Some(acks) = acks {
            if let Some(stream) = self.qpack_streams.decoder_send.as_mut() {
                let mut send_error = None;
                match stream.send_data(WriteBuf::from_raw(acks)) {
                    Ok(()) => {
                        let _ = stream.poll_ready(cx);
                    }
                    Err(error) => send_error = Some(error),
                }
                if let Some(error) = send_error {
                    return Err(self.handle_connection_error(InternalConnectionError::new(
                        Code::H3_INTERNAL_ERROR,
                        format!("failed to write QPACK decoder instructions: {error}"),
                    )));
                }
            } else {
                self.shared.push_qpack_acks(&acks);
            }
        }

        // Flush request encoder instructions to the encoder stream.
        let encoder_out = {
            let mut pending = self
                .shared
                .qpack_encoder_out
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if pending.is_empty() {
                None
            } else {
                Some(Bytes::from(std::mem::take(&mut *pending)))
            }
        };
        if let Some(bytes) = encoder_out {
            if let Some(stream) = self.qpack_streams.encoder_send.as_mut() {
                let mut send_error = None;
                match stream.send_data(WriteBuf::from_raw(bytes)) {
                    Ok(()) => {
                        let _ = stream.poll_ready(cx);
                    }
                    Err(error) => send_error = Some(error),
                }
                if let Some(error) = send_error {
                    return Err(self.handle_connection_error(InternalConnectionError::new(
                        Code::H3_INTERNAL_ERROR,
                        format!("failed to write QPACK encoder instructions: {error}"),
                    )));
                }
            } else {
                self.shared.push_qpack_encoder_out(&bytes);
            }
        }

        // Apply encoder instructions to the shared dynamic decoder.
        if let Some(AcceptedRecvStream::Encoder(stream)) = self.qpack_streams.encoder_recv.as_mut()
        {
            match stream.poll_read(cx) {
                Poll::Ready(Ok(eos)) => {
                    while let Some(chunk) = stream.take_chunk(usize::MAX) {
                        self.qpack_encoder_buf.extend_from_slice(&chunk);
                    }
                    if self.qpack_encoder_buf.len() > MAX_QPACK_INSTRUCTION_BUFFER {
                        return Err(self.handle_connection_error(InternalConnectionError::new(
                            Code::QPACK_DECOMPRESSION_FAILED,
                            "QPACK encoder instructions exceeded the size limit".to_string(),
                        )));
                    }
                    if !self.qpack_encoder_buf.is_empty() {
                        let mut ack_buf = Vec::new();
                        let result = {
                            let mut decoder = self
                                .shared
                                .qpack_decoder
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            decoder.on_encoder_recv(&mut self.qpack_encoder_buf, &mut ack_buf)
                        };
                        match result {
                            Ok(_) => {
                                self.shared.push_qpack_acks(&ack_buf);
                                self.shared.notify_qpack_updated();
                            }
                            Err(error) => {
                                return Err(self.handle_connection_error(
                                    InternalConnectionError::new(
                                        Code::QPACK_DECOMPRESSION_FAILED,
                                        format!(
                                            "failed to read QPACK encoder instructions: {error}"
                                        ),
                                    ),
                                ));
                            }
                        }
                    }
                    if eos {
                        return Err(self.handle_connection_error(InternalConnectionError::new(
                            Code::H3_CLOSED_CRITICAL_STREAM,
                            "QPACK encoder stream closed".to_string(),
                        )));
                    }
                }
                Poll::Ready(Err(error)) => {
                    return Err(self.handle_connection_error(InternalConnectionError::new(
                        Code::H3_CLOSED_CRITICAL_STREAM,
                        format!("QPACK encoder stream error: {error}"),
                    )));
                }
                Poll::Pending => {}
            }
        }

        // Apply the peer's decoder instructions to our request encoder.
        if let Some(AcceptedRecvStream::Decoder(stream)) = self.qpack_streams.decoder_recv.as_mut()
        {
            match stream.poll_read(cx) {
                Poll::Ready(Ok(eos)) => {
                    while let Some(chunk) = stream.take_chunk(usize::MAX) {
                        self.qpack_decoder_buf.extend_from_slice(&chunk);
                    }
                    if self.qpack_decoder_buf.len() > MAX_QPACK_INSTRUCTION_BUFFER {
                        return Err(self.handle_connection_error(InternalConnectionError::new(
                            Code::QPACK_DECOMPRESSION_FAILED,
                            "QPACK decoder instructions exceeded the size limit".to_string(),
                        )));
                    }
                    if !self.qpack_decoder_buf.is_empty() {
                        let result = {
                            let mut encoder = self
                                .shared
                                .qpack_encoder
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            encoder.on_decoder_recv(&mut self.qpack_decoder_buf)
                        };
                        if let Err(error) = result {
                            return Err(self.handle_connection_error(
                                InternalConnectionError::new(
                                    Code::QPACK_DECOMPRESSION_FAILED,
                                    format!("failed to read QPACK decoder instructions: {error}"),
                                ),
                            ));
                        }
                    }
                    if eos {
                        return Err(self.handle_connection_error(InternalConnectionError::new(
                            Code::H3_CLOSED_CRITICAL_STREAM,
                            "QPACK decoder stream closed".to_string(),
                        )));
                    }
                }
                Poll::Ready(Err(error)) => {
                    return Err(self.handle_connection_error(InternalConnectionError::new(
                        Code::H3_CLOSED_CRITICAL_STREAM,
                        format!("QPACK decoder stream error: {error}"),
                    )));
                }
                Poll::Pending => {}
            }
        }

        Ok(())
    }

    /// Waits for the control stream to be received and reads subsequent frames.
    #[cfg_attr(feature = "tracing", instrument(skip_all, level = "trace"))]
    pub fn poll_control(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Frame<PayloadLen>, ConnectionError>> {
        // check if a connection error occurred on a stream
        let _ = self.poll_connection_error(cx)?;

        // QPACK streams are independent of the control stream; poll them on
        // every driver wakeup.
        if let Err(error) = self.poll_qpack(cx) {
            return Poll::Ready(Err(error));
        }

        let recv = {
            // TODO
            self.poll_accept_recv(cx)?;
            if let Some(v) = &mut self.control_recv {
                v
            } else {
                // Try later
                return Poll::Pending;
            }
        };

        let res = match ready!(recv.poll_next(cx)) {
            Err(FrameStreamError::Quic(StreamErrorIncoming::ConnectionErrorIncoming {
                connection_error,
            })) => return Poll::Ready(Err(self.handle_connection_error(connection_error))),
            Err(FrameStreamError::Quic(StreamErrorIncoming::StreamTerminated {
                error_code: err,
            })) =>
            //= https://www.rfc-editor.org/rfc/rfc9114#section-6.2.1
            //# If either control
            //# stream is closed at any point, this MUST be treated as a connection
            //# error of type H3_CLOSED_CRITICAL_STREAM.
            // TODO: Add Test, that reset also triggers this
            {
                return Poll::Ready(Err(self.handle_connection_error(
                    InternalConnectionError::new(
                        Code::H3_CLOSED_CRITICAL_STREAM,
                        format!("control stream was reset with error code {}", err),
                    ),
                )));
            }
            Err(FrameStreamError::Quic(StreamErrorIncoming::Unknown(error))) => {
                return Poll::Ready(Err(self.handle_connection_error(
                    InternalConnectionError::new(
                        Code::H3_CLOSED_CRITICAL_STREAM,
                        format!("an error occurred on the control stream {}", error),
                    ),
                )));
            }
            Err(FrameStreamError::UnexpectedEnd) =>
            //= https://www.rfc-editor.org/rfc/rfc9114#section-7.1
            //# When a stream terminates cleanly, if the last frame on the stream was
            //# truncated, this MUST be treated as a connection error of type
            //# H3_FRAME_ERROR.
            {
                return Poll::Ready(Err(self.handle_connection_error(
                    InternalConnectionError::new(
                        Code::H3_FRAME_ERROR,
                        "received incomplete frame".to_string(),
                    ),
                )));
            }
            Err(FrameStreamError::Proto(frame_error)) => {
                return Poll::Ready(Err(self.handle_connection_error(
                    InternalConnectionError::got_frame_error(frame_error),
                )));
            }
            Ok(None) =>
            //= https://www.rfc-editor.org/rfc/rfc9114#section-6.2.1
            //# If either control
            //# stream is closed at any point, this MUST be treated as a connection
            //# error of type H3_CLOSED_CRITICAL_STREAM.
            {
                return Poll::Ready(Err(self.handle_connection_error(
                    InternalConnectionError::new(
                        Code::H3_CLOSED_CRITICAL_STREAM,
                        "control stream was closed".to_string(),
                    ),
                )));
            }
            Ok(Some(Frame::Settings(settings))) => {
                if !self.got_peer_settings {
                    // Received settings frame

                    self.got_peer_settings = true;
                    self.set_settings((&settings).into());

                    Frame::Settings(settings)
                } else {
                    //= https://www.rfc-editor.org/rfc/rfc9114#section-7.2.4
                    //# If an endpoint receives a second SETTINGS
                    //# frame on the control stream, the endpoint MUST respond with a
                    //# connection error of type H3_FRAME_UNEXPECTED.
                    return Poll::Ready(Err(self.handle_connection_error(
                        InternalConnectionError::new(
                            Code::H3_FRAME_UNEXPECTED,
                            "second settings frame received".to_string(),
                        ),
                    )));
                }
            }
            Ok(Some(frame)) if !self.got_peer_settings => {
                // We received a frame before the settings frame
                //= https://www.rfc-editor.org/rfc/rfc9114#section-6.2.1
                //# If the first frame of the control stream is any other frame
                //# type, this MUST be treated as a connection error of type
                //# H3_MISSING_SETTINGS.
                return Poll::Ready(Err(self.handle_connection_error(
                    InternalConnectionError::new(
                        Code::H3_MISSING_SETTINGS,
                        format!("received frame {:?} before settings", frame),
                    ),
                )));
            }
            Ok(Some(
                frame @ Frame::Goaway(_)
                | frame @ Frame::CancelPush(_)
                | frame @ Frame::MaxPushId(_),
            )) => {
                // handle these frames in client/server imples
                frame
            }
            Ok(Some(frame)) => {
                // All other frames are not allowed on the control stream
                // Unknown frames are not covered by the Frame enum and poll_next will just ignore them
                //= https://www.rfc-editor.org/rfc/rfc9114#section-7.2.1
                //= type=implication
                //# DATA frames MUST be associated with an HTTP request or response.

                //= https://www.rfc-editor.org/rfc/rfc9114#section-7.2.1
                //# If
                //# a DATA frame is received on a control stream, the recipient MUST
                //# respond with a connection error of type H3_FRAME_UNEXPECTED.

                //= https://www.rfc-editor.org/rfc/rfc9114#section-7.2.2
                //# If a HEADERS frame is received on a control stream, the recipient
                //# MUST respond with a connection error of type H3_FRAME_UNEXPECTED.
                return Poll::Ready(Err(self.handle_connection_error(
                    InternalConnectionError::new(
                        Code::H3_FRAME_UNEXPECTED,
                        format!("received unexpected frame {:?} on control stream", frame),
                    ),
                )));
            }
        };

        if self.send_grease_stream_flag {
            //= https://www.rfc-editor.org/rfc/rfc9114#section-6.2.3
            //# They MAY also be
            //# sent on connections where no data is currently being transferred.
            ready!(self.poll_grease_stream(cx));
        }

        Poll::Ready(Ok(res))
    }

    #[cfg_attr(feature = "tracing", instrument(skip_all, level = "trace"))]
    pub(crate) fn process_goaway<T>(
        &mut self,
        recv_closing: &mut Option<T>,
        id: VarInt,
    ) -> Result<(), ConnectionError>
    where
        T: From<VarInt> + Copy,
        VarInt: From<T>,
    {
        {
            //= https://www.rfc-editor.org/rfc/rfc9114#section-5.2
            //# An endpoint MAY send multiple GOAWAY frames indicating different
            //# identifiers, but the identifier in each frame MUST NOT be greater
            //# than the identifier in any previous frame, since clients might
            //# already have retried unprocessed requests on another HTTP connection.

            //= https://www.rfc-editor.org/rfc/rfc9114#section-5.2
            //# Like the server,
            //# the client MAY send subsequent GOAWAY frames so long as the specified
            //# push ID is no greater than any previously sent value.
            if let Some(prev_id) = recv_closing.map(VarInt::from) {
                if prev_id < id {
                    //= https://www.rfc-editor.org/rfc/rfc9114#section-5.2
                    //# Receiving a GOAWAY containing a larger identifier than previously
                    //# received MUST be treated as a connection error of type H3_ID_ERROR.
                    return Err(self.handle_connection_error(InternalConnectionError::new(
                        Code::H3_ID_ERROR,
                        format!(
                            "received a GoAway ({}) greater than the former one ({})",
                            id, prev_id
                        ),
                    )));
                }
            }
            *recv_closing = Some(id.into());
            self.set_closing();
            Ok(())
        }
    }

    // start grease stream and send data
    #[cfg_attr(feature = "tracing", instrument(skip_all, level = "trace"))]
    fn poll_grease_stream(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if matches!(self.grease_step, GreaseStatus::NotStarted(_)) {
            self.grease_step = match self.conn.poll_open_send(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(_)) => {
                    // could not create grease stream
                    // don't try again
                    self.send_grease_stream_flag = false;

                    #[cfg(feature = "tracing")]
                    warn!("grease stream creation failed with");

                    return Poll::Ready(());
                }
                Poll::Ready(Ok(stream)) => GreaseStatus::Started(Some(stream)),
            };
        };
        //= https://www.rfc-editor.org/rfc/rfc9114#section-6.2.3
        //# Stream types of the format 0x1f * N + 0x21 for non-negative integer
        //# values of N are reserved to exercise the requirement that unknown
        //# types be ignored.  These streams have no semantics, and they can be
        //# sent when application-layer padding is desired.  They MAY also be
        //# sent on connections where no data is currently being transferred.
        if let GreaseStatus::Started(stream) = &mut self.grease_step {
            if let Some(stream) = stream {
                if stream
                    .send_data((StreamType::grease(), Frame::Grease))
                    .is_err()
                {
                    self.send_grease_stream_flag = false;

                    #[cfg(feature = "tracing")]
                    warn!("write data on grease stream failed with");

                    return Poll::Ready(());
                };
            }
            self.grease_step = GreaseStatus::DataPrepared(stream.take());
        };

        if let GreaseStatus::DataPrepared(stream) = &mut self.grease_step {
            if let Some(stream) = stream {
                match stream.poll_ready(cx) {
                    Poll::Ready(Ok(_)) => (),
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(_)) => {
                        // could not write grease frame
                        // don't try again
                        self.send_grease_stream_flag = false;

                        #[cfg(feature = "tracing")]
                        warn!("write data on grease stream failed with");

                        return Poll::Ready(());
                    }
                };
            }
            self.grease_step = GreaseStatus::DataSent(match stream.take() {
                Some(stream) => stream,
                None => {
                    // this should never happen
                    self.send_grease_stream_flag = false;
                    return Poll::Ready(());
                }
            });
        };

        //= https://www.rfc-editor.org/rfc/rfc9114#section-6.2.3
        //= type=implication
        //# When sending a reserved stream type,
        //# the implementation MAY either terminate the stream cleanly or reset
        //# it.
        if let GreaseStatus::DataSent(stream) = &mut self.grease_step {
            //= https://www.rfc-editor.org/rfc/rfc9114#section-6.2.3
            //= type=exception
            //# When resetting the stream, either the H3_NO_ERROR error code or
            //# a reserved error code (Section 8.1) SHOULD be used.
            // We terminate the stream cleanly so no H3_NO_ERROR is needed
            match stream.poll_finish(cx) {
                Poll::Ready(Ok(_)) => (),
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(_)) => {
                    // could not finish grease stream
                    // don't try again
                    self.send_grease_stream_flag = false;

                    #[cfg(feature = "tracing")]
                    warn!("finish grease stream failed with");

                    return Poll::Ready(());
                }
            };
            self.grease_step = GreaseStatus::Finished;
        };

        // grease stream is closed
        // don't do another one
        self.send_grease_stream_flag = false;
        Poll::Ready(())
    }

    #[allow(missing_docs)]
    #[cfg_attr(feature = "tracing", instrument(skip_all, level = "trace"))]
    pub fn accepted_streams_mut(&mut self) -> &mut AcceptedStreams<C, B> {
        &mut self.accepted_streams
    }
}

#[allow(missing_docs)]
pub struct RequestStream<S, B> {
    pub(super) stream: FrameStream<S, B>,
    pub(super) trailers: Option<Bytes>,
    pub(super) conn_state: Arc<SharedState>,
    pub(super) max_field_section_size: u64,
    send_grease_frame: bool,
}

impl<S, B> RequestStream<S, B> {
    /// QUIC stream id as a plain integer (for QPACK acknowledgements).
    pub(crate) fn recv_id(&self) -> u64
    where
        S: quic::RecvStream,
    {
        self.stream.recv_id_u64()
    }

    #[allow(missing_docs)]
    pub const fn new(
        stream: FrameStream<S, B>,
        max_field_section_size: u64,
        conn_state: Arc<SharedState>,
        grease: bool,
    ) -> Self {
        Self {
            stream,
            conn_state,
            max_field_section_size,
            trailers: None,
            send_grease_frame: grease,
        }
    }
}

impl<S, B> ConnectionState for RequestStream<S, B> {
    fn shared_state(&self) -> &SharedState {
        &self.conn_state
    }
}

impl<S, B> CloseStream for RequestStream<S, B> {}

impl<S, B> RequestStream<S, B>
where
    S: quic::RecvStream,
{
    /// Receive some of the request/response body.
    #[cfg_attr(feature = "tracing", instrument(skip_all, level = "trace"))]
    pub fn poll_recv_data(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<impl Buf + use<S, B>>, StreamError>> {
        if !self.stream.has_data() {
            match ready!(self.stream.poll_next(cx)) {
                Err(frame_stream_error) => {
                    return Poll::Ready(Err(
                        self.handle_frame_stream_error_on_request_stream(frame_stream_error)
                    ));
                }
                Ok(None) => return Poll::Ready(Ok(None)),
                Ok(Some(Frame::Headers(encoded))) => {
                    self.trailers = Some(encoded);
                    // Received trailers, no more data expected
                    return Poll::Ready(Ok(None));
                }
                Ok(Some(Frame::Data { .. })) => (),
                Ok(Some(other_frame)) => {
                    //= https://www.rfc-editor.org/rfc/rfc9114#section-4.1
                    //# Receipt of an invalid sequence of frames MUST be treated as a
                    //# connection error of type H3_FRAME_UNEXPECTED.

                    //= https://www.rfc-editor.org/rfc/rfc9114#section-7.2.3
                    //# Receiving a
                    //# CANCEL_PUSH frame on a stream other than the control stream MUST be
                    //# treated as a connection error of type H3_FRAME_UNEXPECTED.

                    //= https://www.rfc-editor.org/rfc/rfc9114#section-7.2.4
                    //# If an endpoint receives a SETTINGS frame on a different
                    //# stream, the endpoint MUST respond with a connection error of type
                    //# H3_FRAME_UNEXPECTED.

                    //= https://www.rfc-editor.org/rfc/rfc9114#section-7.2.6
                    //# A client MUST treat a GOAWAY frame on a stream other than
                    //# the control stream as a connection error of type H3_FRAME_UNEXPECTED.

                    //= https://www.rfc-editor.org/rfc/rfc9114#section-7.2.7
                    //# The MAX_PUSH_ID frame is always sent on the control stream.  Receipt
                    //# of a MAX_PUSH_ID frame on any other stream MUST be treated as a
                    //# connection error of type H3_FRAME_UNEXPECTED.

                    return Poll::Ready(Err(self.handle_connection_error_on_stream(
                        InternalConnectionError::new(
                            Code::H3_FRAME_UNEXPECTED,
                            format!("unexpected frame: {:?}", other_frame),
                        ),
                    )));
                }
            };
        }

        self.stream
            .poll_data(cx)
            .map_err(|error| self.handle_frame_stream_error_on_request_stream(error))
    }

    /// Poll receive trailers.
    #[cfg_attr(feature = "tracing", instrument(skip_all, level = "trace"))]
    pub fn poll_recv_trailers(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<HeaderMap>, StreamError>> {
        let trailers = if let Some(encoded) = self.trailers.take() {
            encoded
        } else {
            match ready!(self.stream.poll_next(cx)) {
                Err(frame_stream_error) => {
                    return Poll::Ready(Err(
                        self.handle_frame_stream_error_on_request_stream(frame_stream_error)
                    ));
                }
                Ok(None) => return Poll::Ready(Ok(None)),
                Ok(Some(Frame::Headers(encoded))) => encoded,
                Ok(Some(other_frame)) => {
                    //= https://www.rfc-editor.org/rfc/rfc9114#section-4.1
                    //# Receipt of an invalid sequence of frames MUST be treated as a
                    //# connection error of type H3_FRAME_UNEXPECTED.

                    //= https://www.rfc-editor.org/rfc/rfc9114#section-7.2.3
                    //# Receiving a
                    //# CANCEL_PUSH frame on a stream other than the control stream MUST be
                    //# treated as a connection error of type H3_FRAME_UNEXPECTED.

                    //= https://www.rfc-editor.org/rfc/rfc9114#section-7.2.4
                    //# If an endpoint receives a SETTINGS frame on a different
                    //# stream, the endpoint MUST respond with a connection error of type
                    //# H3_FRAME_UNEXPECTED.

                    //= https://www.rfc-editor.org/rfc/rfc9114#section-7.2.6
                    //# A client MUST treat a GOAWAY frame on a stream other than
                    //# the control stream as a connection error of type H3_FRAME_UNEXPECTED.

                    //= https://www.rfc-editor.org/rfc/rfc9114#section-7.2.7
                    //# The MAX_PUSH_ID frame is always sent on the control stream.  Receipt
                    //# of a MAX_PUSH_ID frame on any other stream MUST be treated as a
                    //# connection error of type H3_FRAME_UNEXPECTED.
                    return Poll::Ready(Err(self.handle_connection_error_on_stream(
                        InternalConnectionError::new(
                            Code::H3_FRAME_UNEXPECTED,
                            format!("unexpected frame: {:?}", other_frame),
                        ),
                    )));
                }
            }
        };

        if !self.stream.is_eos() {
            // Get the trailing frame. After trailers no known frame is allowed.
            // But there still can be unknown frames.
            //= https://www.rfc-editor.org/rfc/rfc9114#section-4.1
            //# Receipt of an invalid sequence of frames MUST be treated as a
            //# connection error of type H3_FRAME_UNEXPECTED.

            match self.stream.poll_next(cx) {
                Poll::Ready(Err(frame_stream_error)) => {
                    return Poll::Ready(Err(
                        self.handle_frame_stream_error_on_request_stream(frame_stream_error)
                    ));
                }
                Poll::Ready(Ok(Some(trailing_frame))) => {
                    // Received a known frame after trailers -> fail.
                    return Poll::Ready(Err(self.handle_connection_error_on_stream(
                        InternalConnectionError::new(
                            Code::H3_FRAME_UNEXPECTED,
                            format!("unexpected frame: {:?}", trailing_frame),
                        ),
                    )));
                }
                // Stream is finished no problematic frames received
                Poll::Ready(Ok(None)) => (),
                Poll::Pending => {
                    // save the trailers and try again.
                    self.trailers = Some(trailers);
                    return Poll::Pending;
                }
            }
        }

        // The stream is at EOF here, so a blocked block can only make
        // progress through a QPACK encoder-instruction update.
        if self.get_conn_error().is_some() {
            return Poll::Ready(Err(self.handle_connection_error_on_stream(
                InternalConnectionError {
                    code: Code::QPACK_DECOMPRESSION_FAILED,
                    message: "connection closed while waiting for QPACK references".to_string(),
                },
            )));
        }
        self.conn_state.register_qpack_waker(cx.waker());
        // Close the race with a connection error raised between the check
        // above and the waker registration: the error path notifies waiters
        // only after the waker is registered.
        if self.get_conn_error().is_some() {
            return Poll::Ready(Err(self.handle_connection_error_on_stream(
                InternalConnectionError {
                    code: Code::QPACK_DECOMPRESSION_FAILED,
                    message: "connection closed while waiting for QPACK references".to_string(),
                },
            )));
        }
        let stream_id = self.recv_id();
        let decoded = {
            let decoder = self
                .conn_state
                .qpack_decoder
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut block = &trailers[..];
            decoder.decode_header_with_limit(&mut block, self.max_field_section_size)
        };
        let fields = match decoded {
            //= https://www.rfc-editor.org/rfc/rfc9204#section-2.1.2
            //# If the decoder encounters a reference to a dynamic table entry
            //# that has not yet been received, it MUST treat the field block
            //# as blocked and wait.
            Err(qpack::DecoderError::MissingRefs(_)) => {
                self.trailers = Some(trailers);
                return Poll::Pending;
            }
            //= https://www.rfc-editor.org/rfc/rfc9114#section-4.2.2
            //# An HTTP/3 implementation MAY impose a limit on the maximum size of
            //# the message header it will accept on an individual HTTP message.
            Err(qpack::DecoderError::HeaderTooLong(cancel_size)) => {
                return Poll::Ready(Err(StreamError::HeaderTooBig {
                    actual_size: cancel_size,
                    max_size: self.max_field_section_size,
                }));
            }
            Ok(decoded) => {
                let mut ack = Vec::new();
                qpack::ack_header(stream_id, &mut ack);
                self.conn_state.push_qpack_acks(&ack);
                decoded.fields
            }
            Err(_e) => {
                return Poll::Ready(Err(self.handle_connection_error_on_stream(
                    InternalConnectionError {
                        code: Code::QPACK_DECOMPRESSION_FAILED,
                        message: "Failed to decode trailers".to_string(),
                    },
                )));
            }
        };

        Poll::Ready(Ok(Some(
            Header::try_from(fields)
                .map_err(|_e| {
                    self.stop_sending(Code::H3_MESSAGE_ERROR);
                    StreamError::StreamError {
                        code: Code::H3_MESSAGE_ERROR,
                        reason: "malformed request".to_string(),
                    }
                })?
                .into_fields()
                .map_err(|_e| {
                    self.stop_sending(Code::H3_MESSAGE_ERROR);
                    StreamError::StreamError {
                        code: Code::H3_MESSAGE_ERROR,
                        reason: "malformed trailers".to_string(),
                    }
                })?,
        )))
    }

    #[allow(missing_docs)]
    #[cfg_attr(feature = "tracing", instrument(skip_all, level = "trace"))]
    pub fn stop_sending(&mut self, err_code: Code) {
        self.stream.stop_sending(err_code);
    }
}

impl<S, B> RequestStream<S, B>
where
    S: quic::SendStream<B>,
    B: Buf,
{
    /// Send some data on the response body.
    #[cfg_attr(feature = "tracing", instrument(skip_all, level = "trace"))]
    pub async fn send_data(&mut self, buf: B) -> Result<(), StreamError> {
        let frame = Frame::Data(buf);

        stream::write(&mut self.stream, frame)
            .await
            .map_err(|e| self.handle_quic_stream_error(e))?;
        Ok(())
    }

    /// Send a set of trailers to end the request.
    #[cfg_attr(feature = "tracing", instrument(skip_all, level = "trace"))]
    pub async fn send_trailers(&mut self, trailers: HeaderMap) -> Result<(), StreamError> {
        //= https://www.rfc-editor.org/rfc/rfc9114#section-4.2
        //= type=TODO
        //# Characters in field names MUST be
        //# converted to lowercase prior to their encoding.
        let mut block = BytesMut::with_capacity(256);
        let mut encoder_out = BytesMut::new();
        let stream_id = self.stream.send_id_u64();
        let encoded = {
            let mut encoder = self
                .conn_state
                .qpack_encoder
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            encoder.encode(
                stream_id,
                &mut block,
                &mut encoder_out,
                Header::trailer(trailers),
            )
        };
        let mem_size = match encoded {
            Ok((_, mem_size)) => mem_size,
            Err(_e) => {
                return Err(
                    self.handle_connection_error_on_stream(InternalConnectionError {
                        code: Code::H3_INTERNAL_ERROR,
                        message: "Failed to encode trailers".to_string(),
                    }),
                );
            }
        };
        self.conn_state.push_qpack_encoder_out(&encoder_out);

        let max_mem_size = self.settings().max_field_section_size;

        //= https://www.rfc-editor.org/rfc/rfc9114#section-4.2.2
        //# An implementation that
        //# has received this parameter SHOULD NOT send an HTTP message header
        //# that exceeds the indicated size, as the peer will likely refuse to
        //# process it.
        //= https://www.rfc-editor.org/rfc/rfc9114#section-7.2.4.2
        //# An HTTP implementation MUST NOT send frames or requests that would be
        //# invalid based on its current understanding of the peer's settings.

        if mem_size > max_mem_size {
            return Err(StreamError::HeaderTooBig {
                actual_size: mem_size,
                max_size: max_mem_size,
            });
        }

        stream::write(&mut self.stream, Frame::Headers(block.freeze()))
            .await
            .map_err(|e| self.handle_quic_stream_error(e))?;

        Ok(())
    }

    /// Stops a stream with an error code
    #[cfg_attr(feature = "tracing", instrument(skip_all, level = "trace"))]
    pub fn stop_stream(&mut self, code: Code) {
        self.stream.reset(code.into());
    }

    #[allow(missing_docs)]
    #[cfg_attr(feature = "tracing", instrument(skip_all, level = "trace"))]
    pub async fn finish(&mut self) -> Result<(), StreamError> {
        if self.send_grease_frame {
            // send a grease frame once per Connection
            //= https://www.rfc-editor.org/rfc/rfc9114#section-7.2.8
            //= type=implication
            //# Frame types of the format 0x1f * N + 0x21 for non-negative integer
            //# values of N are reserved to exercise the requirement that unknown
            //# types be ignored (Section 9).  These frames have no semantics, and
            //# they MAY be sent on any stream where frames are allowed to be sent.
            stream::write(&mut self.stream, Frame::Grease)
                .await
                .map_err(|e| self.handle_quic_stream_error(e))?;
            self.send_grease_frame = false;
        }

        future::poll_fn(|cx| self.stream.poll_finish(cx))
            .await
            .map_err(|e| self.handle_quic_stream_error(e))
    }
}

impl<S, B> RequestStream<S, B>
where
    S: quic::BidiStream<B>,
    B: Buf,
{
    #[cfg_attr(feature = "tracing", instrument(skip_all, level = "trace"))]
    pub(crate) fn split(
        self,
    ) -> (
        RequestStream<S::SendStream, B>,
        RequestStream<S::RecvStream, B>,
    ) {
        let (send, recv) = self.stream.split();

        (
            RequestStream {
                stream: send,
                trailers: None,
                conn_state: self.conn_state.clone(),
                max_field_section_size: 0,
                send_grease_frame: self.send_grease_frame,
            },
            RequestStream {
                stream: recv,
                trailers: self.trailers,
                conn_state: self.conn_state,
                max_field_section_size: self.max_field_section_size,
                send_grease_frame: self.send_grease_frame,
            },
        )
    }
}

#[cfg(test)]
mod mock_tests {
    use std::{
        collections::VecDeque,
        sync::{Arc, Mutex},
        task::{Context, Poll, Waker},
    };

    use bytes::Bytes;

    use super::*;
    use crate::{
        config::Config,
        proto::coding::Encode,
        quic::{
            BidiStream, ConnectionErrorIncoming, Is0rtt, OpenStreams, StreamErrorIncoming, StreamId,
        },
        shared_state::SharedState,
        stream::WriteBuf,
    };

    type SentFrames = Arc<Mutex<Vec<(u64, Vec<u8>)>>>;

    #[derive(Clone, Default)]
    struct Sent(SentFrames);

    struct MockSend {
        id: u64,
        sent: Sent,
        fail: bool,
    }

    impl SendStream<Bytes> for MockSend {
        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
            Poll::Ready(Ok(()))
        }

        fn send_data<T: Into<WriteBuf<Bytes>>>(
            &mut self,
            data: T,
        ) -> Result<(), StreamErrorIncoming> {
            if self.fail {
                return Err(StreamErrorIncoming::StreamTerminated { error_code: 9 });
            }
            let mut data = data.into();
            let mut bytes = Vec::new();
            while data.has_remaining() {
                let chunk = data.chunk().to_vec();
                bytes.extend_from_slice(&chunk);
                data.advance(chunk.len());
            }
            self.sent.0.lock().expect("sent").push((self.id, bytes));
            Ok(())
        }

        fn poll_finish(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
            Poll::Ready(Ok(()))
        }

        fn reset(&mut self, _reset_code: u64) {}

        fn send_id(&self) -> StreamId {
            StreamId::from(VarInt::from(self.id as u32))
        }
    }

    struct MockRecv {
        id: u64,
        chunks: VecDeque<Result<Option<Bytes>, StreamErrorIncoming>>,
    }

    impl RecvStream for MockRecv {
        type Buf = Bytes;

        fn poll_data(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<Option<Self::Buf>, StreamErrorIncoming>> {
            Poll::Ready(self.chunks.pop_front().unwrap_or(Ok(None)))
        }

        fn stop_sending(&mut self, _error_code: u64) {}

        fn recv_id(&self) -> StreamId {
            StreamId::from(VarInt::from(self.id as u32))
        }
    }

    impl Is0rtt for MockRecv {
        fn is_0rtt(&self) -> bool {
            false
        }
    }

    struct MockBidi {
        send: MockSend,
        recv: MockRecv,
    }

    impl SendStream<Bytes> for MockBidi {
        fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
            self.send.poll_ready(cx)
        }
        fn send_data<T: Into<WriteBuf<Bytes>>>(
            &mut self,
            data: T,
        ) -> Result<(), StreamErrorIncoming> {
            self.send.send_data(data)
        }
        fn poll_finish(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
            self.send.poll_finish(cx)
        }
        fn reset(&mut self, reset_code: u64) {
            self.send.reset(reset_code)
        }
        fn send_id(&self) -> StreamId {
            self.send.send_id()
        }
    }

    impl RecvStream for MockBidi {
        type Buf = Bytes;
        fn poll_data(
            &mut self,
            cx: &mut Context<'_>,
        ) -> Poll<Result<Option<Self::Buf>, StreamErrorIncoming>> {
            self.recv.poll_data(cx)
        }
        fn stop_sending(&mut self, error_code: u64) {
            self.recv.stop_sending(error_code)
        }
        fn recv_id(&self) -> StreamId {
            self.recv.recv_id()
        }
    }

    impl BidiStream<Bytes> for MockBidi {
        type SendStream = MockSend;
        type RecvStream = MockRecv;
        fn split(self) -> (Self::SendStream, Self::RecvStream) {
            (self.send, self.recv)
        }
    }

    type OpenQueue = Arc<Mutex<VecDeque<Result<u64, StreamErrorIncoming>>>>;

    #[derive(Clone)]
    struct MockOpener {
        open_send: OpenQueue,
        open_bidi: OpenQueue,
        sent: Sent,
        closed: SentFrames,
    }

    impl MockOpener {
        fn new() -> Self {
            Self {
                open_send: Arc::new(Mutex::new(VecDeque::new())),
                open_bidi: Arc::new(Mutex::new(VecDeque::new())),
                sent: Sent::default(),
                closed: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl OpenStreams<Bytes> for MockOpener {
        type SendStream = MockSend;
        type BidiStream = MockBidi;

        fn poll_open_bidi(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<Self::BidiStream, StreamErrorIncoming>> {
            let next = self.open_bidi.lock().expect("open bidi").pop_front();
            match next {
                Some(Ok(id)) => Poll::Ready(Ok(MockBidi {
                    send: MockSend {
                        id,
                        sent: self.sent.clone(),
                        fail: false,
                    },
                    recv: MockRecv {
                        id,
                        chunks: VecDeque::new(),
                    },
                })),
                Some(Err(error)) => Poll::Ready(Err(error)),
                None => Poll::Pending,
            }
        }

        fn poll_open_send(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<Self::SendStream, StreamErrorIncoming>> {
            let next = self.open_send.lock().expect("open send").pop_front();
            match next {
                Some(Ok(id)) => Poll::Ready(Ok(MockSend {
                    id,
                    sent: self.sent.clone(),
                    fail: false,
                })),
                Some(Err(error)) => Poll::Ready(Err(error)),
                None => Poll::Pending,
            }
        }

        fn close(&mut self, code: crate::error::Code, reason: &[u8]) {
            self.closed
                .lock()
                .expect("closed")
                .push((code.value(), reason.to_vec()));
        }
    }

    struct MockConn {
        opener: MockOpener,
        accept_recv: Arc<Mutex<VecDeque<Result<Bytes, ConnectionErrorIncoming>>>>,
        accept_bidi: Arc<Mutex<VecDeque<Result<u64, ConnectionErrorIncoming>>>>,
    }

    impl MockConn {
        fn new(send_ids: &[u64]) -> Self {
            let opener = MockOpener::new();
            for id in send_ids {
                opener.open_send.lock().expect("open").push_back(Ok(*id));
            }
            Self {
                opener,
                accept_recv: Arc::new(Mutex::new(VecDeque::new())),
                accept_bidi: Arc::new(Mutex::new(VecDeque::new())),
            }
        }

        fn queue_uni(&self, bytes: &'static [u8]) {
            self.accept_recv
                .lock()
                .expect("accept")
                .push_back(Ok(Bytes::from_static(bytes)));
        }
    }

    impl OpenStreams<Bytes> for MockConn {
        type SendStream = MockSend;
        type BidiStream = MockBidi;

        fn poll_open_bidi(
            &mut self,
            cx: &mut Context<'_>,
        ) -> Poll<Result<Self::BidiStream, StreamErrorIncoming>> {
            self.opener.poll_open_bidi(cx)
        }

        fn poll_open_send(
            &mut self,
            cx: &mut Context<'_>,
        ) -> Poll<Result<Self::SendStream, StreamErrorIncoming>> {
            self.opener.poll_open_send(cx)
        }

        fn close(&mut self, code: crate::error::Code, reason: &[u8]) {
            self.opener.close(code, reason)
        }
    }

    impl super::quic::Connection<Bytes> for MockConn {
        type RecvStream = MockRecv;
        type OpenStreams = MockOpener;

        fn poll_accept_recv(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<Self::RecvStream, ConnectionErrorIncoming>> {
            match self.accept_recv.lock().expect("accept").pop_front() {
                Some(Ok(bytes)) if bytes.is_empty() => Poll::Ready(Ok(MockRecv {
                    id: 9,
                    chunks: VecDeque::from([Ok(None)]),
                })),
                Some(Ok(bytes)) => Poll::Ready(Ok(MockRecv {
                    id: 9,
                    chunks: VecDeque::from([Ok(Some(bytes)), Ok(None)]),
                })),
                Some(Err(error)) => Poll::Ready(Err(error)),
                None => Poll::Pending,
            }
        }

        fn poll_accept_bidi(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<Self::BidiStream, ConnectionErrorIncoming>> {
            match self.accept_bidi.lock().expect("accept bidi").pop_front() {
                Some(Ok(id)) => Poll::Ready(Ok(MockBidi {
                    send: MockSend {
                        id,
                        sent: self.opener.sent.clone(),
                        fail: false,
                    },
                    recv: MockRecv {
                        id,
                        chunks: VecDeque::new(),
                    },
                })),
                Some(Err(error)) => Poll::Ready(Err(error)),
                None => Poll::Pending,
            }
        }

        fn opener(&self) -> Self::OpenStreams {
            self.opener.clone()
        }
    }

    async fn make_conn(conn: MockConn) -> ConnectionInner<MockConn, Bytes> {
        ConnectionInner::new(conn, Arc::new(SharedState::default()), Config::default())
            .await
            .expect("connection")
    }

    fn ctx() -> Context<'static> {
        Context::from_waker(Waker::noop())
    }

    #[tokio::test]
    async fn accept_recv_classifies_streams_and_duplicates() {
        let conn = MockConn::new(&[1, 2, 3]);
        conn.queue_uni(&[0x00]);
        conn.queue_uni(&[0x02]);
        conn.queue_uni(&[0x03]);
        conn.queue_uni(&[0x21]);
        let mut inner = make_conn(conn).await;
        let mut cx = ctx();
        inner.poll_accept_recv(&mut cx).expect("accept");
        assert!(inner.control_recv.is_some());
        assert!(matches!(
            inner.qpack_streams.encoder_recv,
            Some(AcceptedRecvStream::Encoder(_))
        ));
        assert!(matches!(
            inner.qpack_streams.decoder_recv,
            Some(AcceptedRecvStream::Decoder(_))
        ));

        // A duplicate control stream is a connection error.
        inner.conn.queue_uni(&[0x00]);
        assert!(inner.poll_accept_recv(&mut cx).is_err());

        // PUSH without MAX_PUSH_ID is H3_ID_ERROR.
        let conn = MockConn::new(&[1, 2, 3]);
        conn.queue_uni(&[0x01, 0x05]);
        let mut inner = make_conn(conn).await;
        assert!(inner.poll_accept_recv(&mut cx).is_err());

        // A stream that ends before its type is ignored.
        let conn = MockConn::new(&[1, 2, 3]);
        conn.accept_recv
            .lock()
            .expect("accept")
            .push_back(Ok(Bytes::new()));
        let mut inner = make_conn(conn).await;
        inner.poll_accept_recv(&mut cx).expect("ignored");

        // A transport error is propagated.
        let conn = MockConn::new(&[1, 2, 3]);
        conn.accept_recv
            .lock()
            .expect("accept")
            .push_back(Err(ConnectionErrorIncoming::Timeout));
        let mut inner = make_conn(conn).await;
        assert!(inner.poll_accept_recv(&mut cx).is_err());
    }

    #[tokio::test]
    async fn shutdown_and_control_frames() {
        let conn = MockConn::new(&[1, 2, 3]);
        let mut inner = make_conn(conn).await;
        let sent = inner.conn.opener.sent.clone();
        inner.send_control_stream_headers().await.expect("settings");
        assert!(!sent.0.lock().expect("sent").is_empty());

        // Queue a SETTINGS frame on the control stream.
        let mut payload = Vec::new();
        Frame::<Bytes>::Settings(crate::proto::frame::Settings::default()).encode(&mut payload);
        // Build a control stream from scratch: type 0x00 then the frame.
        let mut bytes = vec![0x00];
        bytes.extend_from_slice(&payload);
        let conn = MockConn::new(&[1, 2, 3]);
        conn.queue_uni(Box::leak(bytes.into_boxed_slice()));
        let mut inner2 = make_conn(conn).await;
        let mut cx = ctx();
        inner2.poll_accept_recv(&mut cx).expect("control");
        let _ = inner2.poll_control(&mut cx);

        let _ = inner.shutdown(&mut None, VarInt::from(1u32)).await;
    }
    fn mock_bidi(id: u64, chunks: Vec<Result<Option<Bytes>, StreamErrorIncoming>>) -> MockBidi {
        MockBidi {
            send: MockSend {
                id,
                sent: Sent::default(),
                fail: false,
            },
            recv: MockRecv {
                id,
                chunks: chunks.into_iter().collect(),
            },
        }
    }

    #[tokio::test]
    async fn request_stream_sends_data_and_trailers() {
        let shared = Arc::new(SharedState::default());
        {
            let mut encoder = shared.qpack_encoder.lock().expect("encoder");
            encoder.set_max_size(4096).expect("size");
            encoder.set_max_blocked(100).expect("blocked");
        }
        let bidi = mock_bidi(1, Vec::new());
        let sent = bidi.send.sent.clone();
        let fs = FrameStream::<_, Bytes>::new(BufRecvStream::new(bidi));
        let mut stream = RequestStream::new(fs, 1024, shared.clone(), false);

        stream
            .send_data(Bytes::from_static(b"hi"))
            .await
            .expect("data");
        {
            let frames = sent.0.lock().expect("sent");
            let captured = frames.first().expect("frame");
            assert_eq!(captured.1, b"\x00\x02hi");
        }

        let mut trailers = HeaderMap::new();
        trailers.insert("x-trailer", http::HeaderValue::from_static("1"));
        stream.send_trailers(trailers).await.expect("trailers");
        assert!(!shared.qpack_encoder_out.lock().expect("qpack").is_empty());

        stream.finish().await.expect("finish");
    }

    #[tokio::test]
    async fn request_stream_reads_body_frames() {
        let shared = Arc::new(SharedState::default());
        let bidi = mock_bidi(
            1,
            vec![Ok(Some(Bytes::from_static(b"\x00\x02hi"))), Ok(None)],
        );
        let fs = FrameStream::<_, Bytes>::new(BufRecvStream::new(bidi));
        let mut stream = RequestStream::new(fs, 1024, shared, false);
        let mut cx = ctx();
        let frame = stream.poll_recv_data(&mut cx);
        let Poll::Ready(Ok(Some(mut data))) = frame else {
            panic!("expected data frame");
        };
        assert_eq!(data.copy_to_bytes(2), Bytes::from_static(b"hi"));
        assert!(matches!(
            stream.poll_recv_data(&mut cx),
            Poll::Ready(Ok(None))
        ));
    }

    #[tokio::test]
    async fn poll_qpack_flushes_acks_and_instructions() {
        let conn = MockConn::new(&[1, 2, 3]);
        let mut inner = make_conn(conn).await;
        let sent = inner.conn.opener.sent.clone();

        inner.shared.push_qpack_acks(b"ack");
        inner.shared.push_qpack_encoder_out(b"inst");
        inner.qpack_streams.decoder_send = Some(MockSend {
            id: 10,
            sent: sent.clone(),
            fail: false,
        });
        inner.qpack_streams.encoder_send = Some(MockSend {
            id: 11,
            sent: sent.clone(),
            fail: false,
        });
        let mut cx = ctx();
        inner.poll_qpack(&mut cx).expect("qpack");
        let frames = sent.0.lock().expect("sent");
        assert!(
            frames
                .iter()
                .any(|(id, bytes)| *id == 10 && bytes == b"ack")
        );
        assert!(
            frames
                .iter()
                .any(|(id, bytes)| *id == 11 && bytes == b"inst")
        );
    }

    #[tokio::test]
    async fn poll_qpack_applies_encoder_and_decoder_instructions() {
        let conn = MockConn::new(&[1, 2, 3]);
        let mut inner = make_conn(conn).await;
        let mut encoder = qpack::Encoder::default();
        encoder.set_max_size(4096).expect("size");
        encoder.set_max_blocked(100).expect("blocked");
        let mut block = BytesMut::new();
        let mut enc_buf = BytesMut::new();
        encoder
            .encode(
                2,
                &mut block,
                &mut enc_buf,
                [qpack::HeaderField::new("x-dyn", "value")],
            )
            .expect("encode");
        assert!(
            !enc_buf.is_empty(),
            "encoder instructions must not be empty"
        );
        assert!(!block.is_empty(), "header block must not be empty");
        inner.qpack_streams.encoder_recv =
            Some(AcceptedRecvStream::Encoder(BufRecvStream::new(MockRecv {
                id: 12,
                chunks: VecDeque::from([Ok(Some(enc_buf.freeze())), Ok(None)]),
            })));
        // A Stream Cancellation instruction for an untracked stream is
        // accepted (the encoder ignores the untrack failure).
        inner.qpack_streams.decoder_recv =
            Some(AcceptedRecvStream::Decoder(BufRecvStream::new(MockRecv {
                id: 13,
                chunks: VecDeque::from([Ok(Some(Bytes::from_static(b"\x41"))), Ok(None)]),
            })));
        let mut cx = ctx();
        inner.poll_qpack(&mut cx).expect("qpack");
    }

    fn control_stream_bytes(frames: &[Frame<Bytes>]) -> &'static [u8] {
        let mut bytes = vec![0x00];
        for frame in frames {
            frame.encode(&mut bytes);
        }
        Box::leak(bytes.into_boxed_slice())
    }

    #[tokio::test]
    async fn control_stream_requires_settings_first() {
        let conn = MockConn::new(&[1, 2, 3, 4, 5, 6]);
        conn.queue_uni(control_stream_bytes(&[Frame::Data(Bytes::from_static(
            b"x",
        ))]));
        let mut inner = make_conn(conn).await;
        let mut cx = ctx();
        inner.poll_accept_recv(&mut cx).expect("control");
        let poll = inner.poll_control(&mut cx);
        match poll {
            Poll::Ready(Err(error)) => {
                assert!(
                    format!("{error:?}").contains("H3_MISSING_SETTINGS"),
                    "{error:?}"
                );
            }
            other => panic!("expected missing settings, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn control_stream_rejects_second_settings() {
        let conn = MockConn::new(&[1, 2, 3, 4, 5, 6]);
        conn.queue_uni(control_stream_bytes(&[
            Frame::Settings(frame::Settings::default()),
            Frame::Settings(frame::Settings::default()),
        ]));
        let mut inner = make_conn(conn).await;
        let mut cx = ctx();
        inner.poll_accept_recv(&mut cx).expect("control");
        assert!(matches!(
            inner.poll_control(&mut cx),
            Poll::Ready(Ok(Frame::Settings(_)))
        ));
        match inner.poll_control(&mut cx) {
            Poll::Ready(Err(error)) => {
                assert!(
                    format!("{error:?}").contains("H3_FRAME_UNEXPECTED"),
                    "{error:?}"
                );
            }
            other => panic!("expected frame unexpected, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn control_stream_accepts_goaway_and_rejects_data_after_settings() {
        let conn = MockConn::new(&[1, 2, 3, 4, 5, 6]);
        conn.queue_uni(control_stream_bytes(&[
            Frame::Settings(frame::Settings::default()),
            Frame::Goaway(VarInt::from(1u32)),
        ]));
        let mut inner = make_conn(conn).await;
        let mut cx = ctx();
        inner.poll_accept_recv(&mut cx).expect("control");
        match inner.poll_control(&mut cx) {
            Poll::Ready(Ok(Frame::Settings(_))) => {}
            other => panic!("expected settings, got {other:?}"),
        }
        match inner.poll_control(&mut cx) {
            Poll::Ready(Ok(Frame::Goaway(id))) => assert_eq!(id, VarInt::from(1u32)),
            other => panic!("expected goaway, got {other:?}"),
        }

        let conn = MockConn::new(&[1, 2, 3, 4, 5, 6]);
        conn.queue_uni(control_stream_bytes(&[
            Frame::Settings(frame::Settings::default()),
            Frame::Data(Bytes::from_static(b"x")),
        ]));
        let mut inner = make_conn(conn).await;
        inner.poll_accept_recv(&mut cx).expect("control");
        assert!(matches!(
            inner.poll_control(&mut cx),
            Poll::Ready(Ok(Frame::Settings(_)))
        ));
        match inner.poll_control(&mut cx) {
            Poll::Ready(Err(error)) => {
                assert!(
                    format!("{error:?}").contains("H3_FRAME_UNEXPECTED"),
                    "{error:?}"
                );
            }
            other => panic!("expected frame unexpected, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn control_stream_eof_and_reset_are_critical_stream_errors() {
        let conn = MockConn::new(&[1, 2, 3, 4, 5, 6]);
        conn.queue_uni(&[0x00]);
        let mut inner = make_conn(conn).await;
        let mut cx = ctx();
        inner.poll_accept_recv(&mut cx).expect("control");
        match inner.poll_control(&mut cx) {
            Poll::Ready(Err(error)) => {
                assert!(
                    format!("{error:?}").contains("H3_CLOSED_CRITICAL_STREAM"),
                    "{error:?}"
                );
            }
            other => panic!("expected closed critical stream, got {other:?}"),
        }

        let conn = MockConn::new(&[1, 2, 3, 4, 5, 6]);
        conn.queue_uni(&[0x00]);
        let mut inner = make_conn(conn).await;
        inner.poll_accept_recv(&mut cx).expect("control");
        inner.control_recv = Some(FrameStream::<_, Bytes>::new(BufRecvStream::new(MockRecv {
            id: 9,
            chunks: VecDeque::from([
                Err(StreamErrorIncoming::StreamTerminated { error_code: 7u64 }),
                Ok(None),
            ]),
        })));
        match inner.poll_control(&mut cx) {
            Poll::Ready(Err(error)) => {
                assert!(
                    format!("{error:?}").contains("H3_CLOSED_CRITICAL_STREAM"),
                    "{error:?}"
                );
            }
            other => panic!("expected closed critical stream, got {other:?}"),
        }

        let conn = MockConn::new(&[1, 2, 3, 4, 5, 6]);
        conn.queue_uni(&[0x00]);
        let mut inner = make_conn(conn).await;
        inner.poll_accept_recv(&mut cx).expect("control");
        inner.control_recv = Some(FrameStream::<_, Bytes>::new(BufRecvStream::new(MockRecv {
            id: 9,
            chunks: VecDeque::from([
                Err(StreamErrorIncoming::Unknown(Box::new(
                    std::io::Error::other("boom"),
                ))),
                Ok(None),
            ]),
        })));
        match inner.poll_control(&mut cx) {
            Poll::Ready(Err(error)) => {
                assert!(
                    format!("{error:?}").contains("H3_CLOSED_CRITICAL_STREAM"),
                    "{error:?}"
                );
            }
            other => panic!("expected closed critical stream, got {other:?}"),
        }

        let conn = MockConn::new(&[1, 2, 3, 4, 5, 6]);
        conn.queue_uni(&[0x00]);
        let mut inner = make_conn(conn).await;
        inner.poll_accept_recv(&mut cx).expect("control");
        inner.control_recv = Some(FrameStream::<_, Bytes>::new(BufRecvStream::new(MockRecv {
            id: 9,
            chunks: VecDeque::from([
                Err(StreamErrorIncoming::ConnectionErrorIncoming {
                    connection_error: ConnectionErrorIncoming::Timeout,
                }),
                Ok(None),
            ]),
        })));
        assert!(matches!(inner.poll_control(&mut cx), Poll::Ready(Err(_))));
    }

    #[tokio::test]
    async fn process_goaway_requires_monotonic_ids() {
        let mut inner = make_conn(MockConn::new(&[1, 2, 3, 4, 5, 6])).await;
        let mut closing: Option<VarInt> = None;
        inner
            .process_goaway(&mut closing, VarInt::from(10u32))
            .expect("first");
        assert_eq!(closing, Some(VarInt::from(10u32)));
        inner
            .process_goaway(&mut closing, VarInt::from(5u32))
            .expect("lower");
        assert_eq!(closing, Some(VarInt::from(5u32)));
        match inner.process_goaway(&mut closing, VarInt::from(9u32)) {
            Err(error) => assert!(format!("{error:?}").contains("H3_ID_ERROR"), "{error:?}"),
            Ok(()) => panic!("larger id must fail"),
        }
    }

    #[tokio::test]
    async fn poll_accept_bi_returns_streams_and_errors() {
        let conn = MockConn::new(&[1, 2, 3, 4, 5, 6]);
        conn.accept_bidi.lock().expect("accept").push_back(Ok(5));
        let mut inner = make_conn(conn).await;
        let mut cx = ctx();
        match inner.poll_accept_bi(&mut cx) {
            Poll::Ready(Ok(stream)) => assert_eq!(stream.send_id().into_inner(), 5),
            _ => panic!("expected bidi stream"),
        }
        assert!(matches!(inner.poll_accept_bi(&mut cx), Poll::Pending));

        let conn = MockConn::new(&[1, 2, 3, 4, 5, 6]);
        conn.accept_bidi
            .lock()
            .expect("accept")
            .push_back(Err(ConnectionErrorIncoming::Timeout));
        let mut inner = make_conn(conn).await;
        assert!(matches!(inner.poll_accept_bi(&mut cx), Poll::Ready(Err(_))));
    }

    #[tokio::test]
    async fn shutdown_only_sends_decreasing_goaway_ids() {
        let conn = MockConn::new(&[1, 2, 3, 4, 5, 6]);
        let mut inner = make_conn(conn).await;
        let sent = inner.conn.opener.sent.clone();
        let mut closing: Option<VarInt> = None;

        inner
            .shutdown(&mut closing, VarInt::from(10u32))
            .await
            .expect("first");
        assert_eq!(closing, Some(VarInt::from(10u32)));
        let after_first = sent.0.lock().expect("sent").len();
        assert!(after_first > 0);

        inner
            .shutdown(&mut closing, VarInt::from(20u32))
            .await
            .expect("larger is a no-op");
        assert_eq!(sent.0.lock().expect("sent").len(), after_first);

        inner
            .shutdown(&mut closing, VarInt::from(5u32))
            .await
            .expect("lower");
        assert_eq!(closing, Some(VarInt::from(5u32)));
        assert!(sent.0.lock().expect("sent").len() > after_first);
    }

    fn failing_send(id: u64) -> MockSend {
        MockSend {
            id,
            sent: Sent::default(),
            fail: true,
        }
    }

    fn recv_stream(id: u64, chunks: Vec<Result<Option<Bytes>, StreamErrorIncoming>>) -> MockRecv {
        MockRecv {
            id,
            chunks: chunks.into_iter().collect(),
        }
    }

    #[tokio::test]
    async fn poll_qpack_reports_write_errors() {
        let mut inner = make_conn(MockConn::new(&[1, 2, 3])).await;
        let mut cx = ctx();

        inner.shared.push_qpack_acks(b"ack");
        inner.qpack_streams.decoder_send = Some(failing_send(30));
        let error = inner.poll_qpack(&mut cx).expect_err("decoder write error");
        assert!(
            format!("{error:?}").contains("H3_INTERNAL_ERROR"),
            "{error:?}"
        );

        inner.shared.push_qpack_encoder_out(b"out");
        inner.qpack_streams.encoder_send = Some(failing_send(31));
        let error = inner.poll_qpack(&mut cx).expect_err("encoder write error");
        assert!(
            format!("{error:?}").contains("H3_INTERNAL_ERROR"),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn poll_qpack_rejects_oversized_instruction_buffers() {
        let mut cx = ctx();

        let mut inner = make_conn(MockConn::new(&[1, 2, 3])).await;
        inner.qpack_encoder_buf = BytesMut::zeroed(MAX_QPACK_INSTRUCTION_BUFFER + 1);
        inner.qpack_streams.encoder_recv = Some(AcceptedRecvStream::Encoder(BufRecvStream::new(
            recv_stream(40, vec![Ok(Some(Bytes::from_static(b"x"))), Ok(None)]),
        )));
        let error = inner
            .poll_qpack(&mut cx)
            .expect_err("oversized encoder instructions");
        assert!(
            format!("{error:?}").contains("QPACK_DECOMPRESSION_FAILED"),
            "{error:?}"
        );

        let mut inner = make_conn(MockConn::new(&[1, 2, 3])).await;
        inner.qpack_decoder_buf = BytesMut::zeroed(MAX_QPACK_INSTRUCTION_BUFFER + 1);
        inner.qpack_streams.decoder_recv = Some(AcceptedRecvStream::Decoder(BufRecvStream::new(
            recv_stream(41, vec![Ok(Some(Bytes::from_static(b"x"))), Ok(None)]),
        )));
        let error = inner
            .poll_qpack(&mut cx)
            .expect_err("oversized decoder instructions");
        assert!(
            format!("{error:?}").contains("QPACK_DECOMPRESSION_FAILED"),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn poll_qpack_closes_on_encoder_and_decoder_stream_end() {
        let mut cx = ctx();

        let mut inner = make_conn(MockConn::new(&[1, 2, 3])).await;
        inner.qpack_streams.encoder_recv = Some(AcceptedRecvStream::Encoder(BufRecvStream::new(
            recv_stream(20, vec![Ok(None)]),
        )));
        let error = inner.poll_qpack(&mut cx).expect_err("encoder eof");
        assert!(
            format!("{error:?}").contains("H3_CLOSED_CRITICAL_STREAM"),
            "{error:?}"
        );

        let mut inner = make_conn(MockConn::new(&[1, 2, 3])).await;
        inner.qpack_streams.encoder_recv = Some(AcceptedRecvStream::Encoder(BufRecvStream::new(
            recv_stream(
                21,
                vec![Err(StreamErrorIncoming::StreamTerminated { error_code: 3 })],
            ),
        )));
        assert!(inner.poll_qpack(&mut cx).is_err());

        let mut inner = make_conn(MockConn::new(&[1, 2, 3])).await;
        inner.qpack_streams.decoder_recv = Some(AcceptedRecvStream::Decoder(BufRecvStream::new(
            recv_stream(22, vec![Ok(None)]),
        )));
        let error = inner.poll_qpack(&mut cx).expect_err("decoder eof");
        assert!(
            format!("{error:?}").contains("H3_CLOSED_CRITICAL_STREAM"),
            "{error:?}"
        );

        let mut inner = make_conn(MockConn::new(&[1, 2, 3])).await;
        inner.qpack_streams.decoder_recv = Some(AcceptedRecvStream::Decoder(BufRecvStream::new(
            recv_stream(
                23,
                vec![Err(StreamErrorIncoming::StreamTerminated { error_code: 4 })],
            ),
        )));
        assert!(inner.poll_qpack(&mut cx).is_err());
    }

    #[tokio::test]
    async fn request_stream_rejects_unexpected_frames() {
        let mut bytes = Vec::new();
        Frame::<Bytes>::Settings(frame::Settings::default()).encode(&mut bytes);
        let shared = Arc::new(SharedState::default());
        let bidi = mock_bidi(1, vec![Ok(Some(Bytes::from(bytes.clone()))), Ok(None)]);
        let fs = FrameStream::<_, Bytes>::new(BufRecvStream::new(bidi));
        let mut stream = RequestStream::new(fs, 1024, shared.clone(), false);
        let mut cx = ctx();
        assert!(matches!(
            stream.poll_recv_data(&mut cx),
            Poll::Ready(Err(_))
        ));

        let bidi = mock_bidi(2, vec![Ok(Some(Bytes::from(bytes))), Ok(None)]);
        let fs = FrameStream::<_, Bytes>::new(BufRecvStream::new(bidi));
        let mut stream = RequestStream::new(fs, 1024, shared, false);
        assert!(matches!(
            stream.poll_recv_trailers(&mut cx),
            Poll::Ready(Err(_))
        ));

        let shared = Arc::new(SharedState::default());
        let bidi = mock_bidi(3, vec![Ok(None)]);
        let fs = FrameStream::<_, Bytes>::new(BufRecvStream::new(bidi));
        let mut stream = RequestStream::new(fs, 1024, shared, false);
        assert!(matches!(
            stream.poll_recv_trailers(&mut cx),
            Poll::Ready(Ok(None))
        ));
    }

    #[tokio::test]
    async fn trailers_blocked_on_qpack_fail_when_connection_errors() {
        let mut encoder = qpack::Encoder::default();
        encoder.set_max_size(4096).expect("size");
        encoder.set_max_blocked(100).expect("blocked");
        let mut block = BytesMut::new();
        let mut instructions = BytesMut::new();
        encoder
            .encode(
                1,
                &mut block,
                &mut instructions,
                [qpack::HeaderField::new("x-trailer", "1")],
            )
            .expect("encode");
        assert!(
            !instructions.is_empty(),
            "this block must depend on an encoder instruction the peer never sends"
        );

        let mut bytes = Vec::new();
        Frame::<Bytes>::headers(block.freeze()).encode_with_payload(&mut bytes);

        let shared = Arc::new(SharedState::default());
        {
            let mut decoder = shared.qpack_decoder.lock().expect("decoder");
            decoder.set_max_size(4096).expect("size");
            decoder.set_max_blocked(100).expect("blocked");
        }
        let bidi = mock_bidi(1, vec![Ok(Some(Bytes::from(bytes))), Ok(None)]);
        let fs = FrameStream::<_, Bytes>::new(BufRecvStream::new(bidi));
        let mut stream = RequestStream::new(fs, 1024, shared.clone(), false);
        let mut cx = ctx();
        let first = stream.poll_recv_trailers(&mut cx);
        assert!(matches!(first, Poll::Pending), "first poll: {first:?}");

        shared.set_conn_error_and_wake(InternalConnectionError::new(
            Code::H3_INTERNAL_ERROR,
            "boom".to_string(),
        ));
        assert!(matches!(
            stream.poll_recv_trailers(&mut cx),
            Poll::Ready(Err(_))
        ));
    }

    #[tokio::test]
    async fn request_stream_decodes_trailers() {
        let mut encoder = qpack::Encoder::default();
        encoder.set_max_size(0).expect("size");
        encoder.set_max_blocked(0).expect("blocked");
        let mut block = BytesMut::new();
        let mut instructions = BytesMut::new();
        encoder
            .encode(
                1,
                &mut block,
                &mut instructions,
                [qpack::HeaderField::new("x-trailer", "1")],
            )
            .expect("encode");
        assert!(
            instructions.is_empty(),
            "literal field needs no instructions"
        );

        let mut bytes = Vec::new();
        Frame::<Bytes>::headers(block.freeze()).encode_with_payload(&mut bytes);

        let shared = Arc::new(SharedState::default());
        let bidi = mock_bidi(1, vec![Ok(Some(Bytes::from(bytes))), Ok(None)]);
        let fs = FrameStream::<_, Bytes>::new(BufRecvStream::new(bidi));
        let mut stream = RequestStream::new(fs, 1024, shared, false);
        let mut cx = ctx();
        match stream.poll_recv_trailers(&mut cx) {
            Poll::Ready(Ok(Some(trailers))) => {
                assert_eq!(
                    trailers.get("x-trailer"),
                    Some(&http::HeaderValue::from_static("1"))
                );
            }
            other => panic!("expected trailers, got {other:?}"),
        }
    }
}
