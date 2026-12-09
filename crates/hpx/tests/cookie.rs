#![allow(missing_docs)]
#![allow(
    clippy::allow_attributes,
    clippy::assert_is_empty,
    clippy::borrow_as_ptr,
    clippy::cast_lossless,
    clippy::collection_is_never_read,
    clippy::collapsible_if,
    clippy::duration_suboptimal_units,
    clippy::explicit_iter_loop,
    clippy::expect_fun_call,
    clippy::expect_used,
    clippy::ignore_without_reason,
    clippy::ignored_unit_patterns,
    clippy::items_after_test_module,
    clippy::iter_kv_map,
    clippy::iter_with_drain,
    clippy::let_underscore_future,
    clippy::manual_div_ceil,
    clippy::manual_string_new,
    clippy::map_unwrap_or,
    clippy::needless_borrows_for_generic_args,
    clippy::needless_continue,
    clippy::needless_pass_by_ref_mut,
    clippy::needless_raw_string_hashes,
    clippy::nonminimal_bool,
    clippy::panic,
    clippy::print_stderr,
    clippy::print_stdout,
    clippy::redundant_async_block,
    clippy::redundant_clone,
    clippy::redundant_pattern_matching,
    clippy::struct_field_names,
    clippy::type_complexity,
    clippy::unchecked_time_subtraction,
    clippy::unreadable_literal,
    clippy::unnecessary_cast,
    clippy::unnecessary_trailing_comma,
    clippy::unnested_or_patterns,
    clippy::useless_borrows_in_formatting,
    clippy::useless_vec,
    clippy::use_self,
    clippy::unwrap_used,
    unfulfilled_lint_expectations
)]
mod support;
use std::sync::Arc;

use hpx::{Client, cookie::Jar};
use http::header::COOKIE;
use support::server;

#[tokio::test]
async fn cookie_response_accessor() {
    let server = server::http(move |_req| async move {
        http::Response::builder()
            .header("Set-Cookie", "key=val")
            .header(
                "Set-Cookie",
                "expires=1; Expires=Wed, 21 Oct 2015 07:28:00 GMT",
            )
            .header("Set-Cookie", "path=1; Path=/the-path")
            .header("Set-Cookie", "maxage=1; Max-Age=100")
            .header("Set-Cookie", "domain=1; Domain=mydomain")
            .header("Set-Cookie", "secure=1; Secure")
            .header("Set-Cookie", "httponly=1; HttpOnly")
            .header("Set-Cookie", "samesitelax=1; SameSite=Lax")
            .header("Set-Cookie", "samesitestrict=1; SameSite=Strict")
            .body(Default::default())
            .unwrap()
    });

    let url = format!("http://{}/", server.addr());
    let res = hpx::get(&url).send().await.unwrap();

    let cookies = res.cookies().collect::<Vec<_>>();

    // key=val
    assert_eq!(cookies[0].name(), "key");
    assert_eq!(cookies[0].value(), "val");

    // expires
    assert_eq!(cookies[1].name(), "expires");
    assert_eq!(
        cookies[1].expires().unwrap(),
        std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_445_412_480)
    );

    // path
    assert_eq!(cookies[2].name(), "path");
    assert_eq!(cookies[2].path().unwrap(), "/the-path");

    // max-age
    assert_eq!(cookies[3].name(), "maxage");
    assert_eq!(
        cookies[3].max_age().unwrap(),
        std::time::Duration::from_secs(100)
    );

    // domain
    assert_eq!(cookies[4].name(), "domain");
    assert_eq!(cookies[4].domain().unwrap(), "mydomain");

    // secure
    assert_eq!(cookies[5].name(), "secure");
    assert!(cookies[5].secure());

    // httponly
    assert_eq!(cookies[6].name(), "httponly");
    assert!(cookies[6].http_only());

    // samesitelax
    assert_eq!(cookies[7].name(), "samesitelax");
    assert!(cookies[7].same_site_lax());

    // samesitestrict
    assert_eq!(cookies[8].name(), "samesitestrict");
    assert!(cookies[8].same_site_strict());
}

#[tokio::test]
async fn cookie_store_simple() {
    let server = server::http(move |req| async move {
        if req.uri() == "/2" {
            assert_eq!(req.headers()["cookie"], "key=val");
        }
        http::Response::builder()
            .header("Set-Cookie", "key=val; HttpOnly")
            .body(Default::default())
            .unwrap()
    });

    let client = Client::builder()
        .no_proxy()
        .cookie_store(true)
        .build()
        .unwrap();

    let url = format!("http://{}/", server.addr());
    client.get(&url).send().await.unwrap();

    let url = format!("http://{}/2", server.addr());
    client.get(&url).send().await.unwrap();
}

#[tokio::test]
async fn cookie_store_overwrite_existing() {
    let server = server::http(move |req| async move {
        if req.uri() == "/" {
            http::Response::builder()
                .header("Set-Cookie", "key=val")
                .body(Default::default())
                .unwrap()
        } else if req.uri() == "/2" {
            assert_eq!(req.headers()["cookie"], "key=val");
            http::Response::builder()
                .header("Set-Cookie", "key=val2")
                .body(Default::default())
                .unwrap()
        } else {
            assert_eq!(req.uri(), "/3");
            assert_eq!(req.headers()["cookie"], "key=val2");
            http::Response::default()
        }
    });

    let client = Client::builder()
        .no_proxy()
        .cookie_store(true)
        .build()
        .unwrap();

    let url = format!("http://{}/", server.addr());
    client.get(&url).send().await.unwrap();

    let url = format!("http://{}/2", server.addr());
    client.get(&url).send().await.unwrap();

    let url = format!("http://{}/3", server.addr());
    client.get(&url).send().await.unwrap();
}

#[tokio::test]
async fn cookie_store_max_age() {
    let server = server::http(move |req| async move {
        assert_eq!(req.headers().get("cookie"), None);
        http::Response::builder()
            .header("Set-Cookie", "key=val; Max-Age=0")
            .body(Default::default())
            .unwrap()
    });

    let client = Client::builder()
        .no_proxy()
        .cookie_store(true)
        .build()
        .unwrap();
    let url = format!("http://{}/", server.addr());
    client.get(&url).send().await.unwrap();
    client.get(&url).send().await.unwrap();
}

#[tokio::test]
async fn cookie_store_expires() {
    let server = server::http(move |req| async move {
        assert_eq!(req.headers().get("cookie"), None);
        http::Response::builder()
            .header(
                "Set-Cookie",
                "key=val; Expires=Wed, 21 Oct 2015 07:28:00 GMT",
            )
            .body(Default::default())
            .unwrap()
    });

    let client = Client::builder()
        .no_proxy()
        .cookie_store(true)
        .build()
        .unwrap();

    let url = format!("http://{}/", server.addr());
    client.get(&url).send().await.unwrap();
    client.get(&url).send().await.unwrap();
}

#[tokio::test]
async fn cookie_store_rejects_foreign_domain() {
    let server = server::http(move |_req| async move {
        http::Response::builder()
            .header("Set-Cookie", "sid=evil; Domain=bank.example")
            .body(Default::default())
            .unwrap()
    });

    let jar = Arc::new(Jar::default());
    let client = Client::builder()
        .no_proxy()
        .cookie_provider(jar.clone())
        .build()
        .unwrap();

    let url = format!("http://{}/", server.addr());
    client.get(&url).send().await.unwrap();

    assert!(
        jar.get_all().is_empty(),
        "a response from 127.0.0.1 must not set cookies for bank.example"
    );
}

#[tokio::test]
async fn cookie_store_path() {
    let server = server::http(move |req| async move {
        if req.uri() == "/" {
            assert_eq!(req.headers().get("cookie"), None);
            http::Response::builder()
                .header("Set-Cookie", "key=val; Path=/subpath")
                .body(Default::default())
                .unwrap()
        } else {
            assert_eq!(req.uri(), "/subpath");
            assert_eq!(req.headers()["cookie"], "key=val");
            http::Response::default()
        }
    });

    let client = Client::builder()
        .no_proxy()
        .cookie_store(true)
        .build()
        .unwrap();

    let url = format!("http://{}/", server.addr());
    client.get(&url).send().await.unwrap();
    client.get(&url).send().await.unwrap();

    let url = format!("http://{}/subpath", server.addr());
    client.get(&url).send().await.unwrap();
}

#[tokio::test]
async fn cookie_store_stores_response_cookie_with_manual_cookie() {
    let server = server::http(|req| async move {
        if req.uri() == "/1" {
            assert_eq!(req.headers()["cookie"], "key=val");
        }

        if req.uri() == "/2" {
            assert_eq!(req.headers()["cookie"], "key=val");
        }

        http::Response::builder()
            .header("Set-Cookie", "key=val; HttpOnly")
            .body(Default::default())
            .unwrap()
    });

    let client = Client::builder()
        .no_proxy()
        .cookie_store(true)
        .build()
        .unwrap();

    let set_url = format!("http://{}/1", server.addr());
    let _ = client
        .get(&set_url)
        .header("cookie", "key=val")
        .send()
        .await
        .unwrap();

    let check_url = format!("http://{}/2", server.addr());
    let _ = client.get(&check_url).send().await.unwrap();
}

#[tokio::test]
async fn cookie_request_level_compression() {
    let server = server::http(|req| async move {
        match req.uri().path() {
            "/set" => http::Response::builder()
                .header("Set-Cookie", "cookie1=value1")
                .header("Set-Cookie", "cookie2=value2")
                .header("Set-Cookie", "cookie3=value3")
                .body(Default::default())
                .unwrap(),
            "/default" | "/compressed" => {
                let cookies = req
                    .headers()
                    .get(COOKIE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap();
                assert!(
                    cookies.contains("cookie1=value1")
                        && cookies.contains("cookie2=value2")
                        && cookies.contains("cookie3=value3")
                );
                assert!(cookies.contains("; "));
                http::Response::default()
            }
            "/uncompressed" => {
                let cookies: Vec<_> = req
                    .headers()
                    .get_all(COOKIE)
                    .iter()
                    .map(|v| v.to_str().unwrap())
                    .collect();

                assert_eq!(cookies.len(), 3);

                assert!(cookies.contains(&"cookie1=value1"));
                assert!(cookies.contains(&"cookie2=value2"));
                assert!(cookies.contains(&"cookie3=value3"));
                http::Response::default()
            }
            _ => unreachable!(),
        }
    });

    let base_url = format!("http://{}", server.addr());

    // Create a jar with compression enabled (default)
    let jar = Arc::new(Jar::default());

    // Create a client with this jar
    let client = Client::builder()
        .no_proxy()
        .cookie_provider(jar.clone())
        .build()
        .unwrap();

    // Set cookies
    client
        .get(format!("{}/set", base_url))
        .send()
        .await
        .unwrap();

    // Request with default behavior (compressed)
    client
        .get(format!("{}/default", base_url))
        .send()
        .await
        .unwrap();

    // Request with compressed cookies
    client
        .get(format!("{}/compressed", base_url))
        .cookie_provider(jar.compressed())
        .send()
        .await
        .unwrap();

    // Request with uncompressed cookies
    client
        .get(format!("{}/uncompressed", base_url))
        .cookie_provider(jar.uncompressed())
        .send()
        .await
        .unwrap();
}

fn cookie_header(jar: &Jar, uri: &str) -> String {
    use hpx::cookie::{CookieStore, Cookies};
    let uri = uri.parse::<http::Uri>().unwrap();
    match jar.cookies(&uri) {
        Cookies::Compressed(value) => value.to_str().unwrap_or_default().to_string(),
        Cookies::Uncompressed(values) => values
            .iter()
            .filter_map(|value| value.to_str().ok())
            .collect::<Vec<_>>()
            .join("; "),
        Cookies::Empty => String::new(),
        _ => String::new(),
    }
}

#[test]
fn domain_attribute_is_canonicalized() {
    let jar = Jar::default();
    jar.add_cookie_str("a=1; Domain=.EXAMPLE.com", "http://example.com/");
    assert_eq!(cookie_header(&jar, "http://www.example.com/"), "a=1");
}

#[test]
fn invalid_path_attribute_falls_back_to_default_path() {
    let jar = Jar::default();
    jar.add_cookie_str("a=1; Path=relative", "http://example.com/dir/page");
    assert_eq!(cookie_header(&jar, "http://example.com/dir/other"), "a=1");
    assert_eq!(cookie_header(&jar, "http://example.com/"), "");
}

#[test]
fn cookie_prefixes_require_a_secure_origin() {
    let jar = Jar::default();
    jar.add_cookie_str("__Host-a=1; Secure; Path=/", "http://example.com/");
    jar.add_cookie_str("__Secure-b=1; Secure", "http://example.com/");
    // `__Host-` also requires Path=/ and no Domain.
    jar.add_cookie_str("__Host-c=1; Secure", "https://example.com/");
    jar.add_cookie_str(
        "__Host-d=1; Secure; Path=/; Domain=example.com",
        "https://example.com/",
    );
    assert_eq!(cookie_header(&jar, "https://example.com/"), "");
}

#[test]
fn cookie_count_is_bounded() {
    let jar = Jar::default();
    for index in 0..1000 {
        jar.add_cookie_str(
            &format!("k{index}=v; Path=/p{index}"),
            "http://example.com/",
        );
    }
    assert!(
        jar.get_all().len() <= 180,
        "per-domain cookie cap not enforced: {}",
        jar.get_all().len()
    );
}

#[test]
fn cookies_are_ordered_by_descending_path_length() {
    let jar = Jar::default();
    jar.add_cookie_str("root=1; Path=/", "http://example.com/");
    jar.add_cookie_str("deep=1; Path=/deep/path", "http://example.com/deep/path");
    jar.add_cookie_str("shallow=1; Path=/deep", "http://example.com/deep/path");
    assert_eq!(
        cookie_header(&jar, "http://example.com/deep/path/x"),
        "deep=1; shallow=1; root=1"
    );
}

#[test]
fn remove_uses_the_matching_path() {
    let jar = Jar::default();
    jar.add_cookie_str("a=1; Path=/foo", "http://example.com/foo/bar");
    jar.remove("a", "http://example.com/foo/bar");
    assert_eq!(cookie_header(&jar, "http://example.com/foo/bar"), "");
}

#[test]
fn remove_without_explicit_path_removes_the_stored_longer_path() {
    let jar = Jar::default();
    // The URI's default path is `/`, but the cookie lives under `/foo`.
    jar.add_cookie_str("a=1; Path=/foo", "http://example.com/foo");
    jar.remove("a", "http://example.com/foo");
    assert_eq!(cookie_header(&jar, "http://example.com/foo"), "");
}

#[test]
fn remove_with_explicit_path_keeps_other_paths() {
    let jar = Jar::default();
    jar.add_cookie_str("a=1; Path=/foo", "http://example.com/foo");
    jar.add_cookie_str("a=2; Path=/foo/bar", "http://example.com/foo/bar");

    let mut target = cookie::Cookie::new("a", "2");
    target.set_path("/foo/bar");
    jar.remove(target, "http://example.com/foo/bar");

    assert_eq!(cookie_header(&jar, "http://example.com/foo/bar"), "a=1");
    assert_eq!(cookie_header(&jar, "http://example.com/foo"), "a=1");
}
