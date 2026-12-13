use super::{
    Authentication, CompositeAuth, HeaderMap, SigningContext, SigningOutput, TransportResult,
    async_trait, merge_signing_outputs,
};

#[async_trait]
impl<A, B> Authentication for CompositeAuth<A, B>
where
    A: Authentication,
    B: Authentication,
{
    async fn sign(
        &self,
        method: &http::Method,
        path: &str,
        headers: &mut HeaderMap,
        body: Option<&[u8]>,
    ) -> TransportResult<Option<String>> {
        let q1 = self.first.sign(method, path, headers, body).await?;
        let q2 = self.second.sign(method, path, headers, body).await?;

        match (q1, q2) {
            (Some(a), Some(b)) => Ok(Some(format!("{}&{}", a, b))),
            (Some(a), None) => Ok(Some(a)),
            (None, Some(b)) => Ok(Some(b)),
            (None, None) => Ok(None),
        }
    }

    async fn sign_with_context(
        &self,
        context: &mut SigningContext<'_>,
    ) -> TransportResult<SigningOutput> {
        let left = self.first.sign_with_context(context).await?;
        let right = self.second.sign_with_context(context).await?;
        merge_signing_outputs(left, right)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;

    use proptest::prelude::*;

    use super::super::*;

    /// HMAC-SHA256("secret", "POST\n/v1/order\n\n{\"symbol\":\"BTCUSDT\",\"side\":\"buy\"}").
    ///
    /// Computed independently with Python's `hmac`/`hashlib` and with a
    /// standalone `rustc` SHA-256/HMAC implementation that first reproduced the
    /// RFC 4231 test vectors. Cross-verified: both agree.
    const BODY_SHA256: &str = "791c59f722ed94b7a584c6b8ef88edb7fccc20202e7f50c5e6fc76c9130eface";
    /// HMAC-SHA256("secret", "POST\n/v1/order\n").
    const EMPTY_BODY_SHA256: &str =
        "7c03320e3a689c40ccbd02657d703aa18e60155c00de93fb805ef8b905ff0599";
    /// HMAC-SHA512("secret", "GET\n/v1/balances\nrecvWindow=5000").
    ///
    /// Computed and cross-verified exactly like `BODY_SHA256`, with the RFC 4231
    /// HMAC-SHA512 test vector as the probe's own sanity check.
    const BALANCES_SHA512: &str = "bc28d313ff908e119d6e176453df32d3159daf1814834130e7de82a54bdf6999433f7ca63989a881e0447be29e4edc6ce18f2fb737f381776c3298985d0be4e4";
    /// HMAC-SHA256("secret", "POST\n/v1/x\n\n\u{fffd}") — the message the
    /// signer builds for a body that is not valid UTF-8.
    const LOSSY_BODY_SHA256: &str =
        "4746f34c43e76c1ef31818b81bd9ec6f7d04ed8d61d59066e79d6d5f04e93c01";

    /// Extract the `name=..` pair from a query string produced by a signer.
    fn pair(query: &str, name: &str) -> String {
        form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v)
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn test_no_auth() {
        let auth = NoAuth;
        let mut headers = HeaderMap::new();
        let result = auth
            .sign(&http::Method::GET, "/test", &mut headers, None)
            .await;
        assert!(result.is_ok());
        assert!(result.expect("test sign must succeed").is_none());
    }

    #[tokio::test]
    async fn test_api_key_header() {
        let auth = ApiKeyAuth::header("X-API-KEY", "my-key");
        let mut headers = HeaderMap::new();
        let result = auth
            .sign(&http::Method::GET, "/test", &mut headers, None)
            .await;
        assert!(result.is_ok());
        assert!(headers.contains_key("X-API-KEY"));
    }

    #[tokio::test]
    async fn test_api_key_query() {
        let auth = ApiKeyAuth::query("api_key", "my-key");
        let mut headers = HeaderMap::new();
        let result = auth
            .sign(&http::Method::GET, "/test", &mut headers, None)
            .await;
        assert!(result.is_ok());
        assert_eq!(
            result.expect("test sign must succeed"),
            Some("api_key=my-key".to_string())
        );
    }

    #[tokio::test]
    async fn test_bearer_auth() {
        let auth = BearerAuth::new("my-token");
        let mut headers = HeaderMap::new();
        let result = auth
            .sign(&http::Method::GET, "/test", &mut headers, None)
            .await;
        assert!(result.is_ok());
        assert!(headers.contains_key(http::header::AUTHORIZATION));
    }

    #[tokio::test]
    async fn test_hmac_sign_includes_method_path_and_query() {
        let auth = HmacAuth::new("api-key", "secret")
            .signature_header("X-SIGNATURE")
            .timestamp_in_query(false);
        let mut headers = HeaderMap::new();

        let query = auth
            .sign(
                &http::Method::GET,
                "/v1/order?symbol=BTCUSDT&recvWindow=5000",
                &mut headers,
                None,
            )
            .await
            .expect("test sign must succeed");

        assert!(query.is_none());
        assert!(headers.contains_key("X-SIGNATURE"));
        assert!(headers.contains_key("timestamp"));

        let expected_payload = "GET\n/v1/order\nsymbol=BTCUSDT&recvWindow=5000";
        let expected_signature = auth
            .sign_message(expected_payload)
            .expect("test sign_message must succeed");
        assert_eq!(
            headers
                .get("X-SIGNATURE")
                .expect("test must set signature header")
                .to_str()
                .expect("test header must be valid ASCII"),
            expected_signature
        );
    }

    #[tokio::test]
    async fn test_hmac_query_output_is_well_formed() {
        let auth = HmacAuth::new("api-key", "secret");
        let mut headers = HeaderMap::new();

        let query = auth
            .sign(&http::Method::GET, "/v1/account", &mut headers, None)
            .await
            .expect("test sign must succeed")
            .expect("test query auth must yield a query string");

        assert!(!query.ends_with('&'));
        assert!(!query.contains("&&"));

        let pairs: HashMap<_, _> = form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect();
        assert!(pairs.contains_key("timestamp"));
        assert!(pairs.contains_key("signature"));
    }

    struct LegacyWsAuth;

    #[async_trait]
    impl Authentication for LegacyWsAuth {
        async fn sign(
            &self,
            _method: &http::Method,
            _path: &str,
            _headers: &mut HeaderMap,
            _body: Option<&[u8]>,
        ) -> TransportResult<Option<String>> {
            Ok(None)
        }

        fn ws_auth_message(&self) -> Option<String> {
            Some("{\"op\":\"login\"}".to_string())
        }
    }

    /// Authenticator whose WebSocket login payload is configurable, so the
    /// composite merge conflict can be driven through the public API.
    struct ConflictingWsAuth(&'static str);

    #[async_trait]
    impl Authentication for ConflictingWsAuth {
        async fn sign(
            &self,
            _method: &http::Method,
            _path: &str,
            _headers: &mut HeaderMap,
            _body: Option<&[u8]>,
        ) -> TransportResult<Option<String>> {
            Ok(None)
        }

        fn ws_auth_message(&self) -> Option<String> {
            Some(self.0.to_string())
        }
    }

    #[tokio::test]
    async fn legacy_ws_auth_message_flows_through_context_api() {
        let auth = LegacyWsAuth;
        let message = auth
            .sign_websocket(SigningStage::Authenticate, Some("/ws/auth"), &[])
            .await
            .expect("test ws auth must succeed");

        assert_eq!(message.as_deref(), Some("{\"op\":\"login\"}"));
    }

    #[tokio::test]
    async fn rest_signing_context_preserves_legacy_behavior() {
        let auth = ApiKeyAuth::header("X-API-KEY", "my-key");
        let mut headers = HeaderMap::new();
        let mut context =
            SigningContext::rest_request(&http::Method::GET, "/test", &mut headers, None);

        let output = auth
            .sign_with_context(&mut context)
            .await
            .expect("test sign must succeed");

        assert!(output.query.is_none());
        assert!(output.message.is_none());
        assert!(headers.contains_key("X-API-KEY"));
    }

    #[test]
    fn bearer_auth_debug_redacts_token() {
        let auth = BearerAuth::new("super-secret-token");
        let debug = format!("{auth:?}");
        assert!(
            !debug.contains("super-secret-token"),
            "Debug output leaked token: {debug}"
        );
        assert!(
            debug.contains("***"),
            "Debug output missing redaction: {debug}"
        );
    }

    #[tokio::test]
    async fn composite_auth_coalesces_identical_ws_messages() {
        let auth = CompositeAuth::new(LegacyWsAuth, LegacyWsAuth);
        let result = auth
            .sign_websocket(SigningStage::Authenticate, None, &[])
            .await;
        assert!(result.is_ok());
        assert_eq!(
            result.expect("test just asserted Ok").as_deref(),
            Some("{\"op\":\"login\"}")
        );
    }

    #[test]
    fn rest_parts_splits_context_or_errors() {
        let mut headers = HeaderMap::new();
        let mut ctx = SigningContext::rest_request(
            &http::Method::POST,
            "/api/test",
            &mut headers,
            Some(b"body"),
        );
        let (method, path, _, body) = rest_parts(&mut ctx).expect("test context is complete");
        assert_eq!(method, &http::Method::POST);
        assert_eq!(path, "/api/test");
        assert_eq!(body, Some(b"body".as_slice()));

        let mut ctx = SigningContext::websocket(SigningStage::Authenticate);
        assert!(rest_parts(&mut ctx).is_err());
    }

    #[test]
    fn ws_authenticate_gate_and_params() {
        let ctx = SigningContext::websocket(SigningStage::Authenticate);
        assert!(is_ws_authenticate(&ctx));
        let ctx = SigningContext::websocket(SigningStage::Request);
        assert!(!is_ws_authenticate(&ctx));

        let params = [("timestamp", "123")];
        let ctx = SigningContext::websocket(SigningStage::Authenticate).with_params(&params);
        assert_eq!(ws_param(&ctx, "timestamp"), Some("123"));
        assert_eq!(ws_param(&ctx, "missing"), None);
    }

    #[test]
    fn hmac_sha256_base64_matches_known_vector() {
        // RFC 4231 test case 2: key "Jefe", data "what do ya want for nothing?".
        let sig = hmac_sha256_base64(b"Jefe", b"what do ya want for nothing?")
            .expect("test vector must sign");
        assert_eq!(sig, "W9zBRr9gdU5qBCQmCJV1x1oAPwidJzmDnexYuWTsOEM=");
    }

    // -----------------------------------------------------------------
    // HmacAuth: the `method\npath\nquery\nbody` message
    // -----------------------------------------------------------------

    /// The four-field `method\npath\nquery\nbody` message is only ever built
    /// when a request carries a body, and it is the message the exchange
    /// recomputes server-side. Pin the exact bytes:
    ///
    /// * `timestamp_in_query(false)` keeps the wall clock out of the signed payload so the vector
    ///   is stable;
    /// * the empty query contributes an *extra* separator, i.e. the message is
    ///   `"POST\n/v1/order\n\n<body>"` and not `"POST\n/v1/order\n<body>"`.
    ///
    /// FINDING: Binance's own scheme is three fields
    /// (`method\npath\nquery+body`), so a venue wired through the generic
    /// `Credentials::to_hmac_auth` shortcut would compute a different digest
    /// from the one the exchange computes and answer 401 — silently
    /// un-authenticated order submissions. The test pins the current four-field
    /// layout; changing it is a production-code decision, not a test fix.
    #[tokio::test]
    async fn hmac_sign_with_body_matches_pinned_hmac_sha256_vector() {
        let auth = HmacAuth::new("api-key", "secret").timestamp_in_query(false);
        let body = br#"{"symbol":"BTCUSDT","side":"buy"}"#;

        let mut headers = HeaderMap::new();
        let query = auth
            .sign(&http::Method::POST, "/v1/order", &mut headers, Some(body))
            .await
            .expect("test sign must succeed")
            .expect("the default signature_param signer must return a query string");

        assert_eq!(pair(&query, "signature"), BODY_SHA256);
        // The pure primitive must agree with the assembled message.
        assert_eq!(
            auth.sign_message("POST\n/v1/order\n\n{\"symbol\":\"BTCUSDT\",\"side\":\"buy\"}")
                .expect("test sign_message must succeed"),
            BODY_SHA256
        );
        // Signature travels in the query, timestamp in a header, and the API
        // key is always set: drop any one of them and the venue rejects.
        assert!(
            !query.contains("timestamp"),
            "timestamp must not be in the query"
        );
        assert!(headers.contains_key("timestamp"));
        assert!(headers.contains_key("X-MBX-APIKEY"));
    }

    /// The body must actually change the digest. If it were dropped from the
    /// message, an attacker who replayed a signed request could swap the order
    /// payload (buy -> sell) while keeping the signature.
    #[tokio::test]
    async fn hmac_body_presence_changes_the_signature() {
        let auth = HmacAuth::new("api-key", "secret").timestamp_in_query(false);

        let mut with_body_headers = HeaderMap::new();
        let mut without_body_headers = HeaderMap::new();
        let body = br#"{"symbol":"BTCUSDT"}"#;

        let with_body = auth
            .sign(
                &http::Method::POST,
                "/v1/order",
                &mut with_body_headers,
                Some(body),
            )
            .await
            .expect("test sign must succeed")
            .expect("test query auth must yield a query string");
        let without_body = auth
            .sign(
                &http::Method::POST,
                "/v1/order",
                &mut without_body_headers,
                None,
            )
            .await
            .expect("test sign must succeed")
            .expect("test query auth must yield a query string");

        assert_ne!(
            with_body, without_body,
            "the body must participate in the digest"
        );
        let expected_with_body = auth
            .sign_message("POST\n/v1/order\n\n{\"symbol\":\"BTCUSDT\"}")
            .expect("test sign_message must succeed");
        assert_eq!(pair(&with_body, "signature"), expected_with_body);
        assert_eq!(pair(&without_body, "signature"), EMPTY_BODY_SHA256);
    }

    /// `Some(b"")` is indistinguishable from `None` because the branch is
    /// selected by `body_str.is_empty()`. A venue that always signs four fields
    /// would disagree with us here, so the branch must stay pinned: the
    /// no-body message is three fields ending in a bare newline.
    #[tokio::test]
    async fn hmac_empty_body_signs_the_three_field_message() {
        let auth = HmacAuth::new("api-key", "secret").timestamp_in_query(false);
        let mut headers = HeaderMap::new();
        let query = auth
            .sign(&http::Method::POST, "/v1/order", &mut headers, Some(b""))
            .await
            .expect("test sign must succeed")
            .expect("test query auth must yield a query string");
        assert_eq!(query, format!("signature={EMPTY_BODY_SHA256}"));
    }

    /// FINDING (pinned): `String::from_utf8_lossy` replaces invalid sequences
    /// with U+FFFD, so the digest covers text that is *not* the byte sequence
    /// handed to the HTTP client. The venue recomputes over the raw body, the two
    /// disagree, and the request 401s. JSON bodies are UTF-8 by definition, so
    /// this can only bite an adapter that feeds non-UTF-8 bytes directly — which
    /// is exactly why the behaviour must not change silently.
    #[tokio::test]
    async fn hmac_non_utf8_body_signs_the_lossy_replacement_message() {
        let auth = HmacAuth::new("api-key", "secret").timestamp_in_query(false);
        let mut headers = HeaderMap::new();
        let query = auth
            .sign(&http::Method::POST, "/v1/x", &mut headers, Some(&[0xff]))
            .await
            .expect("test sign must succeed")
            .expect("test query auth must yield a query string");

        // U+FFFD (three UTF-8 bytes) is what actually got hashed.
        assert_eq!(pair(&query, "signature"), LOSSY_BODY_SHA256);
        assert_eq!(
            auth.sign_message("POST\n/v1/x\n\n\u{fffd}")
                .expect("test sign_message must succeed"),
            LOSSY_BODY_SHA256
        );
        assert!(String::from_utf8_lossy(&[0xff]).contains('\u{fffd}'));
    }

    /// FINDING: `HmacAlgorithm::Sha512` is never selected anywhere in the
    /// workspace, so it had no coverage at all and a typo in the digest type
    /// would have gone unnoticed. Pin an exact vector for it.
    #[test]
    fn hmac_sha512_algorithm_matches_pinned_vector() {
        let auth = HmacAuth::new("api-key", "secret").algorithm(HmacAlgorithm::Sha512);
        let signature = auth
            .sign_message("GET\n/v1/balances\nrecvWindow=5000")
            .expect("test sign_message must succeed");
        assert_eq!(signature, BALANCES_SHA512);
        // 64 bytes of digest, so 128 hex chars — not the 64 of SHA-256. Getting
        // this wrong would ship a signature the venue can never match.
        assert_eq!(signature.len(), 128);
    }

    /// The SHA-512 arm must also be reachable through `sign`, including the
    /// canonical query that goes into the message: the request's own query is
    /// used verbatim and the timestamp is excluded because it travels in a
    /// header. A 512-bit digest dropped into a `signature=` query parameter of
    /// an exchange that expects 256 bits is an instant 401.
    #[tokio::test]
    async fn hmac_sha512_sign_puts_the_digest_in_the_signature_parameter() {
        let auth = HmacAuth::new("api-key", "secret")
            .algorithm(HmacAlgorithm::Sha512)
            .timestamp_in_query(false);
        let mut headers = HeaderMap::new();
        let query = auth
            .sign(
                &http::Method::GET,
                "/v1/balances?recvWindow=5000",
                &mut headers,
                None,
            )
            .await
            .expect("test sign must succeed")
            .expect("test query auth must yield a query string");

        assert_eq!(pair(&query, "signature"), BALANCES_SHA512);
        assert!(!query.contains("timestamp"));
        assert!(headers.contains_key("timestamp"));
    }

    /// When the timestamp travels in the URL, the signed message must use the
    /// *same* bytes the venue will read back: `request_query&timestamp=..`, in
    /// that order, unencoded join. This reconstructs the message from the value
    /// the venue actually received, so a reordering of the two fields (or a
    /// percent-encoded `&`) fails here instead of at the exchange.
    #[tokio::test]
    async fn hmac_query_placement_signs_request_query_then_timestamp() {
        let auth = HmacAuth::new("api-key", "secret");
        let mut headers = HeaderMap::new();
        let query = auth
            .sign(&http::Method::GET, "/v1/orders?a=1", &mut headers, None)
            .await
            .expect("test sign must succeed")
            .expect("test query auth must yield a query string");

        let timestamp = pair(&query, "timestamp");
        let signature = pair(&query, "signature");
        assert!(!timestamp.is_empty(), "the timestamp must reach the venue");
        assert_eq!(
            query,
            format!("timestamp={timestamp}&signature={signature}")
        );
        assert!(
            !query.contains("%26"),
            "the '&' join must not be percent-encoded"
        );
        assert_eq!(
            signature,
            auth.sign_message(&format!("GET\n/v1/orders\na=1&timestamp={timestamp}"))
                .expect("test sign_message must succeed")
        );
    }

    /// `signature_header(..)` plus `timestamp_in_query(true)`: the digest goes
    /// into a header while the timestamp still has to reach the venue as a query
    /// pair. Returning `None` here would send a request with no timestamp at all.
    #[tokio::test]
    async fn hmac_signature_header_with_query_timestamp_returns_only_the_timestamp() {
        let auth = HmacAuth::new("api-key", "secret").signature_header("X-SIGNATURE");
        let mut headers = HeaderMap::new();
        let query = auth
            .sign(&http::Method::GET, "/v1/orders?a=1", &mut headers, None)
            .await
            .expect("test sign must succeed")
            .expect("the timestamp must be returned as a query pair");

        assert_eq!(query, format!("timestamp={}", pair(&query, "timestamp")));
        assert!(!query.contains("signature"));
        let signature = headers
            .get("X-SIGNATURE")
            .expect("the signature header must be set")
            .to_str()
            .expect("the signature header must be ASCII")
            .to_string();
        assert_eq!(signature.len(), 64);
        let timestamp = pair(&query, "timestamp");
        let expected_message = format!("GET\n/v1/orders\na=1&timestamp={timestamp}");
        assert_eq!(
            signature,
            auth.sign_message(&expected_message)
                .expect("test sign_message must succeed")
        );
    }

    // -----------------------------------------------------------------
    // canonical_path_and_query
    // -----------------------------------------------------------------

    /// The `Url::parse` arm wins whenever the string carries a scheme, and a
    /// scheme-looking path is then canonicalised as a URL: everything up to the
    /// first `/` after the scheme is dropped. `a:b?c=d` therefore signs `b`,
    /// while the `split_once('?')` fallback would have signed `a:b`. The two
    /// branches genuinely diverge, which is asserted explicitly so reordering
    /// them cannot pass unnoticed.
    #[test]
    fn canonical_path_and_query_url_parse_arm_drops_a_scheme_prefix() {
        assert_eq!(
            HmacAuth::canonical_path_and_query("a:b?c=d"),
            ("b".to_string(), "c=d".to_string())
        );

        let (raw_path, raw_query) = "a:b?c=d".split_once('?').expect("the fixture contains '?'");
        assert_eq!(
            (raw_path, raw_query),
            ("a:b", "c=d"),
            "the fallback would have kept `a:b`"
        );
        assert_ne!(
            HmacAuth::canonical_path_and_query("a:b?c=d"),
            (raw_path.to_string(), raw_query.to_string()),
            "the two arms must not agree, otherwise this test proves nothing"
        );

        // Absolute URLs: scheme, authority and default port are stripped.
        assert_eq!(
            HmacAuth::canonical_path_and_query("https://api.example.com/v1/orders?a=1&b=2"),
            ("/v1/orders".to_string(), "a=1&b=2".to_string())
        );
        assert_eq!(
            HmacAuth::canonical_path_and_query("http://api.example.com:8080/v1/orders"),
            ("/v1/orders".to_string(), String::new())
        );
        // WHATWG parsing already yields `/` for an empty path, so the
        // `is_empty` repair below is unreachable for http(s) URLs.
        assert_eq!(
            HmacAuth::canonical_path_and_query("https://api.example.com"),
            ("/".to_string(), String::new())
        );
        assert_eq!(
            HmacAuth::canonical_path_and_query("https://api.example.com?a=1"),
            ("/".to_string(), "a=1".to_string())
        );
    }

    /// A relative reference has no base, so `Url::parse` fails and the
    /// `split_once('?')` fallback runs. An empty path must become `/` so the
    /// signature never covers an empty first field, which venues reject as a
    /// malformed pre-image.
    #[test]
    fn canonical_path_and_query_fallback_arm_roots_an_empty_path() {
        assert_eq!(
            HmacAuth::canonical_path_and_query("/v1/orders"),
            ("/v1/orders".to_string(), String::new())
        );
        assert_eq!(
            HmacAuth::canonical_path_and_query("/v1/orders?a=1"),
            ("/v1/orders".to_string(), "a=1".to_string())
        );
        // `?` at index 0: empty raw path -> "/".
        assert_eq!(
            HmacAuth::canonical_path_and_query("?a=1"),
            ("/".to_string(), "a=1".to_string())
        );
        assert_eq!(
            HmacAuth::canonical_path_and_query(""),
            ("/".to_string(), String::new())
        );

        // FINDING: a protocol-relative reference also fails to parse without a
        // base, so a direct caller of `HmacAuth::sign` can get `//host/path`
        // signed verbatim. `RestClient` never produces such a path (it collapses
        // leading slashes), so only venue code that bypasses the REST client is
        // exposed.
        assert_eq!(
            HmacAuth::canonical_path_and_query("//evil.com/x"),
            ("//evil.com/x".to_string(), String::new())
        );
    }

    // -----------------------------------------------------------------
    // join_query
    // -----------------------------------------------------------------

    /// All four emptiness branches. The signed canonical query is what the venue
    /// recomputes, so a stray `&&` or a trailing `&` here becomes an
    /// un-verifiable signature rather than a cosmetic difference.
    #[test]
    fn join_query_covers_all_four_emptiness_combinations() {
        assert_eq!(HmacAuth::join_query("", ""), "");
        assert_eq!(HmacAuth::join_query("a=1", ""), "a=1");
        assert_eq!(HmacAuth::join_query("", "b=2"), "b=2");
        assert_eq!(HmacAuth::join_query("a=1", "b=2"), "a=1&b=2");

        // Multi-pair inputs must join with exactly one `&`.
        let joined = HmacAuth::join_query("a=1&b=2", "timestamp=3&signature=deadbeef");
        assert_eq!(joined, "a=1&b=2&timestamp=3&signature=deadbeef");
        assert!(!joined.contains("&&"));
        assert!(!joined.ends_with('&'));
    }

    // -----------------------------------------------------------------
    // merge_signing_outputs
    // -----------------------------------------------------------------

    /// A composite signer concatenates both sub-signers' query fragments and
    /// forwards at most one WebSocket payload. All query arms matter because a
    /// dropped fragment means a missing credential and a duplicated separator
    /// means a 401.
    #[test]
    fn merge_signing_outputs_concatenates_queries_and_forwards_messages() {
        // (Some, Some) / (Some, None) / (None, Some) / (None, None).
        let both = merge_signing_outputs(SigningOutput::query("a=1"), SigningOutput::query("b=2"))
            .expect("test merge must succeed");
        assert_eq!(both.query.as_deref(), Some("a=1&b=2"));
        assert!(both.message.is_none());

        let left_only =
            merge_signing_outputs(SigningOutput::query("a=1"), SigningOutput::default())
                .expect("test merge must succeed");
        assert_eq!(left_only.query.as_deref(), Some("a=1"));

        let right_only =
            merge_signing_outputs(SigningOutput::default(), SigningOutput::query("b=2"))
                .expect("test merge must succeed");
        assert_eq!(right_only.query.as_deref(), Some("b=2"));

        let neither = merge_signing_outputs(SigningOutput::default(), SigningOutput::default())
            .expect("test merge must succeed");
        assert!(neither.query.is_none());
        assert!(neither.message.is_none());

        // Identical messages coalesce; a single message passes through either way.
        let same = merge_signing_outputs(SigningOutput::message("m"), SigningOutput::message("m"))
            .expect("test merge must succeed");
        assert_eq!(same.message.as_deref(), Some("m"));
        assert!(same.query.is_none());

        let one = merge_signing_outputs(SigningOutput::message("m"), SigningOutput::default())
            .expect("test merge must succeed");
        assert_eq!(one.message.as_deref(), Some("m"));

        let other = merge_signing_outputs(SigningOutput::default(), SigningOutput::message("m"))
            .expect("test merge must succeed");
        assert_eq!(other.message.as_deref(), Some("m"));
    }

    /// Two sub-signers that disagree about the WebSocket login payload must be
    /// refused, not silently resolved. Picking one would send a login frame the
    /// venue rejects and stall the stream's private channel.
    #[test]
    fn merge_signing_outputs_rejects_conflicting_ws_payloads() {
        let err = merge_signing_outputs(SigningOutput::message("a"), SigningOutput::message("b"))
            .expect_err("conflicting WebSocket payloads must be refused");
        assert!(
            matches!(&err, TransportError::Auth { message }
                if message == "Composite authentication produced multiple WebSocket auth payloads"),
            "unexpected error: {err}"
        );
        // An auth failure is permanent: retrying the same frames cannot help.
        assert!(err.is_auth());
        assert!(!err.is_retryable());
    }

    /// The same conflict, reached through the public `CompositeAuth` API.
    #[tokio::test]
    async fn composite_auth_conflicting_ws_payloads_surface_the_typed_error() {
        let auth = CompositeAuth::new(ConflictingWsAuth("login-a"), ConflictingWsAuth("login-b"));
        let err = auth
            .sign_websocket(SigningStage::Authenticate, None, &[])
            .await
            .expect_err("two different login payloads must be refused");
        assert!(err.is_auth(), "unexpected error: {err}");

        // Non-authenticate stages build no payload at all, so there is nothing
        // to conflict over and the call must succeed.
        let none = auth
            .sign_websocket(SigningStage::Connect, None, &[])
            .await
            .expect("a non-authenticate stage must not conflict");
        assert!(none.is_none());
    }

    // -----------------------------------------------------------------
    // Header-injection and header-validity error arms
    // -----------------------------------------------------------------

    /// An API key must never be able to inject structure into a request. All
    /// three rejections below fail at signing time — before a socket is opened —
    /// which is what keeps a misconfigured venue from producing smuggled
    /// headers or mojibake credentials.
    #[tokio::test]
    async fn api_key_auth_rejects_unusable_header_names_and_values() {
        // A space is not a legal HTTP token, so this is not a header name.
        let err = ApiKeyAuth::header("bad header name", "value")
            .sign(
                &http::Method::GET,
                "/v1/orders",
                &mut HeaderMap::new(),
                None,
            )
            .await
            .expect_err("an invalid header name must be refused");
        assert!(err.is_auth(), "unexpected error: {err}");

        // CRLF would let a caller append arbitrary headers to the request.
        let err = ApiKeyAuth::header("X-API-KEY", "key\r\nX-Injected: 1")
            .sign(
                &http::Method::GET,
                "/v1/orders",
                &mut HeaderMap::new(),
                None,
            )
            .await
            .expect_err("a CRLF in a header value must be refused");
        assert!(err.is_auth(), "unexpected error: {err}");
        let err = ApiKeyAuth::header("X-API-KEY", "key\nX-Injected: 1")
            .sign(
                &http::Method::GET,
                "/v1/orders",
                &mut HeaderMap::new(),
                None,
            )
            .await
            .expect_err("an LF in a header value must be refused");
        assert!(err.is_auth(), "unexpected error: {err}");

        // `HeaderValue::from_str` rejects C0 controls and DEL but explicitly
        // ALLOWS obs-text (bytes 0x80-0xFF), so an accented key is legal and
        // must not be rejected here.
        let mut headers = HeaderMap::new();
        ApiKeyAuth::header("X-API-KEY", "k\u{00e9}y")
            .sign(&http::Method::GET, "/v1/orders", &mut headers, None)
            .await
            .expect("obs-text is a valid header value");
        assert_eq!(
            headers.get("X-API-KEY").expect("header must be set"),
            "k\u{00e9}y"
        );

        // Control characters are the values that really are refused.
        for bad in ["key\u{0000}value", "key\u{0001}value", "key\u{007f}value"] {
            let err = ApiKeyAuth::header("X-API-KEY", bad)
                .sign(
                    &http::Method::GET,
                    "/v1/orders",
                    &mut HeaderMap::new(),
                    None,
                )
                .await
                .expect_err("a control character in a header value must be refused");
            assert!(err.is_auth(), "value {bad:?}: unexpected error: {err}");
        }

        // The query placement has no validation to fail: both the name and the
        // value are percent-encoded, so a newline in a query-placed key is
        // harmless. Pinning this documents that the two placements differ in
        // strictness on purpose.
        let mut headers = HeaderMap::new();
        let query = ApiKeyAuth::query("api key", "va\nlue")
            .sign(&http::Method::GET, "/v1/orders", &mut headers, None)
            .await
            .expect("a query-placed key is always encodable")
            .expect("query placement must yield a query string");
        assert!(
            !query.contains('\n'),
            "a raw newline must never reach the URL: {query}"
        );
        assert!(
            query.contains("%0A"),
            "the newline must be percent-encoded: {query}"
        );
    }

    /// A bearer token is spliced into `Authorization: Bearer <token>`, so a
    /// token containing a newline must be refused rather than producing a second
    /// header line.
    #[tokio::test]
    async fn bearer_auth_rejects_tokens_that_could_inject_a_header() {
        let mut headers = HeaderMap::new();
        let err = BearerAuth::new("tok\nX-Injected: 1")
            .sign(&http::Method::GET, "/v1/auth/logout", &mut headers, None)
            .await
            .expect_err("a newline in a bearer token must be refused");
        assert!(err.is_auth(), "unexpected error: {err}");
        // Nothing may be written: a partially-populated header map would still
        // carry credentials onto an outgoing request.
        assert!(
            headers.is_empty(),
            "no header may be set on the failing path"
        );
    }

    /// `api_key_header` is turned into an `http::HeaderName`; a non-token name
    /// must fail before the request is built.
    #[tokio::test]
    async fn hmac_auth_rejects_an_invalid_api_key_header_name() {
        let auth = HmacAuth::new("api-key", "secret").api_key_header("bad header name");
        let err = auth
            .sign(
                &http::Method::GET,
                "/v1/orders",
                &mut HeaderMap::new(),
                None,
            )
            .await
            .expect_err("an invalid API-key header name must be refused");
        assert!(err.is_auth(), "unexpected error: {err}");
    }

    /// The API key *value* is validated with `HeaderValue::from_str`, so a key
    /// with a control character is refused instead of being sent verbatim.
    #[tokio::test]
    async fn hmac_auth_rejects_an_api_key_value_that_is_not_visible_ascii() {
        let auth = HmacAuth::new("api\nkey", "secret");
        let err = auth
            .sign(
                &http::Method::GET,
                "/v1/orders",
                &mut HeaderMap::new(),
                None,
            )
            .await
            .expect_err("an API key with a control character must be refused");
        assert!(err.is_auth(), "unexpected error: {err}");
    }

    /// `timestamp_param` only has to be a legal `HeaderName` in the
    /// `timestamp_in_query(false)` placement. With the default query placement
    /// the very same string is percent-encoded and can never fail — the branch
    /// is only reachable through the header placement.
    #[tokio::test]
    async fn hmac_auth_rejects_an_invalid_timestamp_param_when_sent_as_a_header() {
        let auth = HmacAuth::new("api-key", "secret")
            .timestamp_in_query(false)
            .timestamp_param("bad name");
        let err = auth
            .sign(
                &http::Method::GET,
                "/v1/orders",
                &mut HeaderMap::new(),
                None,
            )
            .await
            .expect_err("an invalid timestamp header name must be refused");
        assert!(err.is_auth(), "unexpected error: {err}");

        // Control: the same parameter name in the query placement is encodable.
        let query_auth = HmacAuth::new("api-key", "secret").timestamp_param("bad name");
        let query = query_auth
            .sign(
                &http::Method::GET,
                "/v1/orders",
                &mut HeaderMap::new(),
                None,
            )
            .await
            .expect("a query parameter name is always encodable")
            .expect("query placement must yield a query string");
        assert!(query.contains("bad+name="), "unexpected query: {query}");
    }

    /// A `signature_header` name that is not an HTTP token must fail after the
    /// digest is computed: the signature is computed first and only then written
    /// out, so this is the last chance to reject it.
    #[tokio::test]
    async fn hmac_auth_rejects_a_signature_header_name_that_is_not_an_http_token() {
        let auth = HmacAuth::new("api-key", "secret").signature_header("bad header name");
        let err = auth
            .sign(
                &http::Method::GET,
                "/v1/orders",
                &mut HeaderMap::new(),
                None,
            )
            .await
            .expect_err("an invalid signature header name must be refused");
        assert!(err.is_auth(), "unexpected error: {err}");
    }

    // FINDING (not tested here): `HmacAuth::sign_message`'s
    // `Err("Invalid secret key length")` arm is unreachable. `hmac` 0.13's
    // `new_from_slice` returns `Ok` for every key length — `get_der_key`
    // zero-pads short keys and hashes long ones — so that arm can never be
    // taken with SHA-256 or SHA-512. It is dead code, not a missing test.

    // -----------------------------------------------------------------
    // proptest: signature purity
    // -----------------------------------------------------------------

    /// A realistic four-line signing message built from a generated path, so the
    /// generated `\n` separators actually exercise the multi-line layout.
    fn arb_signing_message() -> impl Strategy<Value = String> {
        prop::string::string_regex("[a-zA-Z0-9_/.?&=%+-]{0,24}")
            .expect("static regex is valid")
            .prop_flat_map(|path: String| {
                prop::string::string_regex("[a-zA-Z0-9_=&%+-]{0,24}")
                    .expect("static regex is valid")
                    .prop_map(move |query: String| {
                        let mut message = String::from("POST\n");
                        message.push_str(&path);
                        message.push('\n');
                        if !query.is_empty() {
                            message.push_str(&query);
                        }
                        message.push_str("\n{\"symbol\":\"BTCUSDT\",\"side\":\"buy\"}");
                        message
                    })
            })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// A signature must be a pure function of `(secret, message)`: identical
        /// inputs give identical digests, on every client instance, every call.
        /// If it were not, a retried order would intermittently carry an
        /// unverifiable signature — the worst failure mode for a trading system,
        /// because it looks like a random venue outage rather than a bug. This
        /// uses `sign_message` directly so the wall-clock timestamp (which
        /// legitimately varies) is factored out.
        #[test]
        fn prop_hmac_signature_is_a_pure_function_of_its_inputs(
            secret_a in ".{1,64}",
            secret_b in ".{1,64}",
            message in arb_signing_message(),
        ) {
            let signer = HmacAuth::new("api-key", secret_a.clone());
            let first = signer.sign_message(&message).expect("HMAC accepts any key length");
            let second = signer.sign_message(&message).expect("HMAC accepts any key length");
            prop_assert_eq!(&first, &second);

            // An independently constructed signer with the same secret must
            // agree: nothing may be cached or derived from the instance.
            let fresh = HmacAuth::new("api-key", secret_a.clone());
            let third = fresh.sign_message(&message).expect("HMAC accepts any key length");
            prop_assert_eq!(&first, &third);

            // SHA-256 hex is 64 lowercase hex characters, always.
            prop_assert_eq!(first.len(), 64);
            prop_assert!(first.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));

            // The secret genuinely participates.
            prop_assume!(secret_a != secret_b);
            let other = HmacAuth::new("api-key", secret_b)
                .sign_message(&message)
                .expect("HMAC accepts any key length");
            prop_assert_ne!(&first, &other);

            // The two algorithm families are distinguishable by length alone, so
            // a mis-wired venue cannot be served the wrong digest width.
            let wide = HmacAuth::new("api-key", secret_a)
                .algorithm(HmacAlgorithm::Sha512)
                .sign_message(&message)
                .expect("HMAC accepts any key length");
            prop_assert_eq!(wide.len(), 128);
            prop_assert_ne!(&first, &wide);
        }
    }
}
