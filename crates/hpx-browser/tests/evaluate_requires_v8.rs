//! The no-V8 build must fail JavaScript evaluation explicitly.
//!
//! A silent `Ok("undefined")` made callers believe a script ran when it was
//! skipped entirely.

#![cfg(not(feature = "v8"))]

#[test]
#[expect(
    clippy::expect_used,
    reason = "the test asserts the error path explicitly"
)]
fn evaluate_without_v8_returns_an_error() {
    let mut page = hpx_browser::page::Page::new();
    let error = page
        .evaluate("1 + 1")
        .expect_err("evaluation must not fake a result without v8");
    assert!(error.to_string().contains("v8"), "{error}");
}
