use std::mem::MaybeUninit;

use bytes::{Bytes, BytesMut};
use http::{
    Method, StatusCode, Uri, Version,
    header::{self, Entry, HeaderMap, HeaderName, HeaderValue},
};
#[cfg(feature = "http1")]
use smallvec::{SmallVec, smallvec};

use crate::{
    client::core::{
        self, Error,
        body::DecodedLength,
        error::Parse,
        ext::ReasonPhrase,
        proto::{
            BodyLength, MessageHead, RequestHead, RequestLine,
            h1::{Encode, Encoder, Http1Transaction, ParseContext, ParseResult, ParsedMessage},
            headers,
        },
    },
    config::RequestConfig,
    header::OrigHeaderMap,
};

/// totally scientific
const AVERAGE_HEADER_SIZE: usize = 30;
pub(crate) const DEFAULT_MAX_HEADERS: usize = 100;

macro_rules! header_name {
    ($bytes:expr) => {{
        {
            match HeaderName::from_bytes($bytes) {
                Ok(name) => name,
                Err(e) => maybe_panic!(e),
            }
        }
    }};
}

macro_rules! header_value {
    ($bytes:expr) => {{
        {
            #[expect(unsafe_code)]
            unsafe {
                HeaderValue::from_maybe_shared_unchecked($bytes)
            }
        }
    }};
}

macro_rules! maybe_panic {
    ($($arg:tt)*) => ({
        let _err = ($($arg)*);
        tracing::error!(
            "HTTP parse failed (Potential protocol violation): {:?}",
            _err
        );
        return Err(Parse::Internal)
    })
}

pub(super) fn parse_headers<T>(
    bytes: &mut BytesMut,
    prev_len: Option<usize>,
    ctx: ParseContext<'_>,
) -> ParseResult<T::Incoming>
where
    T: Http1Transaction,
{
    // If the buffer is empty, don't bother entering the span, it's just noise.
    if bytes.is_empty() {
        return Ok(None);
    }

    let _span = trace_span!("parse_headers");

    if let Some(prev_len) = prev_len
        && !is_complete_fast(bytes, prev_len)
    {
        return Ok(None);
    }

    T::parse(bytes, ctx)
}

/// A fast scan for the end of a message.
/// Used when there was a partial read, to skip full parsing on a
/// a slow connection.
fn is_complete_fast(bytes: &[u8], prev_len: usize) -> bool {
    let start = prev_len.saturating_sub(3);
    let bytes = &bytes[start..];

    for (i, b) in bytes.iter().copied().enumerate() {
        if b == b'\r' {
            if bytes[i + 1..].chunks(3).next() == Some(&b"\n\r\n"[..]) {
                return true;
            }
        } else if b == b'\n' && bytes.get(i + 1) == Some(&b'\n') {
            return true;
        }
    }

    false
}

pub(super) fn encode_headers<T>(
    enc: Encode<'_, T::Outgoing>,
    dst: &mut Vec<u8>,
) -> core::Result<Encoder>
where
    T: Http1Transaction,
{
    let _span = trace_span!("encode_headers");
    T::encode(enc, dst)
}

pub(crate) enum Client {}

impl Http1Transaction for Client {
    type Incoming = StatusCode;
    type Outgoing = RequestLine;
    #[cfg(feature = "tracing")]
    const LOG: &'static str = "{role=client}";

    #[expect(
        clippy::unwrap_used,
        reason = "httparse::Status::Complete guarantees code, reason, and version are Some"
    )]
    fn parse(buf: &mut BytesMut, ctx: ParseContext<'_>) -> ParseResult<StatusCode> {
        debug_assert!(!buf.is_empty(), "parse called with empty buf");

        // Ceiling for the automatic header-budget escalation below. Guards
        // against unbounded allocation when a peer streams endless headers.
        const AUTO_HEADER_BUDGET_CEILING: usize = 4096;

        // Loop to skip information status code headers (100 Continue, etc).
        loop {
            // Budget for the header-count fast path. When the user has not
            // pinned an explicit cap and the response carries more headers
            // than the inline budget, escalate to larger heap allocations
            // instead of failing with `Parse::TooLarge` — real-world CDNs and
            // auth gateways routinely emit hundreds of `Set-Cookie` lines.
            let mut budget = ctx.h1_max_headers.unwrap_or(DEFAULT_MAX_HEADERS);

            let (len, status, reason, version, headers_len, mut headers_indices) = loop {
                let mut headers_indices: SmallVec<
                    [MaybeUninit<HeaderIndices>; DEFAULT_MAX_HEADERS],
                > = smallvec![MaybeUninit::uninit(); budget];

                let mut headers: SmallVec<
                    [MaybeUninit<httparse::Header<'_>>; DEFAULT_MAX_HEADERS],
                > = smallvec![MaybeUninit::uninit(); budget];

                trace!(bytes = buf.len(), "Response.parse");

                let mut res = httparse::Response::new(&mut []);
                let bytes = buf.as_ref();
                match ctx.h1_parser_config.parse_response_with_uninit_headers(
                    &mut res,
                    bytes,
                    &mut headers,
                ) {
                    Ok(httparse::Status::Complete(len)) => {
                        trace!("Response.parse Complete({})", len);
                        let status = StatusCode::from_u16(res.code.unwrap())?;

                        let reason = {
                            let reason = res.reason.unwrap();
                            // Only save the reason phrase if it isn't the canonical reason
                            (Some(reason) != status.canonical_reason())
                                .then(|| Bytes::copy_from_slice(reason.as_bytes()))
                        };

                        let version = if res.version.unwrap() == 1 {
                            Version::HTTP_11
                        } else {
                            Version::HTTP_10
                        };
                        record_header_indices(bytes, res.headers, &mut headers_indices)?;
                        let headers_len = res.headers.len();
                        break (len, status, reason, version, headers_len, headers_indices);
                    }
                    Ok(httparse::Status::Partial) => return Ok(None),
                    Err(httparse::Error::Version) if ctx.h09_responses => {
                        trace!("Response.parse accepted HTTP/0.9 response");

                        break (
                            0,
                            StatusCode::OK,
                            None,
                            Version::HTTP_09,
                            0,
                            headers_indices,
                        );
                    }
                    Err(httparse::Error::TooManyHeaders)
                        if ctx.h1_max_headers.is_none() && budget < AUTO_HEADER_BUDGET_CEILING =>
                    {
                        debug!(
                            "response exceeded {budget} headers; retrying parse with a larger budget"
                        );
                        budget = (budget * 2).min(AUTO_HEADER_BUDGET_CEILING);
                    }
                    Err(e) => return Err(e.into()),
                }
            };

            let mut slice = buf.split_to(len);

            if ctx
                .h1_parser_config
                .obsolete_multiline_headers_in_responses_are_allowed()
            {
                for header in &mut headers_indices[..headers_len] {
                    // SAFETY: array is valid up to `headers_len`
                    #[expect(unsafe_code)]
                    let header = unsafe { header.assume_init_mut() };
                    Self::obs_fold_line(&mut slice, header);
                }
            }

            let slice = slice.freeze();

            let mut headers = ctx.cached_headers.take().unwrap_or_default();

            let mut keep_alive = version == Version::HTTP_11;
            let mut saw_connection_close = false;

            headers.reserve(headers_len);
            for header in &headers_indices[..headers_len] {
                // SAFETY: array is valid up to `headers_len`
                #[expect(unsafe_code)]
                let header = unsafe { header.assume_init_ref() };
                let name = header_name!(&slice[header.name.0..header.name.1]);
                let value = header_value!(slice.slice(header.value.0..header.value.1));

                if name == header::CONNECTION {
                    // A later `keep-alive` must not undo an earlier `close`:
                    // the server asked for the connection to be closed.
                    if headers::connection_close(&value) {
                        saw_connection_close = true;
                        keep_alive = false;
                    } else if !saw_connection_close {
                        if version == Version::HTTP_11 {
                            keep_alive = true;
                        } else {
                            keep_alive = headers::connection_keep_alive(&value);
                        }
                    }
                }

                headers.append(name, value);
            }

            let mut extensions = http::Extensions::default();

            if let Some(reason) = reason {
                // Safety: httparse ensures that only valid reason phrase bytes are present in this
                // field.
                let reason = ReasonPhrase::from_bytes_unchecked(reason);
                extensions.insert(reason);
            }

            let head = MessageHead {
                version,
                subject: status,
                headers,
                extensions,
            };
            if let Some((decode, is_upgrade)) = Self::decoder(&head, ctx.req_method)? {
                return Ok(Some(ParsedMessage {
                    head,
                    decode,
                    expect_continue: false,
                    // a client upgrade means the connection can't be used
                    // again, as it is definitely upgrading.
                    keep_alive: keep_alive && !is_upgrade,
                    wants_upgrade: is_upgrade,
                }));
            }

            // We consumed a 1xx response; only 100 Continue releases a
            // waiting request body (RFC 9110 §15.2). 102/103 are informational
            // and must not be interpreted as consent to send the body.
            if head.subject.as_u16() == 100 {
                *ctx.received_continue = true;
            }
            // Stash the interim header block so the final response can
            // surface it via `Response::informational()` (last one wins
            // when several 1xx responses arrive, e.g. multiple 103s).
            *ctx.informational = Some(head.headers);

            // Parsing a 1xx response could have consumed the buffer, check if
            // it is empty now...
            if buf.is_empty() {
                return Ok(None);
            }
        }
    }

    fn encode(msg: Encode<'_, Self::Outgoing>, dst: &mut Vec<u8>) -> core::Result<Encoder> {
        trace!(
            "Client::encode method={:?}, body={:?}",
            msg.head.subject.0, msg.body
        );

        *msg.req_method = Some(msg.head.subject.0.clone());

        let body = Self::set_length(msg.head, msg.body);

        let init_cap = 30 + msg.head.headers.len() * AVERAGE_HEADER_SIZE;
        dst.reserve(init_cap);

        extend(dst, msg.head.subject.0.as_str().as_bytes());
        extend(dst, b" ");
        write_uri(dst, &msg.head.subject.1);
        extend(dst, b" ");

        match msg.head.version {
            Version::HTTP_10 => extend(dst, b"HTTP/1.0"),
            Version::HTTP_11 => extend(dst, b"HTTP/1.1"),
            Version::HTTP_2 => {
                debug!("request with HTTP2 version coerced to HTTP/1.1");
                extend(dst, b"HTTP/1.1");
            }
            other => {
                return Err(Error::new_io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("unexpected request version: {other:?}"),
                )));
            }
        }
        extend(dst, b"\r\n");

        if let Some(orig_headers) = RequestConfig::<OrigHeaderMap>::get(&msg.head.extensions) {
            write_headers_original_case(&msg.head.headers, orig_headers, dst);
        } else {
            write_headers(&msg.head.headers, dst);
        }

        extend(dst, b"\r\n");
        // `encode_head` stores this map as `cached_headers`, so it must be
        // empty after writing; the writer borrows rather than drains it.
        msg.head.headers.clear();

        Ok(body)
    }

    fn on_error(_err: &Error) -> Option<MessageHead<Self::Outgoing>> {
        // we can't tell the server about any errors it creates
        None
    }

    fn is_client() -> bool {
        true
    }
}

impl Client {
    /// Returns Some(length, wants_upgrade) if successful.
    ///
    /// Returns None if this message head should be skipped (like a 100 status).
    fn decoder(
        inc: &MessageHead<StatusCode>,
        method: &Option<Method>,
    ) -> Result<Option<(DecodedLength, bool)>, Parse> {
        // According to https://tools.ietf.org/html/rfc7230#section-3.3.3
        // 1. HEAD responses, and Status 1xx, 204, and 304 cannot have a body.
        // 2. Status 2xx to a CONNECT cannot have a body.
        // 3. Transfer-Encoding: chunked has a chunked body.
        // 4. If multiple differing Content-Length headers or invalid, close connection.
        // 5. Content-Length header has a sized body.
        // 6. (irrelevant to Response)
        // 7. Read till EOF.

        match inc.subject.as_u16() {
            101 => {
                return Ok(Some((DecodedLength::ZERO, true)));
            }
            100 | 102..=199 => {
                trace!("ignoring informational response: {}", inc.subject.as_u16());
                return Ok(None);
            }
            204 | 304 => return Ok(Some((DecodedLength::ZERO, false))),
            _ => (),
        }
        match *method {
            Some(Method::HEAD) => {
                return Ok(Some((DecodedLength::ZERO, false)));
            }
            Some(Method::CONNECT) => {
                if let 200..=299 = inc.subject.as_u16() {
                    return Ok(Some((DecodedLength::ZERO, true)));
                }
            }
            Some(_) => {}
            None => {
                trace!("Client::decoder is missing the Method");
            }
        }

        if inc.headers.contains_key(header::TRANSFER_ENCODING) {
            // RFC 9112 §3.3.3: If a message is received with both a
            // Transfer-Encoding and a Content-Length header field, the
            // Transfer-Encoding overrides the Content-Length. Such a message
            // might indicate an attempt to perform request smuggling or
            // response splitting and ought to be handled as an error.
            if inc.headers.contains_key(header::CONTENT_LENGTH) {
                debug!("Transfer-Encoding and Content-Length both present (smuggling rejection)");
                return Err(Parse::transfer_encoding_and_content_length());
            }

            // RFC 9112 §3.3: A sender MUST NOT apply the chunked transfer
            // coding more than once to a message body.
            if headers::has_duplicate_chunked_transfer_encoding(&inc.headers) {
                debug!("duplicate chunked in Transfer-Encoding");
                return Err(Parse::duplicate_chunked_in_transfer_encoding());
            }

            // https://tools.ietf.org/html/rfc7230#section-3.3.3
            // If Transfer-Encoding header is present, and 'chunked' is
            // not the final encoding, and this is a Request, then it is
            // malformed. A server should respond with 400 Bad Request.
            return if inc.version == Version::HTTP_10 {
                debug!("HTTP/1.0 cannot have Transfer-Encoding header");
                Err(Parse::transfer_encoding_unexpected())
            } else if headers::transfer_encoding_is_chunked(&inc.headers) {
                Ok(Some((DecodedLength::CHUNKED, false)))
            } else {
                trace!("not chunked, read till eof");
                Ok(Some((DecodedLength::CLOSE_DELIMITED, false)))
            };
        }

        if let Some(len) = headers::content_length_parse_all(&inc.headers) {
            return Ok(Some((DecodedLength::checked_new(len)?, false)));
        }

        if inc.headers.contains_key(header::CONTENT_LENGTH) {
            debug!("illegal Content-Length header");
            return Err(Parse::content_length_invalid());
        }

        trace!("neither Transfer-Encoding nor Content-Length");
        Ok(Some((DecodedLength::CLOSE_DELIMITED, false)))
    }

    fn set_length(head: &mut RequestHead, body: Option<BodyLength>) -> Encoder {
        let body = if let Some(body) = body {
            body
        } else {
            head.headers.remove(header::TRANSFER_ENCODING);
            return Encoder::length(0);
        };

        // HTTP/1.0 doesn't know about chunked
        let can_chunked = head.version == Version::HTTP_11;
        let headers = &mut head.headers;

        // If the user already set specific headers, we should respect them, regardless
        // of what the Body knows about itself. They set them for a reason.

        // Polonius (next-gen borrow checker) can track that the shared borrow from
        // `content_length_parse_all` ends before `headers.entry()`, but we keep the
        // early read + flag pattern for clarity and to avoid coupling the two header
        // operations into a single complex expression.

        let existing_con_len = headers::content_length_parse_all(headers);
        let mut should_remove_con_len = false;

        if !can_chunked {
            // Chunked isn't legal, so if it is set, we need to remove it.
            if headers.remove(header::TRANSFER_ENCODING).is_some() {
                trace!("removing illegal transfer-encoding header");
            }

            return if let Some(len) = existing_con_len {
                Encoder::length(len)
            } else if let BodyLength::Known(len) = body {
                set_content_length(headers, len)
            } else {
                // HTTP/1.0 client requests without a content-length
                // cannot have any body at all.
                Encoder::length(0)
            };
        }

        // If the user set a transfer-encoding, respect that. Let's just
        // make sure `chunked` is the final encoding.
        let encoder = match headers.entry(header::TRANSFER_ENCODING) {
            Entry::Occupied(te) => {
                should_remove_con_len = true;
                if !headers::is_chunked(te.iter()) {
                    warn!("user provided transfer-encoding does not end in 'chunked'");

                    // There's a Transfer-Encoding, but it doesn't end in 'chunked'!
                    // An example that could trigger this:
                    //
                    //     Transfer-Encoding: gzip
                    //
                    // This can be bad, depending on if this is a request or a
                    // response.
                    //
                    // - A request is illegal if there is a `Transfer-Encoding` but it doesn't end
                    //   in `chunked`.
                    // - A response that has `Transfer-Encoding` but doesn't end in `chunked` isn't
                    //   illegal, it just forces this to be close-delimited.
                    //
                    // We can try to repair this, by adding `chunked` ourselves.

                    headers::add_chunked(te);
                }
                Some(Encoder::chunked())
            }
            Entry::Vacant(te) => {
                if let Some(len) = existing_con_len {
                    Some(Encoder::length(len))
                } else if matches!(body, BodyLength::Unknown) {
                    // GET, HEAD, and CONNECT almost never have bodies.
                    //
                    // So instead of sending a "chunked" body with a 0-chunk,
                    // assume no body here. If you *must* send a body,
                    // set the headers explicitly.
                    match head.subject.0 {
                        Method::GET | Method::HEAD | Method::CONNECT => Some(Encoder::length(0)),
                        _ => {
                            te.insert(HeaderValue::from_static("chunked"));
                            Some(Encoder::chunked())
                        }
                    }
                } else {
                    None
                }
            }
        };

        let encoder = encoder.map(|enc| {
            if enc.is_chunked() {
                let allowed_trailer_fields: Vec<HeaderValue> =
                    headers.get_all(header::TRAILER).iter().cloned().collect();

                if !allowed_trailer_fields.is_empty() {
                    return enc.into_chunked_with_trailing_fields(allowed_trailer_fields);
                }
            }

            enc
        });

        // With Polonius, the borrow from `headers.entry()` above is dead here,
        // so we can safely reborrow `headers` to remove the content-length header.
        if let Some(encoder) = encoder {
            if should_remove_con_len && existing_con_len.is_some() {
                headers.remove(header::CONTENT_LENGTH);
            }
            return encoder;
        }

        // User didn't set transfer-encoding, AND we know body length,
        // so we can just set the Content-Length automatically.

        let len = if let BodyLength::Known(len) = body {
            len
        } else {
            unreachable!("BodyLength::Unknown would set chunked");
        };

        set_content_length(headers, len)
    }

    fn obs_fold_line(all: &mut [u8], idx: &mut HeaderIndices) {
        // If the value has obs-folded text, then in-place shift the bytes out
        // of here.
        //
        // https://httpwg.org/specs/rfc9112.html#line.folding
        //
        // > A user agent that receives an obs-fold MUST replace each received
        // > obs-fold with one or more SP octets prior to interpreting the
        // > field value.
        //
        // This means strings like "\r\n\t foo" must replace the "\r\n\t " with
        // a single space.

        let buf = &mut all[idx.value.0..idx.value.1];

        // look for a newline, otherwise bail out
        let first_nl = match buf.iter().position(|b| *b == b'\n') {
            Some(i) => i,
            None => return,
        };

        // not on standard slices because whatever, sigh
        const fn trim_start(mut s: &[u8]) -> &[u8] {
            while let [first, rest @ ..] = s {
                if first.is_ascii_whitespace() {
                    s = rest;
                } else {
                    break;
                }
            }
            s
        }

        const fn trim_end(mut s: &[u8]) -> &[u8] {
            while let [rest @ .., last] = s {
                if last.is_ascii_whitespace() {
                    s = rest;
                } else {
                    break;
                }
            }
            s
        }

        const fn trim(s: &[u8]) -> &[u8] {
            trim_start(trim_end(s))
        }

        // Folded headers are rare; the temporary buffer keeps this path
        // simple and is not worth an in-place move for the added complexity.
        let mut unfolded = trim_end(&buf[..first_nl]).to_vec();
        for line in buf[first_nl + 1..].split(|b| *b == b'\n') {
            unfolded.push(b' ');
            unfolded.extend_from_slice(trim(line));
        }
        buf[..unfolded.len()].copy_from_slice(&unfolded);
        idx.value.1 = idx.value.0 + unfolded.len();
    }
}

fn set_content_length(headers: &mut HeaderMap, len: u64) -> Encoder {
    // At this point, there should not be a valid Content-Length
    // header. However, since we'll be indexing in anyways, we can
    // warn the user if there was an existing illegal header.
    //
    // Or at least, we can in theory. It's actually a little bit slower,
    // so perhaps only do that while the user is developing/testing.

    if cfg!(debug_assertions) {
        match headers.entry(header::CONTENT_LENGTH) {
            Entry::Occupied(mut cl) => {
                // Internal sanity check, we should have already determined
                // that the header was illegal before calling this function.
                debug_assert!(headers::content_length_parse_all_values(cl.iter()).is_none());
                // Uh oh, the user set `Content-Length` headers, but set bad ones.
                // This would be an illegal message anyways, so let's try to repair
                // with our known good length.
                error!("user provided content-length header was invalid");

                cl.insert(HeaderValue::from(len));
            }
            Entry::Vacant(cl) => {
                cl.insert(HeaderValue::from(len));
            }
        }
    } else {
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    }
    Encoder::length(len)
}

#[derive(Clone, Copy)]
struct HeaderIndices {
    name: (usize, usize),
    value: (usize, usize),
}

fn record_header_indices(
    bytes: &[u8],
    headers: &[httparse::Header<'_>],
    indices: &mut [MaybeUninit<HeaderIndices>],
) -> Result<(), Parse> {
    let bytes_ptr = bytes.as_ptr() as usize;

    for (header, indices) in headers.iter().zip(indices.iter_mut()) {
        if header.name.len() >= (1 << 16) {
            debug!("header name larger than 64kb: {:?}", header.name);
            return Err(Parse::TooLarge);
        }
        let name_start = header.name.as_ptr() as usize - bytes_ptr;
        let name_end = name_start + header.name.len();
        let value_start = header.value.as_ptr() as usize - bytes_ptr;
        let value_end = value_start + header.value.len();

        indices.write(HeaderIndices {
            name: (name_start, name_end),
            value: (value_start, value_end),
        });
    }

    Ok(())
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn write_headers(headers: &HeaderMap, dst: &mut Vec<u8>) {
    for (name, value) in headers {
        extend(dst, name.as_ref());
        extend(dst, b": ");
        extend(dst, value.as_bytes());
        extend(dst, b"\r\n");
    }
}

fn write_headers_original_case(
    headers: &HeaderMap,
    orig_headers: &OrigHeaderMap,
    dst: &mut Vec<u8>,
) {
    orig_headers.sort_headers_for_each(headers, |orig_name, value| {
        extend(dst, orig_name);

        // Wanted for curl test cases that send `X-Custom-Header:\r\n`
        if value.is_empty() {
            extend(dst, b":\r\n");
        } else {
            extend(dst, b": ");
            extend(dst, value.as_bytes());
            extend(dst, b"\r\n");
        }
    });
}

/// Serializes a request-target into `dst` without going through `std::fmt`.
///
/// `Uri`'s `Display` impl routes every byte through the formatting machinery
/// (`Arguments` -> `Formatter` -> `write_str`), which is measurably slower than
/// appending the already-validated `str` slices `Uri` stores internally. This
/// runs once per request on the HTTP/1 hot path, so the difference shows up in
/// profiles.
///
/// The three HTTP/1 request-target forms are all covered:
/// - origin-form (path + query) — the common case for non-proxied requests;
/// - absolute-form (scheme `://` authority + path) — used through a proxy;
/// - authority-form (host\[:port]) — used by `CONNECT`.
#[inline]
fn write_uri(dst: &mut Vec<u8>, uri: &Uri) {
    // Byte-for-byte equivalent of `impl Display for Uri`.
    if let Some(scheme) = uri.scheme() {
        extend(dst, scheme.as_str().as_bytes());
        extend(dst, b"://");
    }
    if let Some(authority) = uri.authority() {
        extend(dst, authority.as_str().as_bytes());
    }
    extend(dst, uri.path().as_bytes());
    if let Some(query) = uri.query() {
        extend(dst, b"?");
        extend(dst, query.as_bytes());
    }
}

#[inline]
fn extend(dst: &mut Vec<u8>, data: &[u8]) {
    dst.extend_from_slice(data);
}

#[cfg(test)]
mod tests {
    use bytes::BytesMut;
    use http::{HeaderMap, HeaderValue, Uri};

    use super::{Client, write_headers_original_case, write_uri};
    use crate::{
        client::core::proto::{
            BodyLength, MessageHead, RequestHead, RequestLine,
            h1::{Http1Transaction, ParseContext},
        },
        header::OrigHeaderMap,
    };

    #[test]
    fn write_uri_matches_display_for_every_request_target_form() {
        // origin-form (the common non-proxied case), absolute-form (proxy) and
        // authority-form (CONNECT) must all serialize byte-identically to
        // `Uri`'s `Display`, which is what the request line used before.
        for raw in [
            "/",
            "/users/42?a=1&b=2",
            "/a/b/c",
            "http://example.com:8080/path?q=1",
            "https://example.com/",
            "example.com:443",
        ] {
            let uri: Uri = raw.parse().expect("valid uri");
            let mut out = Vec::new();
            write_uri(&mut out, &uri);
            assert_eq!(String::from_utf8(out).unwrap(), uri.to_string(), "{raw}");
        }

        // A path-only `Uri` (as produced by `util::origin_form`) has no
        // scheme/authority, so only the path is written.
        let mut out = Vec::new();
        write_uri(&mut out, &Uri::from_static("/users/7"));
        assert_eq!(out, b"/users/7");
    }

    #[test]
    fn write_headers_original_case_preserves_headers_and_output() {
        let mut orig_headers = OrigHeaderMap::new();
        orig_headers.insert("X-Test");
        orig_headers.insert("Empty-Header");

        let mut headers = HeaderMap::new();
        headers.append("x-test", HeaderValue::from_static("one"));
        headers.insert("empty-header", HeaderValue::from_static(""));
        headers.insert("host", HeaderValue::from_static("example.com"));
        let expected = headers.clone();

        let mut dst = Vec::new();
        write_headers_original_case(&headers, &orig_headers, &mut dst);

        assert_eq!(
            String::from_utf8(dst).unwrap(),
            "X-Test: one\r\nEmpty-Header:\r\nhost: example.com\r\n"
        );
        assert_eq!(headers, expected);
    }

    #[test]
    fn write_headers_original_case_follows_the_orig_map_order() {
        let mut orig_headers = OrigHeaderMap::new();
        orig_headers.insert("Z-Last");
        orig_headers.insert("A-First");
        orig_headers.insert("M-Middle");

        let mut headers = HeaderMap::new();
        headers.insert("z-last", HeaderValue::from_static("z"));
        headers.insert("a-first", HeaderValue::from_static("a"));
        headers.insert("m-middle", HeaderValue::from_static("m"));

        let mut dst = Vec::new();
        write_headers_original_case(&headers, &orig_headers, &mut dst);

        assert_eq!(
            String::from_utf8(dst).unwrap(),
            "Z-Last: z\r\nA-First: a\r\nM-Middle: m\r\n"
        );
    }

    #[test]
    fn write_headers_original_case_skips_duplicate_normalized_original_names() {
        let mut orig_headers = OrigHeaderMap::new();
        orig_headers.insert("X-Test");
        orig_headers.insert("x-test");

        let mut headers = HeaderMap::new();
        headers.append("x-test", HeaderValue::from_static("one"));
        headers.append("x-test", HeaderValue::from_static("two"));

        let mut dst = Vec::new();
        write_headers_original_case(&headers, &orig_headers, &mut dst);

        assert_eq!(
            String::from_utf8(dst).unwrap(),
            "X-Test: one\r\nX-Test: two\r\n"
        );
    }

    #[test]
    fn request_smuggling_rejected() {
        // RFC 9112 §3.3.3: Transfer-Encoding and Content-Length together are
        // rejected while parsing the response head.
        let mut buf = BytesMut::from(
            "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nTransfer-Encoding: chunked\r\n\r\n",
        );
        let mut received_continue = false;
        let mut informational = None;
        let error = Client::parse(
            &mut buf,
            ParseContext {
                cached_headers: &mut None,
                req_method: &mut None,
                h1_parser_config: Default::default(),
                h1_max_headers: None,
                h09_responses: false,
                received_continue: &mut received_continue,
                informational: &mut informational,
            },
        )
        .expect_err("smuggling must be rejected");
        assert!(
            matches!(
                error,
                crate::client::core::error::Parse::Header(
                    crate::client::core::error::Header::TransferEncodingAndContentLength
                )
            ),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn malformed_chunked_extensions_rejected() {
        // RFC 9112 §3.3: "chunked" must not be applied twice.
        let mut buf =
            BytesMut::from("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked, chunked\r\n\r\n");
        let mut received_continue = false;
        let mut informational = None;
        let error = Client::parse(
            &mut buf,
            ParseContext {
                cached_headers: &mut None,
                req_method: &mut None,
                h1_parser_config: Default::default(),
                h1_max_headers: None,
                h09_responses: false,
                received_continue: &mut received_continue,
                informational: &mut informational,
            },
        )
        .expect_err("duplicate chunked must fail");
        assert!(
            matches!(
                error,
                crate::client::core::error::Parse::Header(
                    crate::client::core::error::Header::DuplicateChunkedInTransferEncoding
                )
            ),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn obsolete_line_folding_rejected() {
        // RFC 9112 §2.3: obs-fold is rejected in response headers.
        let mut buf = BytesMut::from(
            "HTTP/1.1 200 OK\r\nX-Test: value\r\n continued\r\nContent-Length: 0\r\n\r\n",
        );
        let mut received_continue = false;
        let mut informational = None;
        let result = Client::parse(
            &mut buf,
            ParseContext {
                cached_headers: &mut None,
                req_method: &mut None,
                h1_parser_config: Default::default(),
                h1_max_headers: None,
                h09_responses: false,
                received_continue: &mut received_continue,
                informational: &mut informational,
            },
        );
        assert!(result.is_err(), "obs-fold must be rejected: {result:?}");
    }

    #[test]
    fn close_then_keep_alive_does_not_revive_the_connection() {
        let mut buf = BytesMut::from(
            "HTTP/1.1 200 OK\r\nConnection: close\r\nConnection: keep-alive\r\nContent-Length: 0\r\n\r\n",
        );
        let mut received_continue = false;
        let mut informational = None;
        let msg = Client::parse(
            &mut buf,
            ParseContext {
                cached_headers: &mut None,
                req_method: &mut None,
                h1_parser_config: Default::default(),
                h1_max_headers: None,
                h09_responses: false,
                received_continue: &mut received_continue,
                informational: &mut informational,
            },
        )
        .expect("parse")
        .expect("head");
        assert!(!msg.keep_alive, "a later keep-alive must not undo close");
    }

    #[test]
    fn interim_1xx_headers_captured_for_final_response() {
        // A 103 Early Hints followed by the final 200: the parser must
        // consume the 103, stash its headers, and return the 200 head.
        let mut buf = BytesMut::from(
            "HTTP/1.1 103 Early Hints\r\nLink: </style.css>; rel=preload\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
        );
        let mut received_continue = false;
        let mut informational: Option<HeaderMap> = None;
        let msg = Client::parse(
            &mut buf,
            ParseContext {
                cached_headers: &mut None,
                req_method: &mut None,
                h1_parser_config: Default::default(),
                h1_max_headers: None,
                h09_responses: false,
                received_continue: &mut received_continue,
                informational: &mut informational,
            },
        )
        .expect("parse")
        .expect("final head");
        assert_eq!(msg.head.subject, http::StatusCode::OK);
        assert!(
            !received_continue,
            "a 103 Early Hints must not release a 100-continue body"
        );
        let interim = informational.expect("103 headers captured");
        assert_eq!(
            interim.get("link").expect("link header"),
            "</style.css>; rel=preload"
        );
    }
    fn response_head(
        status: u16,
        version: http::Version,
        headers: HeaderMap,
    ) -> MessageHead<http::StatusCode> {
        MessageHead {
            version,
            subject: http::StatusCode::from_u16(status).expect("status"),
            headers,
            extensions: http::Extensions::default(),
        }
    }

    #[test]
    fn decoder_handles_bodiless_responses() {
        for status in [101, 100, 103, 204, 304] {
            let head = response_head(status, http::Version::HTTP_11, HeaderMap::new());
            let decoded = Client::decoder(&head, &Some(http::Method::GET)).expect("decoder");
            match status {
                101 => assert!(matches!(decoded, Some((_, true)))),
                100 | 103 => assert!(decoded.is_none()),
                _ => assert!(matches!(decoded, Some((_, false)))),
            }
        }
        let head = response_head(200, http::Version::HTTP_11, HeaderMap::new());
        assert!(matches!(
            Client::decoder(&head, &Some(http::Method::HEAD)).expect("head"),
            Some((_, false))
        ));
        let connect_err = response_head(400, http::Version::HTTP_11, HeaderMap::new());
        assert!(matches!(
            Client::decoder(&connect_err, &Some(http::Method::CONNECT)).expect("connect"),
            Some((_, false))
        ));
        let connect_ok = response_head(200, http::Version::HTTP_11, HeaderMap::new());
        assert!(matches!(
            Client::decoder(&connect_ok, &Some(http::Method::CONNECT)).expect("connect ok"),
            Some((_, true))
        ));
    }

    #[test]
    fn decoder_handles_transfer_encoding_and_lengths() {
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::TRANSFER_ENCODING,
            HeaderValue::from_static("chunked"),
        );
        let head = response_head(200, http::Version::HTTP_11, headers);
        assert!(matches!(
            Client::decoder(&head, &Some(http::Method::GET)).expect("chunked"),
            Some((length, false)) if length.into_opt().is_none()
        ));

        let mut headers = HeaderMap::new();
        headers.insert(http::header::CONTENT_LENGTH, HeaderValue::from_static("5"));
        let head = response_head(200, http::Version::HTTP_11, headers);
        assert!(matches!(
            Client::decoder(&head, &Some(http::Method::GET)).expect("length"),
            Some((length, false)) if length.into_opt() == Some(5)
        ));

        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_LENGTH,
            HeaderValue::from_static("bad"),
        );
        let head = response_head(200, http::Version::HTTP_11, headers);
        assert!(Client::decoder(&head, &Some(http::Method::GET)).is_err());

        let head = response_head(200, http::Version::HTTP_11, HeaderMap::new());
        assert!(Client::decoder(&head, &None).is_ok());
    }

    fn request_head(method: http::Method, version: http::Version) -> RequestHead {
        MessageHead {
            version,
            subject: RequestLine(method, http::Uri::from_static("/")),
            headers: HeaderMap::new(),
            extensions: http::Extensions::default(),
        }
    }

    #[test]
    fn set_length_respects_user_headers_and_version() {
        // HTTP/1.0 cannot chunk: an illegal transfer-encoding is removed and
        // an unknown body length becomes a zero-length body.
        let mut head = request_head(http::Method::POST, http::Version::HTTP_10);
        head.headers.insert(
            http::header::TRANSFER_ENCODING,
            HeaderValue::from_static("gzip"),
        );
        let encoder = Client::set_length(&mut head, Some(BodyLength::Unknown));
        assert!(!encoder.is_chunked());
        assert!(!head.headers.contains_key(http::header::TRANSFER_ENCODING));

        let mut head = request_head(http::Method::POST, http::Version::HTTP_10);
        Client::set_length(&mut head, Some(BodyLength::Known(5)));
        assert_eq!(head.headers[http::header::CONTENT_LENGTH], "5");

        let mut head = request_head(http::Method::POST, http::Version::HTTP_10);
        let encoder = Client::set_length(&mut head, Some(BodyLength::Unknown));
        assert!(!encoder.is_chunked());

        // A user-provided transfer-encoding is repaired to end in chunked.
        let mut head = request_head(http::Method::POST, http::Version::HTTP_11);
        head.headers.insert(
            http::header::TRANSFER_ENCODING,
            HeaderValue::from_static("gzip"),
        );
        let encoder = Client::set_length(&mut head, Some(BodyLength::Unknown));
        assert!(encoder.is_chunked());
        assert_eq!(
            head.headers[http::header::TRANSFER_ENCODING],
            "gzip, chunked"
        );

        // GET/HEAD/CONNECT with an unknown body length stay bodyless.
        let mut head = request_head(http::Method::GET, http::Version::HTTP_11);
        let encoder = Client::set_length(&mut head, Some(BodyLength::Unknown));
        assert!(!encoder.is_chunked());
        assert!(!head.headers.contains_key(http::header::TRANSFER_ENCODING));

        // Other methods with an unknown body length use chunked.
        let mut head = request_head(http::Method::POST, http::Version::HTTP_11);
        let encoder = Client::set_length(&mut head, Some(BodyLength::Unknown));
        assert!(encoder.is_chunked());
        assert_eq!(head.headers[http::header::TRANSFER_ENCODING], "chunked");

        // A known length sets content-length.
        let mut head = request_head(http::Method::POST, http::Version::HTTP_11);
        let encoder = Client::set_length(&mut head, Some(BodyLength::Known(3)));
        assert!(!encoder.is_chunked());
        assert_eq!(head.headers[http::header::CONTENT_LENGTH], "3");

        // An existing content-length wins over the body's known length.
        let mut head = request_head(http::Method::POST, http::Version::HTTP_11);
        head.headers
            .insert(http::header::CONTENT_LENGTH, HeaderValue::from_static("2"));
        let encoder = Client::set_length(&mut head, Some(BodyLength::Known(5)));
        assert!(!encoder.is_chunked());
        assert_eq!(head.headers[http::header::CONTENT_LENGTH], "2");

        // Chunked transfer-encoding drops the conflicting content-length.
        let mut head = request_head(http::Method::POST, http::Version::HTTP_11);
        head.headers
            .insert(http::header::CONTENT_LENGTH, HeaderValue::from_static("5"));
        head.headers.insert(
            http::header::TRANSFER_ENCODING,
            HeaderValue::from_static("chunked"),
        );
        let encoder = Client::set_length(&mut head, Some(BodyLength::Unknown));
        assert!(encoder.is_chunked());
        assert!(!head.headers.contains_key(http::header::CONTENT_LENGTH));

        // No body information removes transfer-encoding.
        let mut head = request_head(http::Method::POST, http::Version::HTTP_11);
        head.headers.insert(
            http::header::TRANSFER_ENCODING,
            HeaderValue::from_static("chunked"),
        );
        let encoder = Client::set_length(&mut head, None);
        assert!(!encoder.is_chunked());
        assert!(!head.headers.contains_key(http::header::TRANSFER_ENCODING));
    }
}
