use bytes::BytesMut;
use http::{
    HeaderMap, Method,
    header::{
        CONNECTION, CONTENT_LENGTH, HeaderName, HeaderValue, TE, TRANSFER_ENCODING, UPGRADE,
        ValueIter,
    },
};

pub(super) fn connection_keep_alive(value: &HeaderValue) -> bool {
    connection_has(value, "keep-alive")
}

pub(super) fn connection_close(value: &HeaderValue) -> bool {
    connection_has(value, "close")
}

fn connection_has(value: &HeaderValue, needle: &str) -> bool {
    if let Ok(s) = value.to_str() {
        for val in s.split(',') {
            if val.trim().eq_ignore_ascii_case(needle) {
                return true;
            }
        }
    }
    false
}

// List of connection headers from RFC 9110 Section 7.6.1
//
// TE headers are allowed in HTTP/2 requests as long as the value is "trailers", so they're
// tested separately.
static CONNECTION_HEADERS: [HeaderName; 4] = [
    HeaderName::from_static("keep-alive"),
    HeaderName::from_static("proxy-connection"),
    TRANSFER_ENCODING,
    UPGRADE,
];

pub(crate) fn strip_connection_headers(headers: &mut HeaderMap, is_request: bool) {
    for header in &CONNECTION_HEADERS {
        if headers.remove(header).is_some() {
            warn!("Connection header illegal in HTTP/2: {}", header.as_str());
        }
    }

    if is_request {
        if headers
            .get(TE)
            .is_some_and(|te_header| te_header != "trailers")
        {
            warn!("TE headers not set to \"trailers\" are illegal in HTTP/2 requests");
            headers.remove(TE);
        }
    } else if headers.remove(TE).is_some() {
        warn!("TE headers illegal in HTTP/2 responses");
    }

    if let Some(header) = headers.remove(CONNECTION) {
        warn!(
            "Connection header illegal in HTTP/2: {}",
            CONNECTION.as_str()
        );
        // Best-effort removal of connection-scoped headers; skip if not valid UTF-8.
        if let Ok(header_contents) = header.to_str() {
            // A `Connection` header may have a comma-separated list of names of other headers that
            // are meant for only this specific connection.
            //
            // Iterate these names and remove them as headers. Connection-specific headers are
            // forbidden in HTTP2, as that information has been moved into frame types of the h2
            // protocol.
            for name in header_contents.split(',') {
                let name = name.trim();
                headers.remove(name);
            }
        }
    }
}

pub(super) fn content_length_parse_all(headers: &HeaderMap) -> Option<u64> {
    content_length_parse_all_values(headers.get_all(CONTENT_LENGTH).into_iter())
}

pub(super) fn content_length_parse_all_values(values: ValueIter<'_, HeaderValue>) -> Option<u64> {
    // If multiple Content-Length headers were sent, everything can still
    // be alright if they all contain the same value, and all parse
    // correctly. If not, then it's an error.

    let mut content_length: Option<u64> = None;
    for h in values {
        if let Ok(line) = h.to_str() {
            for v in line.split(',') {
                let n = from_digits(v.trim().as_bytes())?;
                if content_length.is_none() {
                    content_length = Some(n);
                } else if content_length != Some(n) {
                    return None;
                }
            }
        } else {
            return None;
        }
    }

    content_length
}

fn from_digits(bytes: &[u8]) -> Option<u64> {
    // cannot use FromStr for u64, since it allows a signed prefix
    let mut result = 0u64;
    const RADIX: u64 = 10;

    if bytes.is_empty() {
        return None;
    }

    for &b in bytes {
        // can't use char::to_digit, since we haven't verified these bytes
        // are utf-8.
        match b {
            b'0'..=b'9' => {
                result = result.checked_mul(RADIX)?;
                result = result.checked_add(u64::from(b - b'0'))?;
            }
            _ => {
                // not a DIGIT, get outta here!
                return None;
            }
        }
    }

    Some(result)
}

pub(crate) const fn method_has_defined_payload_semantics(method: &Method) -> bool {
    !matches!(
        *method,
        Method::GET | Method::HEAD | Method::DELETE | Method::CONNECT | Method::OPTIONS
    )
}

pub(crate) fn set_content_length_if_missing(headers: &mut HeaderMap, len: u64) {
    headers
        .entry(CONTENT_LENGTH)
        .or_insert_with(|| HeaderValue::from(len));
}

pub(super) fn transfer_encoding_is_chunked(headers: &HeaderMap) -> bool {
    is_chunked(headers.get_all(http::header::TRANSFER_ENCODING).into_iter())
}

/// Check if "chunked" appears more than once in Transfer-Encoding values.
///
/// RFC 9112 §3.3: A sender MUST NOT apply the chunked transfer coding more
/// than once to a message body.
pub(super) fn has_duplicate_chunked_transfer_encoding(headers: &HeaderMap) -> bool {
    let mut seen_chunked = false;
    for value in headers.get_all(http::header::TRANSFER_ENCODING) {
        if let Ok(s) = value.to_str() {
            for encoding in s.split(',') {
                if encoding.trim().eq_ignore_ascii_case("chunked") {
                    if seen_chunked {
                        return true;
                    }
                    seen_chunked = true;
                }
            }
        }
    }
    false
}

pub(super) fn is_chunked(mut encodings: ValueIter<'_, HeaderValue>) -> bool {
    // chunked must always be the last encoding, according to spec
    if let Some(line) = encodings.next_back() {
        return is_chunked_(line);
    }

    false
}

pub(super) fn is_chunked_(value: &HeaderValue) -> bool {
    // chunked must always be the last encoding, according to spec
    if let Ok(s) = value.to_str()
        && let Some(encoding) = s.rsplit(',').next()
    {
        return encoding.trim().eq_ignore_ascii_case("chunked");
    }

    false
}

#[expect(
    clippy::expect_used,
    reason = "original header value bytes plus ASCII \", chunked\" is always a valid HeaderValue"
)]
pub(super) fn add_chunked(mut entry: http::header::OccupiedEntry<'_, HeaderValue>) {
    const CHUNKED: &str = "chunked";

    if let Some(line) = entry.iter_mut().next_back() {
        // + 2 for ", "
        let new_cap = line.as_bytes().len() + CHUNKED.len() + 2;
        let mut buf = BytesMut::with_capacity(new_cap);
        buf.extend_from_slice(line.as_bytes());
        buf.extend_from_slice(b", ");
        buf.extend_from_slice(CHUNKED.as_bytes());

        *line = HeaderValue::from_maybe_shared(buf.freeze())
            .expect("original header value plus ascii is valid");
        return;
    }

    entry.insert(HeaderValue::from_static(CHUNKED));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_tokens_are_case_insensitive_and_comma_separated() {
        assert!(connection_keep_alive(&HeaderValue::from_static(
            "Keep-Alive"
        )));
        assert!(connection_keep_alive(&HeaderValue::from_static(
            "foo, keep-alive"
        )));
        assert!(!connection_close(&HeaderValue::from_static("keep-alive")));
        assert!(connection_close(&HeaderValue::from_static("close")));
        assert!(!connection_has(
            &HeaderValue::from_static("closer"),
            "close"
        ));
    }

    #[test]
    fn strip_connection_headers_removes_named_tokens_and_illegal_headers() {
        let mut headers = HeaderMap::new();
        headers.insert(CONNECTION, HeaderValue::from_static("x-custom, close"));
        headers.insert("x-custom", HeaderValue::from_static("1"));
        headers.insert(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
        headers.insert(TE, HeaderValue::from_static("trailers"));

        strip_connection_headers(&mut headers, true);

        assert!(!headers.contains_key(CONNECTION));
        assert!(!headers.contains_key("x-custom"));
        assert!(!headers.contains_key(TRANSFER_ENCODING));
        assert_eq!(headers.get(TE).unwrap(), "trailers");
    }

    #[test]
    fn strip_connection_headers_rejects_non_trailers_te_on_requests() {
        let mut headers = HeaderMap::new();
        headers.insert(TE, HeaderValue::from_static("gzip"));
        strip_connection_headers(&mut headers, true);
        assert!(!headers.contains_key(TE));
    }

    #[test]
    fn strip_connection_headers_removes_te_from_responses() {
        let mut headers = HeaderMap::new();
        headers.insert(TE, HeaderValue::from_static("trailers"));
        strip_connection_headers(&mut headers, false);
        assert!(!headers.contains_key(TE));
    }

    #[test]
    fn content_length_accepts_matching_duplicates_and_rejects_conflicts() {
        let mut headers = HeaderMap::new();
        headers.append(CONTENT_LENGTH, HeaderValue::from_static("42"));
        headers.append(CONTENT_LENGTH, HeaderValue::from_static("42, 42"));
        assert_eq!(content_length_parse_all(&headers), Some(42));

        let mut conflicting = HeaderMap::new();
        conflicting.append(CONTENT_LENGTH, HeaderValue::from_static("42"));
        conflicting.append(CONTENT_LENGTH, HeaderValue::from_static("43"));
        assert_eq!(content_length_parse_all(&conflicting), None);
    }

    #[test]
    fn content_length_rejects_overflow_non_digits_and_non_utf8() {
        let mut too_large = HeaderMap::new();
        too_large.append(
            CONTENT_LENGTH,
            HeaderValue::from_static("18446744073709551616"),
        );
        assert_eq!(content_length_parse_all(&too_large), None);

        let mut non_digits = HeaderMap::new();
        non_digits.append(CONTENT_LENGTH, HeaderValue::from_static("12x"));
        assert_eq!(content_length_parse_all(&non_digits), None);

        let mut opaque = HeaderMap::new();
        opaque.append(
            CONTENT_LENGTH,
            HeaderValue::from_bytes(&[0xff]).expect("opaque header value"),
        );
        assert_eq!(content_length_parse_all(&opaque), None);

        assert_eq!(from_digits(b""), None);
        assert_eq!(from_digits(b"00042"), Some(42));
    }

    #[test]
    fn payload_semantics_and_content_length_defaults() {
        for method in [
            Method::GET,
            Method::HEAD,
            Method::DELETE,
            Method::CONNECT,
            Method::OPTIONS,
        ] {
            assert!(!method_has_defined_payload_semantics(&method));
        }
        assert!(method_has_defined_payload_semantics(&Method::POST));

        let mut headers = HeaderMap::new();
        set_content_length_if_missing(&mut headers, 42);
        set_content_length_if_missing(&mut headers, 7);
        assert_eq!(headers.get(CONTENT_LENGTH).unwrap(), "42");
    }

    #[test]
    fn chunked_detection_uses_the_last_encoding_and_rejects_duplicates() {
        assert!(is_chunked_(&HeaderValue::from_static("gzip, chunked")));
        assert!(!is_chunked_(&HeaderValue::from_static("chunked, gzip")));

        let mut headers = HeaderMap::new();
        headers.append(
            TRANSFER_ENCODING,
            HeaderValue::from_static("chunked, chunked"),
        );
        assert!(has_duplicate_chunked_transfer_encoding(&headers));
        assert!(transfer_encoding_is_chunked(&headers));

        let mut single = HeaderMap::new();
        single.append(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
        assert!(!has_duplicate_chunked_transfer_encoding(&single));
    }

    #[test]
    fn add_chunked_appends_to_the_last_encoding() {
        let mut headers = HeaderMap::new();
        headers.insert(TRANSFER_ENCODING, HeaderValue::from_static("gzip"));
        match headers.entry(TRANSFER_ENCODING) {
            http::header::Entry::Occupied(entry) => add_chunked(entry),
            http::header::Entry::Vacant(_) => panic!("the entry must be occupied"),
        }
        assert_eq!(headers.get(TRANSFER_ENCODING).unwrap(), "gzip, chunked");
    }
}
