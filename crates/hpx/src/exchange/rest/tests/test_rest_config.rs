use super::*;

#[test]
pub(crate) fn test_rest_config() {
    let config = RestConfig::new("https://api.example.com")
        .timeout(Duration::from_secs(60))
        .user_agent("test-agent");

    assert_eq!(config.base_url, "https://api.example.com");
    assert_eq!(config.timeout, Duration::from_secs(60));
    assert_eq!(config.user_agent, "test-agent");
    assert!(config.proxy_pool.is_none());
}

#[test]
pub(crate) fn test_rest_config_proxy_pool() {
    let pool = crate::proxy_pool::ProxyPool::with_strategy(
        vec![crate::Proxy::all("http://proxy.local:8080").expect("proxy URI should parse")],
        crate::proxy_pool::ProxyPoolStrategy::StickyFailover,
    )
    .expect("proxy pool should build");

    let config = RestConfig::new("https://api.example.com").proxy_pool(pool);
    assert!(config.proxy_pool.is_some());
}

#[test]
pub(crate) fn test_is_expected_rest_miss() {
    use http::Method;

    // Conservative default: only GET 404 is expected.
    assert!(is_expected_rest_miss(
        &Method::GET,
        "/v3/order-info",
        http::StatusCode::NOT_FOUND
    ));
    // GET 400 is no longer swallowed: venues opt in via classifier.
    assert!(!is_expected_rest_miss(
        &Method::GET,
        "/v1/orders/open",
        http::StatusCode::BAD_REQUEST
    ));
    // Successful responses are not "misses" (handled by the caller's
    // `status.is_success()` branch).
    assert!(!is_expected_rest_miss(
        &Method::GET,
        "/v3/order-info",
        http::StatusCode::OK
    ));
    // GET 500 is a real anomaly.
    assert!(!is_expected_rest_miss(
        &Method::GET,
        "/v3/order-info",
        http::StatusCode::INTERNAL_SERVER_ERROR
    ));

    // Venue cancel paths are NOT expected by default ...
    assert!(!is_expected_rest_miss(
        &Method::POST,
        "/api/v3/trade/cancel-order",
        http::StatusCode::BAD_REQUEST
    ));
    // ... but an injected classifier re-enables them without touching
    // shared transport code.
    let venue: ExpectedMissClassifier = Arc::new(|method, path, status| {
        is_expected_rest_miss(method, path, status)
            || (*method == Method::POST
                && status == http::StatusCode::BAD_REQUEST
                && path.contains("cancel-order"))
    });
    assert!(classify_expected_miss(
        Some(&venue),
        &Method::POST,
        "/api/v3/trade/cancel-order",
        http::StatusCode::BAD_REQUEST
    ));
    // POST 400 on a submit path is a genuine rejection → warn.
    assert!(!classify_expected_miss(
        Some(&venue),
        &Method::POST,
        "/v1/orders",
        http::StatusCode::BAD_REQUEST
    ));
    // POST 429 (rate limit) on any path → warn.
    assert!(!classify_expected_miss(
        Some(&venue),
        &Method::POST,
        "/v1/orders",
        http::StatusCode::TOO_MANY_REQUESTS
    ));
    // No classifier falls back to the conservative default.
    assert!(!classify_expected_miss(
        None,
        &Method::POST,
        "/api/v3/trade/cancel-order",
        http::StatusCode::BAD_REQUEST
    ));
    assert!(classify_expected_miss(
        None,
        &Method::GET,
        "/v3/order-info",
        http::StatusCode::NOT_FOUND
    ));
}

#[test]
pub(crate) fn test_expected_miss_classifier_defaults_to_none() {
    let client = RestClient::new(RestConfig::new("https://api.example.com"), NoAuth)
        .expect("test must succeed");
    assert!(format!("{client:?}").contains("has_expected_miss_classifier: false"));

    let classifier: ExpectedMissClassifier = Arc::new(is_expected_rest_miss);
    let client = client.with_expected_miss_classifier(classifier);
    assert!(format!("{client:?}").contains("has_expected_miss_classifier: true"));
}

#[test]
pub(crate) fn test_build_url() {
    let config = RestConfig::new("https://api.example.com");
    let client = RestClient::new(config, NoAuth).expect("test must succeed");
    let url = |path: &str| {
        client
            .build_url_and_signing_path(path, None)
            .expect("test must succeed")
            .0
    };

    assert_eq!(url("/v1/orders"), "https://api.example.com/v1/orders");
    assert_eq!(url("v1/orders"), "https://api.example.com/v1/orders");
    assert_eq!(url("https://other.com/path"), "https://other.com/path");
}

#[test]
pub(crate) fn test_path_and_query() {
    let client = RestClient::new(RestConfig::new("https://api.example.com"), NoAuth)
        .expect("test must succeed");
    let (_url, path) = client
        .build_url_and_signing_path(
            "https://api.example.com/v1/orders?symbol=BTCUSDT&limit=5",
            None,
        )
        .expect("test must succeed");
    assert_eq!(path, "/v1/orders?symbol=BTCUSDT&limit=5");
}

#[test]
pub(crate) fn test_build_url_slash_combinations() {
    // All four slash combinations must converge on one canonical URL.
    let plain = RestClient::new(RestConfig::new("https://api.example.com"), NoAuth)
        .expect("test must succeed");
    let slashed = RestClient::new(RestConfig::new("https://api.example.com/"), NoAuth)
        .expect("test must succeed");
    let expected = "https://api.example.com/v1/orders";
    let plain_url = |p: &str| {
        plain
            .build_url_and_signing_path(p, None)
            .expect("test must succeed")
            .0
    };
    let slashed_url = |p: &str| {
        slashed
            .build_url_and_signing_path(p, None)
            .expect("test must succeed")
            .0
    };
    assert_eq!(plain_url("/v1/orders"), expected);
    assert_eq!(plain_url("v1/orders"), expected);
    assert_eq!(slashed_url("/v1/orders"), expected);
    assert_eq!(slashed_url("v1/orders"), expected);
}

/// Reference implementation of the previous two-step flow (parse the URL,
/// merge the query, then extract path+query). Used only to lock byte
/// identity of the merged single-pass builder.
pub(crate) fn legacy_path_and_query_after_append(base_url: &str, query: &str) -> String {
    let mut url = base_url.to_string();
    if !query.is_empty() {
        let mut parsed = Url::parse(&url).expect("fixture URL should parse");
        {
            let mut pairs = parsed.query_pairs_mut();
            for (key, value) in form_urlencoded::parse(query.as_bytes()) {
                pairs.append_pair(&key, &value);
            }
        }
        url = parsed.into();
    }
    let parsed = Url::parse(&url).expect("merged URL should parse");
    let mut out = parsed.path().to_string();
    if let Some(query) = parsed.query() {
        out.push('?');
        out.push_str(query);
    }
    out
}

#[test]
pub(crate) fn test_signing_path_matches_legacy_url_parse() {
    // The merged builder must produce byte-identical signing input to the
    // previous Url::parse round trip.
    let client = RestClient::new(RestConfig::new("https://api.example.com"), NoAuth)
        .expect("test must succeed");
    let cases = [
        ("/v1/orders", Some("symbol=BTCUSDT&limit=5")),
        ("/v1/orders", None),
        ("v1/account", Some("recvWindow=5000")),
        ("/v1/orders?existing=1", Some("symbol=BTCUSDT")),
        ("/", None),
    ];
    for (path, query) in cases {
        let (url, signing_path) = client
            .build_url_and_signing_path(path, query)
            .expect("test must succeed");
        let (legacy_base, _) = client
            .build_url_and_signing_path(path, None)
            .expect("test must succeed");
        let legacy = legacy_path_and_query_after_append(&legacy_base, query.unwrap_or(""));
        assert_eq!(signing_path, legacy, "signing mismatch for {path:?}");
        assert!(
            url.ends_with(signing_path.as_str()),
            "url {url} does not end with signing path {signing_path}"
        );
    }
}

#[test]
pub(crate) fn test_parse_empty_and_json_body() {
    // Empty bodies decode from a single null literal.
    let null: serde_json::Value =
        RestClient::<NoAuth>::parse_response_body(b"").expect("test must succeed");
    assert_eq!(null, serde_json::Value::Null);
    let unit: () = RestClient::<NoAuth>::parse_response_body(b"").expect("test must succeed");
    assert_eq!(unit, ());

    // Non-empty bodies take the standard single-pass path.
    #[derive(Debug, PartialEq, serde::Deserialize)]
    struct Order {
        symbol: String,
        limit: u32,
    }
    let order: Order =
        RestClient::<NoAuth>::parse_response_body(br#"{"symbol":"BTCUSDT","limit":5}"#)
            .expect("test must succeed");
    assert_eq!(order.symbol, "BTCUSDT");
    assert_eq!(order.limit, 5);
}

#[test]
pub(crate) fn test_body_bytes_preserves_content() {
    // Zero-copy handover must preserve content; only content is asserted,
    // never pointer identity or allocation details.
    #[derive(serde::Serialize)]
    struct Payload {
        symbol: &'static str,
    }
    let raw = serde_json::to_vec(&Payload { symbol: "BTCUSDT" }).expect("test must succeed");
    let body = Bytes::from(raw.clone());
    assert_eq!(&body[..], &raw[..]);
    assert_eq!(body.len(), raw.len());
    let decoded: serde_json::Value = serde_json::from_slice(&body).expect("test must succeed");
    assert_eq!(decoded["symbol"], "BTCUSDT");
}

#[derive(Clone, Default)]
pub(crate) struct RecordingAuth {
    pub(crate) path: Arc<Mutex<Option<String>>>,
    pub(crate) method: Arc<Mutex<Option<http::Method>>>,
}

#[async_trait]
impl Authentication for RecordingAuth {
    async fn sign(
        &self,
        method: &http::Method,
        path: &str,
        _headers: &mut http::HeaderMap,
        _body: Option<&[u8]>,
    ) -> TransportResult<Option<String>> {
        *self.method.lock().expect("lock poisoned") = Some(method.clone());
        *self.path.lock().expect("lock poisoned") = Some(path.to_string());
        Ok(None)
    }
}

#[tokio::test]
pub(crate) async fn test_sign_receives_path_with_business_query() {
    use std::convert::Infallible;

    use http_body_util::Full;
    use hyper::{Request, Response, body::Bytes, server::conn::http1, service::service_fn};
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("test must succeed");
    let addr = listener.local_addr().expect("test must succeed");

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(|_req: Request<hyper::body::Incoming>| async move {
                    Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"{}"))))
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    let auth = RecordingAuth::default();
    let config = RestConfig::new(format!("http://{addr}"));
    let client = RestClient::new(config, auth.clone()).expect("test must succeed");

    #[derive(Serialize)]
    struct Query {
        symbol: &'static str,
        limit: u32,
    }

    let _resp: TypedResponse<serde_json::Value> = client
        .get_with_query(
            "/v1/orders",
            &Query {
                symbol: "BTCUSDT",
                limit: 5,
            },
        )
        .await
        .expect("test must succeed");

    let signed_path = auth
        .path
        .lock()
        .expect("lock poisoned")
        .clone()
        .expect("test must succeed");
    assert!(signed_path.starts_with("/v1/orders?"));
    assert!(signed_path.contains("symbol=BTCUSDT"));
    assert!(signed_path.contains("limit=5"));
}

#[tokio::test]
pub(crate) async fn test_delete_with_query_signs_path_and_uses_delete_method() {
    use std::convert::Infallible;

    use http_body_util::Full;
    use hyper::{Request, Response, body::Bytes, server::conn::http1, service::service_fn};
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("test must succeed");
    let addr = listener.local_addr().expect("test must succeed");

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(|req: Request<hyper::body::Incoming>| async move {
                    assert_eq!(req.method(), http::Method::DELETE);
                    Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"{}"))))
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    let auth = RecordingAuth::default();
    let config = RestConfig::new(format!("http://{addr}"));
    let client = RestClient::new(config, auth.clone()).expect("test must succeed");

    #[derive(Serialize)]
    struct Query {
        symbol: &'static str,
        limit: u32,
    }

    let _resp: TypedResponse<serde_json::Value> = client
        .delete_with_query(
            "/v1/orders",
            &Query {
                symbol: "BTCUSDT",
                limit: 5,
            },
        )
        .await
        .expect("test must succeed");

    let signed_path = auth
        .path
        .lock()
        .expect("lock poisoned")
        .clone()
        .expect("test must succeed");
    let signed_method = auth
        .method
        .lock()
        .expect("lock poisoned")
        .clone()
        .expect("test must succeed");
    assert_eq!(signed_method, http::Method::DELETE);
    assert!(signed_path.starts_with("/v1/orders?"));
    assert!(signed_path.contains("symbol=BTCUSDT"));
    assert!(signed_path.contains("limit=5"));
}

#[tokio::test]
pub(crate) async fn test_patch_uses_patch_method() {
    use std::convert::Infallible;

    use http_body_util::Full;
    use hyper::{Request, Response, body::Bytes, server::conn::http1, service::service_fn};
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("test must succeed");
    let addr = listener.local_addr().expect("test must succeed");

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(|req: Request<hyper::body::Incoming>| async move {
                    assert_eq!(req.method(), http::Method::PATCH);
                    Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"{}"))))
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    let auth = RecordingAuth::default();
    let config = RestConfig::new(format!("http://{addr}"));
    let client = RestClient::new(config, auth.clone()).expect("test must succeed");

    #[derive(Serialize)]
    struct Body {
        status: &'static str,
    }

    let _resp: TypedResponse<serde_json::Value> = client
        .patch(
            "/v1/orders",
            &Body {
                status: "cancelled",
            },
        )
        .await
        .expect("test must succeed");

    let signed_method = auth
        .method
        .lock()
        .expect("lock poisoned")
        .clone()
        .expect("test must succeed");
    assert_eq!(signed_method, http::Method::PATCH);
}

#[test]
pub(crate) fn test_rate_limit_class_from_method_and_auth() {
    let anonymous =
        RestClient::new(RestConfig::new("http://127.0.0.1:1"), NoAuth).expect("test must succeed");
    assert_eq!(
        anonymous.rate_limit_class(&http::Method::GET, "/v1/markets"),
        RateLimitClass::Read
    );
    assert_eq!(
        anonymous.rate_limit_class(&http::Method::DELETE, "/v1/orders/1"),
        RateLimitClass::Read
    );

    let signed = RestClient::new(
        RestConfig::new("http://127.0.0.1:1"),
        RecordingAuth::default(),
    )
    .expect("test must succeed");
    assert_eq!(
        signed.rate_limit_class(&http::Method::GET, "/v1/account"),
        RateLimitClass::AuthenticatedRead
    );
    assert_eq!(
        signed.rate_limit_class(&http::Method::PUT, "/v1/orders/1"),
        RateLimitClass::Write
    );
    assert_eq!(
        signed.rate_limit_class(&http::Method::POST, "/v1/orders"),
        RateLimitClass::Write
    );
}

#[test]
pub(crate) fn test_default_client_budget_is_unlimited() {
    let client =
        RestClient::new(RestConfig::new("http://127.0.0.1:1"), NoAuth).expect("test must succeed");
    assert!(client.rate_limiter().is_unlimited());
}

#[test]
pub(crate) fn test_venue_classifier_overrides_builtin_derivation() {
    // A venue serving public data over POST must be able to say so.
    let classifier: RateLimitClassifier = Arc::new(|_method, path| match path {
        "/info" => RateLimitClass::Read,
        _ => RateLimitClass::Write,
    });
    let client = RestClient::new(RestConfig::new("http://127.0.0.1:1"), NoAuth)
        .expect("test must succeed")
        .with_rate_limit_classifier(classifier);

    assert_eq!(
        client.rate_limit_class(&http::Method::POST, "/info"),
        RateLimitClass::Read
    );
    assert_eq!(
        client.rate_limit_class(&http::Method::POST, "/exchange"),
        RateLimitClass::Write
    );
}

#[test]
pub(crate) fn test_with_rate_limiter_shares_one_budget_across_clients() {
    use crate::transport::rate_limit::RateLimiter;

    let limiter = Arc::new(RateLimitManager::unlimited());
    limiter.set_limiter(RateLimitClass::Write, RateLimiter::new(1, 0.001));

    let first = RestClient::new(RestConfig::new("http://127.0.0.1:1"), NoAuth)
        .expect("test must succeed")
        .with_rate_limiter(Arc::clone(&limiter));
    let second = RestClient::new(RestConfig::new("http://127.0.0.1:1"), NoAuth)
        .expect("test must succeed")
        .with_rate_limiter(Arc::clone(&limiter));

    assert!(first.rate_limiter().try_acquire(RateLimitClass::Write, 1));
    assert!(
        !second.rate_limiter().try_acquire(RateLimitClass::Write, 1),
        "the second client must observe the first client's spend"
    );
}

#[tokio::test]
pub(crate) async fn test_request_consumes_a_rate_limit_permit() {
    use std::convert::Infallible;

    use http_body_util::Full;
    use hyper::{Request, Response, body::Bytes, server::conn::http1, service::service_fn};
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;

    use crate::transport::rate_limit::RateLimiter;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("test must succeed");
    let addr = listener.local_addr().expect("test must succeed");
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(|_req: Request<hyper::body::Incoming>| async move {
                    Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"{}"))))
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    let limiter = Arc::new(RateLimitManager::unlimited());
    // One token with an effectively frozen refill: a second request would
    // have to wait ~1000s, so the single permit must be consumed exactly
    // once by the request below.
    limiter.set_limiter(RateLimitClass::Write, RateLimiter::new(1, 0.001));
    let client = RestClient::new(RestConfig::new(format!("http://{addr}")), NoAuth)
        .expect("test must succeed")
        .with_rate_limiter(Arc::clone(&limiter));

    #[derive(Serialize)]
    struct Body {
        symbol: &'static str,
    }

    let _resp: TypedResponse<serde_json::Value> = client
        .post("/v1/orders", &Body { symbol: "BTCUSDT" })
        .await
        .expect("test must succeed");
    // The single permit is gone: a further admission would need ~1000s,
    // far beyond this budget, so it must be rejected without consuming.
    assert!(
        limiter
            .acquire_timeout(RateLimitClass::Write, 1, Duration::from_millis(50))
            .await
            .is_err(),
        "the request must have consumed the only permit"
    );
}

// -----------------------------------------------------------------
// is_absolute_url: decides whether a request honours `base_prefix`
// -----------------------------------------------------------------

/// `is_absolute_url` is a bare lowercase `starts_with`, so *scheme case*
/// alone decides whether a request is sent to the configured venue or to
/// whatever host the caller string names. Pinning the case sensitivity
/// means a future "helpfully" lowercasing the input cannot quietly move
/// order traffic to a different host.
#[test]
pub(crate) fn is_absolute_url_is_case_sensitive_and_scheme_limited() {
    assert!(RestClient::<NoAuth>::is_absolute_url("http://x"));
    assert!(RestClient::<NoAuth>::is_absolute_url("https://x"));
    // Upper-case schemes are NOT recognised as absolute, so they fall into
    // the relative branch and get `base_prefix` glued in front of them.
    assert!(!RestClient::<NoAuth>::is_absolute_url("HTTP://x"));
    assert!(!RestClient::<NoAuth>::is_absolute_url("HTTPS://x"));
    assert!(!RestClient::<NoAuth>::is_absolute_url("ftp://x"));
    assert!(!RestClient::<NoAuth>::is_absolute_url("/x"));
    assert!(!RestClient::<NoAuth>::is_absolute_url("x"));
    assert!(!RestClient::<NoAuth>::is_absolute_url(""));
}

// -----------------------------------------------------------------
// append_raw_query: joins the signer's query onto the request URL
// -----------------------------------------------------------------

/// The signer hands back a raw (already percent-encoded) query and this
/// function glues it onto the URL. Every row asserts the two properties the
/// venue parser depends on: the URL never contains a `??` and never ends on
/// a dangling separator. A `?a=1?signature=..` URL makes the exchange read a
/// different query than the one that was signed, i.e. an instant 401.
#[test]
pub(crate) fn append_raw_query_joins_with_never_dangling_separators() {
    const HOST: &str = "https://api.example.com/v1/orders";
    let cases: [(String, &str, String); 10] = [
        // No existing query -> the first separator is `?`.
        (
            HOST.to_string(),
            "symbol=BTCUSDT",
            format!("{HOST}?symbol=BTCUSDT"),
        ),
        // Existing query -> `&`.
        (
            format!("{HOST}?a=1"),
            "signature=deadbeef",
            format!("{HOST}?a=1&signature=deadbeef"),
        ),
        // One leading `?` from the signer is stripped.
        (
            HOST.to_string(),
            "?symbol=BTCUSDT",
            format!("{HOST}?symbol=BTCUSDT"),
        ),
        // Several leading `?` are all stripped (`trim_start_matches`).
        (
            HOST.to_string(),
            "??symbol=BTCUSDT",
            format!("{HOST}?symbol=BTCUSDT"),
        ),
        // An empty query is a no-op: no separator is appended.
        (HOST.to_string(), "", HOST.to_string()),
        // A query that is only `?` (or several) is a no-op too.
        (HOST.to_string(), "?", HOST.to_string()),
        (HOST.to_string(), "??", HOST.to_string()),
        // The existing query may already contain `&`; the join adds one more.
        (
            format!("{HOST}?a=1&b=2"),
            "signature=deadbeef",
            format!("{HOST}?a=1&b=2&signature=deadbeef"),
        ),
        // The signer query may already contain `&` (timestamp + signature).
        (
            HOST.to_string(),
            "timestamp=1&signature=deadbeef",
            format!("{HOST}?timestamp=1&signature=deadbeef"),
        ),
        // Existing query plus a signer query that itself starts with `?`.
        (
            format!("{HOST}?a=1"),
            "?signature=deadbeef",
            format!("{HOST}?a=1&signature=deadbeef"),
        ),
    ];
    for (url, query, expected) in cases {
        let mut actual = url.clone();
        RestClient::<NoAuth>::append_raw_query(&mut actual, query);
        assert_eq!(actual, expected, "append_raw_query({url:?}, {query:?})");
        assert!(!actual.contains("??"), "double '?' in {actual}");
        assert!(!actual.ends_with('?'), "trailing '?' in {actual}");
        assert!(!actual.ends_with('&'), "trailing '&' in {actual}");
    }
}

/// A `base_url` that itself carries a query is accepted by `RestClient::new`
/// (`Url::parse` succeeds) but silently corrupts every request, because the
/// relative branch only *appends* to the prefix. Documenting the real
/// behaviour here is the guard against someone assuming `base_url` is
/// validated more strictly than it is: this URL is malformed enough that
/// the path ends up inside the query.
#[test]
pub(crate) fn append_raw_query_with_a_query_bearing_base_url_produces_a_malformed_url() {
    let client = RestClient::new(RestConfig::new("https://api.example.com?region=eu"), NoAuth)
        .expect("test must succeed");
    let (mut url, signing_path) = client
        .build_url_and_signing_path("/v1/orders", None)
        .expect("test must succeed");
    assert_eq!(signing_path, "/v1/orders");
    assert_eq!(url, "https://api.example.com?region=eu/v1/orders");

    // Signing appends with `&` because the URL already contains a `?`.
    RestClient::<NoAuth>::append_raw_query(&mut url, "signature=deadbeef");
    assert_eq!(
        url,
        "https://api.example.com?region=eu/v1/orders&signature=deadbeef"
    );
}

// -----------------------------------------------------------------
// build_absolute_url_and_signing_path
// -----------------------------------------------------------------

/// A bare origin has no explicit path, yet the signer must still see a
/// non-empty path or every venue rejects the signature. WHATWG parsing
/// already yields `/`, so the `is_empty` repair below is unreachable for
/// http(s) URLs — pinned so the normalisation cannot drift.
#[test]
pub(crate) fn build_absolute_url_and_signing_path_uses_root_for_a_bare_origin() {
    let (url, signing_path) =
        RestClient::<NoAuth>::build_absolute_url_and_signing_path("https://api.example.com", "")
            .expect("test must succeed");
    assert_eq!(signing_path, "/");
    // With no business query the input is returned byte-for-byte so the
    // request URL is never re-normalised behind the caller's back.
    assert_eq!(url, "https://api.example.com");

    // A query-only absolute URL still signs `/` + `?query`.
    let (url, signing_path) = RestClient::<NoAuth>::build_absolute_url_and_signing_path(
        "https://api.example.com?a=1",
        "",
    )
    .expect("test must succeed");
    assert_eq!(signing_path, "/?a=1");
    assert_eq!(url, "https://api.example.com?a=1");
}

/// An absolute `http(s)://` input that `Url::parse` rejects must fail the
/// whole request up front rather than be sent as a relative path. Both the
/// empty-query and the with-query arms are covered.
#[test]
pub(crate) fn build_absolute_url_and_signing_path_rejects_unparseable_absolute_urls() {
    for query in ["", "b=2"] {
        let err = RestClient::<NoAuth>::build_absolute_url_and_signing_path("http://[", query)
            .expect_err("an unterminated IPv6 host must not parse");
        assert!(
            matches!(&err, TransportError::Config { message }
                if message.starts_with("Invalid URL: ")),
            "expected an `Invalid URL` config error, got {err}"
        );
    }
}

/// Without a business query the absolute branch must not round-trip the URL
/// through `Url::parse` for the *return value*: normalisation would change
/// bytes the caller handed us (percent-encoding, default ports, casing) and
/// the signature would then no longer match what is on the wire.
#[test]
pub(crate) fn build_absolute_url_and_signing_path_returns_absolute_input_byte_identical() {
    let raw = "http://EXAMPLE.com:80/v1/Orders?A=%20&b=1";
    let (url, signing_path) = RestClient::<NoAuth>::build_absolute_url_and_signing_path(raw, "")
        .expect("test must succeed");
    assert_eq!(url, raw);
    // The signing path still comes from the parser (host, default port and
    // the explicit scheme stripped).
    assert_eq!(signing_path, "/v1/Orders?A=%20&b=1");
}

/// With a business query the two query sets are merged through
/// `query_pairs_mut`, so both the caller's parameters and the signer's
/// parameters must survive into the URL that is finally sent.
#[test]
pub(crate) fn build_absolute_url_and_signing_path_merges_business_and_existing_params() {
    let (url, signing_path) = RestClient::<NoAuth>::build_absolute_url_and_signing_path(
        "https://api.example.com/v1/orders?symbol=BTCUSDT",
        "recvWindow=5000",
    )
    .expect("test must succeed");

    assert_eq!(
        url,
        "https://api.example.com/v1/orders?symbol=BTCUSDT&recvWindow=5000"
    );
    assert_eq!(signing_path, "/v1/orders?symbol=BTCUSDT&recvWindow=5000");

    let parsed = Url::parse(&url).expect("merged URL must still parse");
    let pairs: Vec<(String, String)> =
        form_urlencoded::parse(parsed.query().unwrap_or_default().as_bytes())
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
    assert!(pairs.contains(&("symbol".to_string(), "BTCUSDT".to_string())));
    assert!(pairs.contains(&("recvWindow".to_string(), "5000".to_string())));
}

// -----------------------------------------------------------------
// build_url_and_signing_path
// -----------------------------------------------------------------

/// Relative-path assembly: embedded query first, business query second,
/// and a business query that arrives with a stray leading `?` must behave
/// exactly like one without. If the join picked `?` a second time the
/// venue would parse a different query than the signer hashed.
#[test]
pub(crate) fn build_url_and_signing_path_relative_variants() {
    let client = RestClient::new(RestConfig::new("https://api.example.com"), NoAuth)
        .expect("test must succeed");
    let build = |path: &str, query: Option<&str>| {
        client
            .build_url_and_signing_path(path, query)
            .expect("relative build cannot fail")
    };

    // Plain relative path, with and without the leading slash.
    assert_eq!(
        build("/v1/orders", None),
        (
            "https://api.example.com/v1/orders".to_string(),
            "/v1/orders".to_string()
        )
    );
    assert_eq!(
        build("v1/orders", None),
        (
            "https://api.example.com/v1/orders".to_string(),
            "/v1/orders".to_string()
        )
    );

    // Query embedded in the path only.
    assert_eq!(
        build("/v1/orders?symbol=BTCUSDT&limit=5", None),
        (
            "https://api.example.com/v1/orders?symbol=BTCUSDT&limit=5".to_string(),
            "/v1/orders?symbol=BTCUSDT&limit=5".to_string()
        )
    );

    // Both sources present: embedded first, then `&`, then the business query.
    assert_eq!(
        build("/v1/orders?a=1", Some("b=2")),
        (
            "https://api.example.com/v1/orders?a=1&b=2".to_string(),
            "/v1/orders?a=1&b=2".to_string()
        )
    );

    // A business query carrying a leading `?` must not produce `?&`/`??`.
    assert_eq!(
        build("/v1/orders", Some("?b=2")),
        build("/v1/orders", Some("b=2"))
    );
    assert_eq!(
        build("/v1/orders?a=1", Some("?b=2")),
        (
            "https://api.example.com/v1/orders?a=1&b=2".to_string(),
            "/v1/orders?a=1&b=2".to_string()
        )
    );

    // A business query that is only `?` is treated as absent.
    assert_eq!(build("/v1/orders", Some("?")), build("/v1/orders", None));
}

/// Every leading slash is collapsed to a single `/`, so a venue path typed
/// with stray slashes still signs and requests the same resource. Without
/// this, `///v1/orders` would be a *different* endpoint to most venues.
#[test]
pub(crate) fn build_url_and_signing_path_collapses_leading_slashes() {
    let client = RestClient::new(RestConfig::new("https://api.example.com"), NoAuth)
        .expect("test must succeed");
    let expected = (
        "https://api.example.com/v1/x".to_string(),
        "/v1/x".to_string(),
    );
    for path in ["/v1/x", "//v1/x", "///v1/x", "/////////v1/x", "v1/x"] {
        assert_eq!(
            client
                .build_url_and_signing_path(path, None)
                .expect("test must succeed"),
            expected,
            "leading slashes must collapse for {path:?}"
        );
    }
}

/// SECURITY-RELEVANT: a protocol-relative path must stay *relative*.
///
/// `"//evil.com/x"` is not `http://`-prefixed, so it takes the relative
/// branch and becomes `<base_prefix>/evil.com/x`. If it were ever handed to
/// `Url::parse` as a base-relative reference it would resolve to
/// `https://evil.com/x` — signed orders and API keys delivered to an
/// attacker-controlled host. This is the single most important invariant in
/// the file, so it is asserted three ways.
#[test]
pub(crate) fn build_url_and_signing_path_keeps_protocol_relative_paths_on_the_configured_host() {
    let client = RestClient::new(RestConfig::new("https://api.example.com"), NoAuth)
        .expect("test must succeed");

    // It must not be classified as absolute.
    assert!(!RestClient::<NoAuth>::is_absolute_url("//evil.com/x"));

    let (url, signing_path) = client
        .build_url_and_signing_path("//evil.com/x", None)
        .expect("test must succeed");
    assert_eq!(signing_path, "/evil.com/x");
    assert_eq!(url, "https://api.example.com/evil.com/x");
    assert!(url.starts_with(&client.base_prefix));

    // The authority of the produced URL is still the configured venue.
    let parsed = Url::parse(&url).expect("test must succeed");
    assert_eq!(parsed.host_str(), Some("api.example.com"));
    assert_eq!(parsed.path(), "/evil.com/x");

    // The same holds with a query attached.
    let (url, signing_path) = client
        .build_url_and_signing_path("//evil.com/x", Some("a=1"))
        .expect("test must succeed");
    assert_eq!(signing_path, "/evil.com/x?a=1");
    let parsed = Url::parse(&url).expect("test must succeed");
    assert_eq!(parsed.host_str(), Some("api.example.com"));
    assert_eq!(parsed.query(), Some("a=1"));
}

/// `path.find('?')` can land on index 0, i.e. a path that is *only* a
/// query. The empty path part must become `/` so the signature never covers
/// an empty first field, which every venue rejects as malformed.
#[test]
pub(crate) fn build_url_and_signing_path_handles_a_query_at_index_zero() {
    let client = RestClient::new(RestConfig::new("https://api.example.com"), NoAuth)
        .expect("test must succeed");
    let (url, signing_path) = client
        .build_url_and_signing_path("?a=1", None)
        .expect("test must succeed");
    assert_eq!(signing_path, "/?a=1");
    assert_eq!(url, "https://api.example.com/?a=1");

    // The empty path also normalises to `/`.
    let (url, signing_path) = client
        .build_url_and_signing_path("", None)
        .expect("test must succeed");
    assert_eq!(signing_path, "/");
    assert_eq!(url, "https://api.example.com/");
}

/// FINDING (pinned, not fixed): a fragment survives into the signing path.
///
/// `"/v1/x#frag"` is assembled as the relative path `v1/x#frag`, so the HMAC
/// covers `/v1/x#frag`. The HTTP client, however, parses that string as a
/// URL and sends only `/v1/x` — the fragment is client-side by definition —
/// so the venue recomputes the signature over different bytes and answers
/// 401. The request never leaves authenticated. A fragment must therefore
/// never reach a signing path; if this test ever needs changing, the fix
/// belongs in `build_url_and_signing_path`, not in the assertion.
#[test]
pub(crate) fn build_url_and_signing_path_lets_a_fragment_into_the_signing_path() {
    let client = RestClient::new(RestConfig::new("https://api.example.com"), NoAuth)
        .expect("test must succeed");
    let (url, signing_path) = client
        .build_url_and_signing_path("/v1/x#frag", None)
        .expect("test must succeed");
    assert_eq!(signing_path, "/v1/x#frag");
    assert_eq!(url, "https://api.example.com/v1/x#frag");

    // Proof of the mismatch: the wire path is the fragment-stripped one.
    let parsed = Url::parse(&url).expect("test must succeed");
    assert_eq!(parsed.path(), "/v1/x");
    assert_eq!(parsed.fragment(), Some("frag"));
    assert_ne!(
        parsed.path(),
        signing_path,
        "signed bytes and sent bytes must not diverge"
    );
}

/// Arbitrary caller-supplied relative request path.
///
/// Filtered to exclude `http://` / `https://` prefixes: those inputs
/// legitimately take the absolute-URL branch, which bypasses `base_prefix`
/// by design. The invariant under test is specifically about the pure-string
/// relative assembly that runs on every order-path request.
pub(crate) fn arb_relative_path() -> impl Strategy<Value = String> {
    prop::string::string_regex("[a-zA-Z0-9_/.?#:&=%+-]{0,24}")
        .expect("static regex is valid")
        .prop_filter("not an absolute URL", |p: &String| {
            !p.starts_with("http://") && !p.starts_with("https://")
        })
}
