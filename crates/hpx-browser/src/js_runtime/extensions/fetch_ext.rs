//! JS `fetch()` backing ops.
//!
//! Requests are issued through the page's [`HttpClient`](crate::net::HttpClient), built from the
//! shared [`FetchState::net_config`], so JS-initiated traffic honors the same
//! outbound proxy and SSRF policy as navigations and subresource loads.

use std::{cell::RefCell, rc::Rc, sync::Arc};

use deno_core::{OpState, op2};

use crate::{
    js_runtime::state::{DomState, FetchState},
    net::RedirectPolicy,
};

/// Error surfaced to JS as a rejected fetch promise.
#[derive(Debug, thiserror::Error, deno_error::JsError)]
#[class(generic)]
pub enum FetchError {
    #[error("invalid URL: {0}")]
    Url(String),
    #[error("fetch client unavailable: {0}")]
    Client(String),
    #[error("fetch failed: {0}")]
    Request(String),
    #[error("refused by Content-Security-Policy: {0}")]
    Policy(String),
}

/// CORS-safelisted `Content-Type` values per the Fetch standard.
fn is_simple_content_type(value: &str) -> bool {
    let mime = value.split(';').next().unwrap_or("").trim();
    matches!(
        mime.to_ascii_lowercase().as_str(),
        "application/x-www-form-urlencoded" | "multipart/form-data" | "text/plain"
    )
}

/// Whether an `Access-Control-Allow-Origin` value permits this request.
fn cors_allows(allowed: Option<&str>, origin: Option<&str>, include_credentials: bool) -> bool {
    match allowed {
        // `*` is only valid when the request is not credentialed.
        Some("*") => !include_credentials,
        Some(value) => origin == Some(value),
        None => false,
    }
}

/// Parse the bootstrap's JSON header array (`[["k","v"], …]`) into pairs.
fn parse_header_pairs(headers_json: &str) -> Vec<(String, String)> {
    let parsed: Result<Vec<(String, String)>, _> = serde_json::from_str(headers_json);
    parsed.unwrap_or_default()
}

/// Shape consumed by `js/fetch_bootstrap.js`.
fn result_json(
    status: u16,
    status_text: &str,
    url: &str,
    headers: Vec<(String, String)>,
    body: &str,
) -> String {
    serde_json::json!({
        "status": status,
        "statusText": status_text,
        "url": url,
        "headers": headers,
        "body": body,
    })
    .to_string()
}

/// Shared implementation for `op_fetch` / `op_net_fetch_sync`.
///
/// Resolves relative URLs against the document base URL, snapshots the shared
/// net config (no borrow held across the await), and follows up to 10
/// redirects like a browser fetch would.
async fn fetch_impl(
    op_state: Rc<RefCell<OpState>>,
    url: &str,
    method: &str,
    headers_json: &str,
    body: &str,
    credentials: &str,
) -> Result<String, FetchError> {
    let credentials = crate::net::CredentialsMode::parse(credentials);
    let (resolved, page_url) = {
        let state = op_state.borrow();
        let dom_state = state.borrow::<DomState>();
        let page_url = dom_state.base_url.clone();
        let resolved = match dom_state.base_url.as_ref() {
            Some(base) => base
                .join(url)
                .map_err(|e| FetchError::Url(format!("{url}: {e}")))?,
            None => url::Url::parse(url).map_err(|e| FetchError::Url(format!("{url}: {e}")))?,
        };
        (resolved, page_url)
    };

    // Browser fetch is subject to CORS. Same-origin requests need no
    // preflight; cross-origin requests get an Origin header and their
    // response must opt in with Access-Control-Allow-Origin.
    let cross_origin = page_url
        .as_ref()
        .is_some_and(|page| page.origin() != resolved.origin());
    let origin = page_url
        .as_ref()
        .map(|page| page.origin().ascii_serialization());

    // Enforce the document's Content-Security-Policy (`connect-src`).
    {
        let state = op_state.borrow();
        let fetch_state = state.borrow::<FetchState>();
        if !fetch_state.csp.is_empty()
            && let Some(origin) = fetch_state.page_origin.as_ref()
        {
            let decision = fetch_state.csp.allows_url(
                crate::net::csp::Directive::ConnectSrc,
                &resolved,
                origin,
            );
            if !decision.allowed {
                return Err(FetchError::Policy(format!(
                    "connect-src does not allow {}",
                    resolved
                )));
            }
        }
    }

    // Snapshot a cached HttpClient, rebuilding it only when the shared
    // NetConfig has been swapped since the last fetch (proxy change). This
    // preserves cookies, Accept-CH, and H1-only host memory across calls.
    let client = {
        let mut state = op_state.borrow_mut();
        let fetch_state = state.borrow_mut::<FetchState>();
        let config = &*fetch_state.net_config.load();
        if !Arc::ptr_eq(&fetch_state.last_config, config) {
            let client = fetch_state
                .client
                .with_config(config)
                .map_err(|e| FetchError::Client(e.to_string()))?;
            fetch_state.client = client;
            fetch_state.last_config = config.clone();
        }
        fetch_state.client.clone()
    };

    let method = if method.trim().is_empty() {
        "GET"
    } else {
        method
    };
    let mut headers = parse_header_pairs(headers_json);
    if cross_origin {
        // CORS-safelisted methods only; anything else needs a preflight,
        // which this engine does not implement yet, so fail closed.
        if !matches!(method, "GET" | "HEAD" | "POST") {
            return Err(FetchError::Policy(format!(
                "CORS preflight required for {method} {resolved}"
            )));
        }
        // Reject anything outside the CORS-safelisted headers. `content-type`
        // is only simple for the three form/text MIME types; other values
        // require a preflight this engine does not implement.
        let simple_headers =
            headers
                .iter()
                .all(|(name, value)| match name.to_ascii_lowercase().as_str() {
                    "accept" | "accept-language" | "content-language" | "range" => true,
                    "content-type" => is_simple_content_type(value),
                    _ => false,
                });
        if !simple_headers {
            return Err(FetchError::Policy(format!(
                "CORS preflight required for custom headers on {resolved}"
            )));
        }
        if let Some(origin) = &origin {
            headers.push(("origin".to_string(), origin.clone()));
        }
    }
    let body_bytes = (!body.is_empty()).then_some(body.as_bytes());

    let resp = client
        .request_with_credentials(
            method,
            resolved.as_str(),
            body_bytes,
            &headers,
            RedirectPolicy::Follow(10),
            credentials,
            page_url.as_ref(),
        )
        .await
        .map_err(|e| FetchError::Request(e.to_string()))?;

    if cross_origin {
        let allowed = resp
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("access-control-allow-origin"))
            .map(|(_, value)| value.as_str());
        let include_credentials = credentials == crate::net::CredentialsMode::Include;
        if !cors_allows(allowed, origin.as_deref(), include_credentials) {
            return Err(FetchError::Policy(format!(
                "CORS blocked {resolved}: Access-Control-Allow-Origin={allowed:?}"
            )));
        }
    }

    let body = resp.text();
    Ok(result_json(
        resp.status,
        &resp.status_text,
        &resp.url,
        resp.headers.into_iter().collect(),
        &body,
    ))
}

/// JS `fetch(input, init)` — method, headers, and body come from the bootstrap.
#[op2]
#[string]
pub(crate) async fn op_fetch(
    op_state: Rc<RefCell<OpState>>,
    #[string] url: String,
    #[string] method: String,
    #[string] headers_json: String,
    #[string] body: String,
    #[string] credentials: String,
) -> Result<String, FetchError> {
    fetch_impl(op_state, &url, &method, &headers_json, &body, &credentials).await
}

/// Legacy sync-style fetch shim (GET unless `method` says otherwise).
#[op2]
#[string]
pub(crate) async fn op_net_fetch_sync(
    op_state: Rc<RefCell<OpState>>,
    #[string] url: String,
    #[string] method: String,
) -> Result<String, FetchError> {
    fetch_impl(op_state, &url, &method, "[]", "", "include").await
}

deno_core::extension!(fetch_extension, ops = [op_fetch, op_net_fetch_sync],);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_header_pairs_from_json() {
        let pairs = parse_header_pairs(r#"[["accept","*/*"],["x-test","1"]]"#);
        assert_eq!(
            pairs,
            vec![
                ("accept".to_string(), "*/*".to_string()),
                ("x-test".to_string(), "1".to_string()),
            ]
        );
    }

    #[test]
    fn malformed_headers_json_yields_no_headers() {
        assert!(parse_header_pairs("not json").is_empty());
        assert!(parse_header_pairs("[]").is_empty());
    }

    #[test]
    fn result_json_matches_bootstrap_shape() {
        let json = result_json(200, "OK", "https://example.com/", vec![], "body");
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["status"], 200);
        assert_eq!(parsed["statusText"], "OK");
        assert_eq!(parsed["url"], "https://example.com/");
        assert_eq!(parsed["headers"], serde_json::json!([]));
        assert_eq!(parsed["body"], "body");
    }
}

#[test]
fn simple_content_types_follow_the_fetch_safelist() {
    for value in [
        "text/plain",
        "text/plain;charset=UTF-8",
        "application/x-www-form-urlencoded",
        "multipart/form-data; boundary=x",
    ] {
        assert!(is_simple_content_type(value), "{value}");
    }
    for value in ["application/json", "text/html", "image/png", ""] {
        assert!(!is_simple_content_type(value), "{value}");
    }
}

#[test]
fn cors_allows_star_only_for_uncredentialed_requests() {
    assert!(cors_allows(Some("*"), Some("https://a.example"), false));
    assert!(!cors_allows(Some("*"), Some("https://a.example"), true));
    assert!(cors_allows(
        Some("https://a.example"),
        Some("https://a.example"),
        true
    ));
    assert!(!cors_allows(
        Some("https://b.example"),
        Some("https://a.example"),
        false
    ));
    assert!(!cors_allows(None, Some("https://a.example"), false));
}
