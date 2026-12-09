//! Request dispatch helpers for HTTP/3.
//!
//! Extracted from [`super::client::drive_request`] to keep the per-request
//! lifecycle readable. Each function handles one phase of the h3 request/
//! response lifecycle:
//!
//! - [`send_request_body`] — polls body frames and sends via `send_data`,
//!   then calls `finish`.
//! - [`handle_response`] — calls `recv_response`; stream cancellation is an
//!   error, never a fabricated response.
//! - [`stream_response_body`] — streams `recv_data` chunks with backpressure
//!   through an [`IncomingBody`] channel.

use std::pin::Pin;

use bytes::{Buf, Bytes};
use http_body::Body;

use super::client::stream_error_to_error;
use crate::client::core::{
    Error,
    body::{DecodedLength, Incoming as IncomingBody},
    error::BoxError,
};

/// Receive the response headers via `recv_response`.
///
/// A stream cancellation (`STOP_SENDING` / `RESET_STREAM`, including
/// `H3_NO_ERROR`) is an error: the server did not send a response. Fabricating
/// a `200 OK` here would make callers accept a cancelled request as a success.
#[expect(clippy::result_large_err)]
pub(crate) async fn handle_response<B>(
    stream: &mut hpx_h3::client::RequestStream<hpx_h3::quinn::BidiStream<Bytes>, Bytes>,
) -> Result<http::Response<()>, (Error, Option<http::Request<B>>)> {
    stream
        .recv_response()
        .await
        .map_err(|error| (stream_error_to_error(error), None::<http::Request<B>>))
}

/// Send the request body via `send_data` in a loop, then call `finish`.
///
/// Polls the body for data frames via [`Body::poll_frame`] and sends each
/// chunk via [`hpx_h3::client::RequestStream::send_data`]. A trailers frame
/// is forwarded with [`hpx_h3::client::RequestStream::send_trailers`]; after
/// trailers the body is considered complete. Finally,
/// [`hpx_h3::client::RequestStream::finish`] half-closes the send direction.
#[expect(clippy::result_large_err)]
pub(crate) async fn send_request_body<B>(
    stream: &mut hpx_h3::client::RequestStream<hpx_h3::quinn::BidiStream<Bytes>, Bytes>,
    body: &mut B,
) -> Result<(), (Error, Option<http::Request<B>>)>
where
    B: Body + Send + Unpin,
    B::Data: Into<Bytes>,
    B::Error: Into<BoxError>,
{
    loop {
        let frame = match std::future::poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)).await {
            Some(Ok(frame)) => frame,
            Some(Err(e)) => {
                return Err((Error::new_body(e.into()), None::<http::Request<B>>));
            }
            None => break,
        };

        match frame.into_data() {
            Ok(data) => stream
                .send_data(data.into())
                .await
                .map_err(|e| (stream_error_to_error(e), None::<http::Request<B>>))?,
            Err(frame) => {
                if let Ok(trailers) = frame.into_trailers() {
                    stream
                        .send_trailers(trailers)
                        .await
                        .map_err(|e| (stream_error_to_error(e), None::<http::Request<B>>))?;
                    break;
                }
            }
        }
    }

    stream
        .finish()
        .await
        .map_err(|e| (stream_error_to_error(e), None::<http::Request<B>>))?;

    Ok(())
}

/// Stream an HTTP/3 response body into an [`IncomingBody`] channel.
///
/// Returns the response as soon as the headers arrive; DATA frames are
/// forwarded with backpressure while the caller polls the body. The canonical
/// `Body` contract is therefore preserved (large downloads, SSE and
/// never-ending streams do not block `send()`).
pub(crate) fn stream_response_body(
    mut stream: hpx_h3::client::RequestStream<hpx_h3::quinn::BidiStream<Bytes>, Bytes>,
    response: http::Response<()>,
) -> http::Response<IncomingBody> {
    let (mut body_tx, body_rx) =
        IncomingBody::new_channel(DecodedLength::CHUNKED, /* wanter = */ true);
    tokio::spawn(async move {
        loop {
            let chunk = match stream.recv_data().await {
                Ok(Some(mut data)) => {
                    let len = data.remaining();
                    data.copy_to_bytes(len)
                }
                Ok(None) => break,
                Err(error) => {
                    body_tx.send_error(Error::new_body(error));
                    return;
                }
            };
            if std::future::poll_fn(|cx| body_tx.poll_ready(cx))
                .await
                .is_err()
            {
                return;
            }
            if body_tx.try_send_data(chunk).is_err() {
                return;
            }
        }
        if let Ok(Some(trailers)) = stream.recv_trailers().await {
            let _ = body_tx.try_send_trailers(trailers);
        }
        drop(body_tx);
    });
    response.map(|()| body_rx)
}
