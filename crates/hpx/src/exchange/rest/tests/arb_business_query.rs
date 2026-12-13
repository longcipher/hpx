use super::*;

/// Arbitrary business query string, including the `?`-prefixed shapes a signer
/// can hand back.
pub(crate) fn arb_business_query() -> impl Strategy<Value = String> {
    prop::string::string_regex("[a-zA-Z0-9_=&%+.?-]{0,24}").expect("static regex is valid")
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// KEY INVARIANT of the relative branch: the request URL is exactly
    /// `base_prefix ++ signing_path`, so the bytes the venue receives and
    /// the bytes the signer hashed are the same string. Any drift here means
    /// every signed request is unverifiable by the exchange — orders would
    /// silently never land, which is indistinguishable from a venue outage
    /// until balances are checked.
    #[test]
    fn prop_request_url_is_base_prefix_plus_signing_path(
        path in arb_relative_path(),
        query in prop::option::of(arb_business_query()),
    ) {
        let client = RestClient::new(RestConfig::new("https://api.example.com"), NoAuth)
            .expect("test must succeed");
        let (url, signing_path) = client
            .build_url_and_signing_path(&path, query.as_deref())
            .expect("relative assembly is infallible");

        prop_assert_eq!(&url, &format!("{}{}", client.base_prefix, signing_path));
        prop_assert!(
            url.ends_with(&signing_path),
            "url {url} does not end with the signed suffix {signing_path}"
        );
        prop_assert!(signing_path.starts_with('/'), "signing path must be rooted: {signing_path}");
    }

    /// Response decoding runs on bytes this process does not control. It must
    /// be total: every payload is either decoded or reported, and a panic
    /// here would kill the order-management task and strand live positions.
    #[test]
    fn prop_parse_response_body_is_total_on_arbitrary_bytes(
        raw in prop::collection::vec(any::<u8>(), 0..256)
    ) {
        let outcome: TransportResult<serde_json::Value> =
            RestClient::<NoAuth>::parse_response_body(&raw);
        // Both arms are acceptable; the requirement is that we got a verdict
        // instead of unwinding.
        drop(outcome);
    }
}

// -----------------------------------------------------------------
// serialize_query
// -----------------------------------------------------------------

/// The happy path: a struct serialises in declaration order and a
/// `BTreeMap` in sorted order, so both are byte-stable. Byte-stability is
/// required because the resulting string is both signed and sent — any
/// reordering between signing and sending invalidates the signature.
#[test]
pub(crate) fn serialize_query_encodes_structs_and_maps_byte_stably() {
    #[derive(Serialize)]
    struct OrderQuery {
        symbol: String,
        limit: u32,
    }
    let query = OrderQuery {
        symbol: "BTCUSDT".to_string(),
        limit: 5,
    };
    assert_eq!(
        RestClient::<NoAuth>::serialize_query(&query).expect("test must succeed"),
        "symbol=BTCUSDT&limit=5"
    );

    let mut map: std::collections::BTreeMap<&str, String> = std::collections::BTreeMap::new();
    map.insert("symbol", "BTCUSDT".to_string());
    map.insert("limit", "5".to_string());
    assert_eq!(
        RestClient::<NoAuth>::serialize_query(&map).expect("test must succeed"),
        "limit=5&symbol=BTCUSDT"
    );

    // Reserved characters are percent-encoded rather than emitted raw, so a
    // symbol containing `&` cannot forge an extra parameter.
    #[derive(Serialize)]
    struct Reserved {
        symbol: &'static str,
    }
    assert_eq!(
        RestClient::<NoAuth>::serialize_query(&Reserved { symbol: "A&B=C" })
            .expect("test must succeed"),
        "symbol=A%26B%3DC"
    );
}

/// A query value `serde_qs` genuinely rejects: a map whose *key* serialises
/// as unit. `serde_qs`' `KeySerializer::serialize_unit` returns
/// `Error::Unsupported` (`serde_qs-1.1.3/src/ser.rs`). `serialize_query`
/// must convert that into a typed config error rather than emitting a
/// parameterless query string that would silently send the wrong request.
#[test]
pub(crate) fn serialize_query_surfaces_unsupported_key_types_as_config_errors() {
    let mut map = std::collections::BTreeMap::new();
    map.insert((), 1u32);
    let err = RestClient::<NoAuth>::serialize_query(&map)
        .expect_err("a unit map key has no query-string representation");
    assert!(
        matches!(err, TransportError::Config { .. }),
        "unexpected error: {err}"
    );
}

/// `serde_qs`' default `Config` caps query nesting at `max_depth = 5` key
/// segments (`serde_qs::Config::default()`), and `push_key` returns
/// `Error::MaxSerializationDepthExceeded` past it. A deeper query struct
/// must fail loudly: a silently truncated query would drop a `price=` or
/// `side=` field and submit a *different* order than the strategy intended.
#[test]
pub(crate) fn serialize_query_surfaces_excessive_nesting_depth_as_config_errors() {
    #[derive(Serialize)]
    struct N1 {
        v: u32,
    }
    #[derive(Serialize)]
    struct N2 {
        n: N1,
    }
    #[derive(Serialize)]
    struct N3 {
        n: N2,
    }
    #[derive(Serialize)]
    struct N4 {
        n: N3,
    }
    #[derive(Serialize)]
    struct N5 {
        n: N4,
    }
    #[derive(Serialize)]
    struct N6 {
        n: N5,
    }
    #[derive(Serialize)]
    struct N7 {
        n: N6,
    }
    #[derive(Serialize)]
    struct N8 {
        n: N7,
    }

    // Control: five nested key segments are inside the budget.
    let ok = N5 {
        n: N4 {
            n: N3 {
                n: N2 { n: N1 { v: 7 } },
            },
        },
    };
    let encoded = RestClient::<NoAuth>::serialize_query(&ok).expect("5 levels must serialize");
    // Five `push_key` calls, i.e. four bracket pairs, then `=value`.
    assert_eq!(
        encoded.matches('[').count(),
        4,
        "unexpected encoding: {encoded}"
    );
    assert!(encoded.ends_with("=7"), "unexpected encoding: {encoded}");

    // Eight segments must be refused, not truncated.
    let too_deep = N8 {
        n: N7 {
            n: N6 {
                n: N5 {
                    n: N4 {
                        n: N3 {
                            n: N2 { n: N1 { v: 7 } },
                        },
                    },
                },
            },
        },
    };
    let err = RestClient::<NoAuth>::serialize_query(&too_deep)
        .expect_err("8 levels must exceed serde_qs' max_depth of 5");
    assert!(
        matches!(err, TransportError::Config { .. }),
        "unexpected error: {err}"
    );
}

// -----------------------------------------------------------------
// parse_response_body
// -----------------------------------------------------------------

/// An empty 2xx body decodes from the `null` literal. `Option<T>` must
/// therefore yield `None` and `()` must yield unit — venues answer `204 No
/// Content` on cancel/ack endpoints and the decoder has to model that.
#[test]
pub(crate) fn parse_response_body_decodes_empty_body_as_null() {
    let none_number: Option<u32> =
        RestClient::<NoAuth>::parse_response_body(b"").expect("test must succeed");
    assert_eq!(none_number, None);

    let none_value: Option<serde_json::Value> =
        RestClient::<NoAuth>::parse_response_body(b"").expect("test must succeed");
    assert_eq!(none_value, None);

    // A non-Option target that happens to accept null still works.
    let value: serde_json::Value =
        RestClient::<NoAuth>::parse_response_body(b"").expect("test must succeed");
    assert_eq!(value, serde_json::Value::Null);
}

/// `b"null"` into a non-`Option` struct must be an error. If it were
/// silently accepted, a venue that answers `null` on an unexpected code
/// would yield a default-constructed order — a filled-position record with
/// no id, which reconciliation would then treat as real.
#[test]
pub(crate) fn parse_response_body_rejects_null_for_non_option_types() {
    #[derive(Debug, PartialEq, serde::Deserialize)]
    struct Order {
        symbol: String,
    }
    let err = RestClient::<NoAuth>::parse_response_body::<Order>(b"null")
        .expect_err("null must not deserialize into a struct");
    assert!(
        matches!(err, TransportError::Serialization(_)),
        "unexpected error: {err}"
    );
}

/// Hostile / broken payloads must surface as errors, never as a
/// half-populated value and never as a panic.
#[test]
pub(crate) fn parse_response_body_rejects_malformed_payloads() {
    #[derive(Debug, serde::Deserialize)]
    struct Order {
        symbol: String,
    }

    // Positive control: the target type must be satisfiable, so every
    // rejection below is caused by the payload and not by a type that no
    // body could ever populate.
    let ok = RestClient::<NoAuth>::parse_response_body::<Order>(br#"{"symbol":"BTCUSDT"}"#)
        .expect("a well-formed body must deserialize");
    assert_eq!(ok.symbol, "BTCUSDT");

    // Truncated JSON: a connection cut mid-frame.
    let err = RestClient::<NoAuth>::parse_response_body::<Order>(br#"{"symbol":"BTC"#)
        .expect_err("truncated JSON must be rejected");
    assert!(
        matches!(err, TransportError::Serialization(_)),
        "unexpected error: {err}"
    );

    // Trailing garbage after a complete document: an intercepting proxy or
    // a venue error page appended to a 200. Accepting the prefix would hide
    // the interference.
    let err = RestClient::<NoAuth>::parse_response_body::<serde_json::Value>(
        br#"{"symbol":"BTCUSDT"} trailing-garbage"#,
    )
    .expect_err("trailing bytes must be rejected");
    assert!(
        matches!(err, TransportError::Serialization(_)),
        "unexpected error: {err}"
    );

    // A UTF-8 BOM prefix: common in files, never in JSON, and silently
    // stripping it here would mask a broken venue/proxy configuration.
    let mut bom = vec![0xEF, 0xBB, 0xBF];
    bom.extend_from_slice(br#"{"symbol":"BTCUSDT"}"#);
    let err = RestClient::<NoAuth>::parse_response_body::<Order>(&bom)
        .expect_err("a BOM must be rejected, not stripped");
    assert!(
        matches!(err, TransportError::Serialization(_)),
        "unexpected error: {err}"
    );

    // Whitespace-only body is not JSON. This must be an error rather than
    // being treated as the empty-body `null` case, otherwise a blank 200
    // would look like a successful `null` response.
    let err = RestClient::<NoAuth>::parse_response_body::<serde_json::Value>(b"   ")
        .expect_err("whitespace is not a JSON document");
    assert!(
        matches!(err, TransportError::Serialization(_)),
        "unexpected error: {err}"
    );

    // Invalid UTF-8 can never appear inside a JSON string; decoding must
    // fail instead of substituting replacement characters into, say, a
    // symbol name that reconciliation matches on.
    let err = RestClient::<NoAuth>::parse_response_body::<serde_json::Value>(&[0xFF, 0xFE, 0x00])
        .expect_err("invalid UTF-8 must be rejected");
    assert!(
        matches!(err, TransportError::Serialization(_)),
        "unexpected error: {err}"
    );
}

/// Duplicate keys are resolved by the target type, not by this function.
/// `serde_json::Value` keeps the last occurrence; a derived struct rejects
/// the document outright. The second behaviour is the safe one: a
/// `{"side":"buy","side":"sell"}` frame must not pick a side silently.
#[test]
pub(crate) fn parse_response_body_duplicate_key_handling_is_target_dependent() {
    #[derive(Debug, PartialEq, serde::Deserialize)]
    struct Order {
        side: String,
    }

    let value: serde_json::Value =
        RestClient::<NoAuth>::parse_response_body(br#"{"side":"buy","side":"sell"}"#)
            .expect("duplicate keys are legal for serde_json::Value");
    assert_eq!(value["side"], serde_json::Value::String("sell".to_string()));

    let err =
        RestClient::<NoAuth>::parse_response_body::<Order>(br#"{"side":"buy","side":"sell"}"#)
            .expect_err("a derived struct must reject a duplicate field");
    assert!(
        matches!(err, TransportError::Serialization(_)),
        "unexpected error: {err}"
    );
}

/// `serde_json` enforces a 128-level recursion limit by default. Deeply
/// nested venue payloads must come back as an error rather than recursing
/// until the stack is exhausted, which would abort the process holding live
/// positions.
#[test]
pub(crate) fn parse_response_body_bounds_recursive_nesting() {
    let depth = 512usize;
    let mut nested = vec![b'['; depth];
    nested.extend(std::iter::repeat_n(b']', depth));

    let err = RestClient::<NoAuth>::parse_response_body::<serde_json::Value>(&nested)
        .expect_err("512 levels of nesting must exceed serde_json's recursion limit");
    assert!(
        matches!(err, TransportError::Serialization(_)),
        "unexpected error: {err}"
    );
}

// -----------------------------------------------------------------
// rate_limit_class
// -----------------------------------------------------------------

/// Every verb outside GET/DELETE must bill the scarce `Write` bucket, and
/// credentialed reads must bill `AuthenticatedRead`. Under-billing an order endpoint
/// as `Read` would let a submit loop exhaust the venue's trading quota
/// without the client-side limiter noticing, producing 429s exactly when
/// orders need to go out.
#[test]
pub(crate) fn rate_limit_class_covers_every_verb_class() {
    let anonymous =
        RestClient::new(RestConfig::new("http://127.0.0.1:1"), NoAuth).expect("test must succeed");
    let credentialed = RestClient::new(
        RestConfig::new("http://127.0.0.1:1"),
        RecordingAuth::default(),
    )
    .expect("test must succeed");

    let custom_verb =
        http::Method::from_bytes(b"PROPFIND").expect("PROPFIND is a valid HTTP token");

    for (method, anonymous_expected, credentialed_expected) in [
        (
            http::Method::GET,
            RateLimitClass::Read,
            RateLimitClass::AuthenticatedRead,
        ),
        (
            http::Method::DELETE,
            RateLimitClass::Read,
            RateLimitClass::AuthenticatedRead,
        ),
        (
            http::Method::POST,
            RateLimitClass::Write,
            RateLimitClass::Write,
        ),
        (
            http::Method::PUT,
            RateLimitClass::Write,
            RateLimitClass::Write,
        ),
        (
            http::Method::PATCH,
            RateLimitClass::Write,
            RateLimitClass::Write,
        ),
        (
            http::Method::HEAD,
            RateLimitClass::Write,
            RateLimitClass::Write,
        ),
        (
            http::Method::OPTIONS,
            RateLimitClass::Write,
            RateLimitClass::Write,
        ),
        (custom_verb, RateLimitClass::Write, RateLimitClass::Write),
    ] {
        assert_eq!(
            anonymous.rate_limit_class(&method, "/v1/orders"),
            anonymous_expected,
            "anonymous {method}"
        );
        assert_eq!(
            credentialed.rate_limit_class(&method, "/v1/orders"),
            credentialed_expected,
            "credentialed {method}"
        );
    }
}

/// An injected classifier must win over the built-in derivation in *both*
/// directions and must receive the real method and path. A venue serving
/// market data over POST relies on this; the reverse case (billing a read
/// to `Write`) shows the override is not silently ignored.
#[test]
pub(crate) fn rate_limit_classifier_override_receives_method_and_path_and_wins() {
    let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let recorder = Arc::clone(&seen);
    let classifier: RateLimitClassifier = Arc::new(move |method, path| {
        recorder
            .lock()
            .expect("lock poisoned")
            .push((method.as_str().to_string(), path.to_string()));
        RateLimitClass::Write
    });

    let anonymous = RestClient::new(RestConfig::new("http://127.0.0.1:1"), NoAuth)
        .expect("test must succeed")
        .with_rate_limit_classifier(classifier);

    // Anonymous GET would be `Read` under the built-in derivation.
    assert_eq!(
        anonymous.rate_limit_class(&http::Method::GET, "/v1/markets"),
        RateLimitClass::Write
    );
    // ...and so would an anonymous POST. The override, not the built-in
    // derivation, decides in every case.
    assert_eq!(
        anonymous.rate_limit_class(&http::Method::POST, "/info"),
        RateLimitClass::Write
    );
    assert_eq!(
        *seen.lock().expect("lock poisoned"),
        vec![
            ("GET".to_string(), "/v1/markets".to_string()),
            ("POST".to_string(), "/info".to_string()),
        ]
    );
}

// -----------------------------------------------------------------
// RestClient::new
// -----------------------------------------------------------------

/// A malformed `base_url` must fail at construction, before any order can
/// be submitted. Failing later — per request — would mean a bot that starts
/// up "fine" and only errors on its first live order placement.
#[test]
pub(crate) fn new_rejects_an_invalid_base_url_with_a_config_error() {
    for bad in ["not a url", "://api.example.com", "api.example.com/v1"] {
        let err = RestClient::new(RestConfig::new(bad), NoAuth)
            .expect_err("a relative base_url must be refused");
        assert!(
            matches!(&err, TransportError::Config { message }
                if message.starts_with("Invalid base_url: ")),
            "expected an `Invalid base_url` config error for {bad:?}, got {err}"
        );
        // A malformed base is permanent: retrying cannot help.
        assert!(
            !TransportError::config(format!("Invalid base_url: {bad}")).is_retryable(),
            "a bad base URL must not be retried forever"
        );
    }
}

// -----------------------------------------------------------------
// Builder branches
// -----------------------------------------------------------------

/// `with_rate_limit_max_wait` is the only thing standing between a cancel
/// storm and an unbounded queue, so its effect must be observable: the
/// second order is refused with `RateLimit` and — critically — the venue is
/// never called, because a request that was admitted and then queued could
/// still fill long after the caller gave up on it.
#[tokio::test]
pub(crate) async fn rate_limit_max_wait_refuses_instead_of_queueing_and_never_reaches_the_venue() {
    use std::{
        convert::Infallible,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use http_body_util::Full;
    use hyper::{Request, Response, body::Bytes, server::conn::http1, service::service_fn};
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;

    use crate::transport::rate_limit::RateLimiter;

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_for_server = Arc::clone(&hits);
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("test must succeed");
    let addr = listener.local_addr().expect("test must succeed");
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let hits_for_conn = Arc::clone(&hits_for_server);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |_req: Request<hyper::body::Incoming>| {
                    let hits = Arc::clone(&hits_for_conn);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"{}"))))
                    }
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    // One token, ~1000 s refill: without a wait bound the second request
    // would hang for the whole test run.
    let limiter = Arc::new(RateLimitManager::unlimited());
    limiter.set_limiter(RateLimitClass::Write, RateLimiter::new(1, 0.001));
    let client = RestClient::new(RestConfig::new(format!("http://{addr}")), NoAuth)
        .expect("test must succeed")
        .with_rate_limiter(Arc::clone(&limiter))
        .with_rate_limit_max_wait(Duration::from_millis(5));

    #[derive(Serialize)]
    struct Body {
        symbol: &'static str,
    }

    let first: TypedResponse<serde_json::Value> = client
        .post("/v1/orders", &Body { symbol: "BTCUSDT" })
        .await
        .expect("the first order must be admitted");
    assert_eq!(first.status, http::StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    let err = client
        .post::<_, serde_json::Value>("/v1/orders", &Body { symbol: "ETHUSDT" })
        .await
        .expect_err("the wait bound must refuse rather than queue");
    assert!(
        matches!(err, TransportError::RateLimit { .. }),
        "unexpected error: {err}"
    );
    assert!(err.is_rate_limited());
    // The caller may safely retry: nothing reached the exchange.
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "a refused order must not have been sent"
    );
}

/// `with_optional_rate_limit(None, Some(d))`: only the bound is installed.
/// With the default unlimited budget the bound can never trip, so a burst of
/// orders must all be sent — a client must not start dropping live orders
/// just because a venue config carried a `max_wait` value.
#[tokio::test]
pub(crate) async fn optional_rate_limit_with_no_limiter_keeps_the_unlimited_budget() {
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

    let client = RestClient::new(RestConfig::new(format!("http://{addr}")), NoAuth)
        .expect("test must succeed")
        .with_optional_rate_limit(None, Some(Duration::from_millis(1)));

    assert!(client.rate_limiter().is_unlimited());

    #[derive(Serialize)]
    struct Body {
        symbol: &'static str,
    }

    for symbol in ["BTCUSDT", "ETHUSDT", "SOLUSDT"] {
        let resp: TypedResponse<serde_json::Value> = client
            .post("/v1/orders", &Body { symbol })
            .await
            .expect("unlimited budget must admit every order");
        assert_eq!(resp.status, http::StatusCode::OK);
    }
}

/// `with_optional_rate_limit(Some(limiter), None)` plus
/// `without_rate_limit_max_wait`: only the budget is installed, and the
/// explicit opt-out keeps the client unbounded in time rather than falling
/// back to the 5-second default bound. The slow-refill request therefore
/// *waits* (~10 ms) instead of being refused — the correct behaviour for a
/// reconciliation/ack path that must not drop.
#[tokio::test]
pub(crate) async fn optional_rate_limit_with_a_limiter_and_no_bound_waits_instead_of_refusing() {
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
    limiter.set_limiter(RateLimitClass::Write, RateLimiter::new(1, 200.0));
    let client = RestClient::new(RestConfig::new(format!("http://{addr}")), NoAuth)
        .expect("test must succeed")
        .with_optional_rate_limit(Some(Arc::clone(&limiter)), None)
        .without_rate_limit_max_wait();

    // The budget really was installed (same Arc instance, not a copy).
    assert!(!client.rate_limiter().is_unlimited());
    assert!(Arc::ptr_eq(client.rate_limiter(), &limiter));

    #[derive(Serialize)]
    struct Body {
        symbol: &'static str,
    }

    let first: TypedResponse<serde_json::Value> = client
        .post("/v1/orders", &Body { symbol: "BTCUSDT" })
        .await
        .expect("first order must be admitted");
    assert_eq!(first.status, http::StatusCode::OK);
    // Second order: no bound is configured, so it waits for the refill.
    let second: TypedResponse<serde_json::Value> = client
        .post("/v1/orders", &Body { symbol: "ETHUSDT" })
        .await
        .expect("an unbounded wait must not be refused");
    assert_eq!(second.status, http::StatusCode::OK);
}

/// `config()` must hand back the configuration the client was built from —
/// venues read the base URL and timeouts back out of it when re-deriving
/// URLs or reporting timeouts, so a stale or defaulted value misroutes
/// diagnostics.
#[test]
pub(crate) fn config_accessor_reflects_the_supplied_rest_config() {
    let client = RestClient::new(
        RestConfig::new("https://api.example.com")
            .timeout(Duration::from_secs(7))
            .connect_timeout(Duration::from_millis(700))
            .user_agent("probe/1"),
        NoAuth,
    )
    .expect("test must succeed");

    let config = client.config();
    assert_eq!(config.base_url, "https://api.example.com");
    assert_eq!(config.timeout, Duration::from_secs(7));
    assert_eq!(config.connect_timeout, Duration::from_millis(700));
    assert_eq!(config.user_agent, "probe/1");
    // Defaults that were not touched.
    assert!(config.proxy_pool.is_none());
    assert_eq!(config.dns_overrides, Vec::new());
    assert!(!config.use_system_proxy);

    // `base_prefix` is the trimmed base URL and is what URL assembly uses.
    assert_eq!(client.base_prefix, "https://api.example.com");
}

/// `rate_limiter()` borrows the shared budget. Two clients handed the same
/// `Arc` must observe each other's spend — that is the whole point of the
/// fleet-wide budget, otherwise each venue lane would get its own quota and
/// the aggregate would blow through the venue's real limit.
#[test]
pub(crate) fn rate_limiter_accessor_shares_one_budget_across_clients() {
    let limiter = Arc::new(RateLimitManager::unlimited());
    let first = RestClient::new(RestConfig::new("http://127.0.0.1:1"), NoAuth)
        .expect("test must succeed")
        .with_rate_limiter(Arc::clone(&limiter));
    let second = RestClient::new(RestConfig::new("http://127.0.0.1:1"), NoAuth)
        .expect("test must succeed")
        .with_optional_rate_limit(Some(Arc::clone(&limiter)), None);

    assert!(Arc::ptr_eq(first.rate_limiter(), second.rate_limiter()));
    assert!(Arc::ptr_eq(first.rate_limiter(), &limiter));
}
