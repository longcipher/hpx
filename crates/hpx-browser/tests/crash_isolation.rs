//! Crash/hang isolation: a hostile page script must not wedge the engine.

#![cfg(feature = "v8")]
#![allow(
    clippy::allow_attributes,
    clippy::expect_used,
    clippy::unwrap_used,
    missing_docs,
    unfulfilled_lint_expectations
)]

use std::time::Duration;

use hpx_browser::page::Page;

#[tokio::test]
async fn infinite_loop_is_terminated_and_the_page_recovers() {
    let mut page = Page::from_html("<html><body><h1>survives</h1></body></html>", false)
        .await
        .unwrap();
    page.set_script_timeout(Duration::from_millis(150));

    let error = page.evaluate("while (true) {}").unwrap_err();
    assert!(
        error.to_string().contains("budget") || error.to_string().contains("terminated"),
        "expected a watchdog error, got {error}"
    );
    assert_eq!(page.evaluate("1 + 1").unwrap(), "2");
    assert!(page.text_content().await.unwrap().contains("survives"));
}

#[tokio::test]
async fn deep_recursion_degrades_to_a_js_error() {
    let mut page = Page::from_html("<html><body><h1>recursion</h1></body></html>", false)
        .await
        .unwrap();
    page.set_script_timeout(Duration::from_millis(500));

    let error = page
        .evaluate("function recurse() { recurse(); } recurse();")
        .unwrap_err();
    assert!(
        error.to_string().contains("stack") || error.to_string().contains("execution"),
        "expected a JS error, got {error}"
    );
    assert_eq!(page.evaluate("2 + 2").unwrap(), "4");
}
