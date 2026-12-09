//! hpx-browser test/example crate.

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
use hpx_browser::{
    page::Page,
    stealth::{chrome_148_macos, chrome_148_windows, firefox_135_macos, iphone_15_pro_safari_18},
};

// ── Stealth Profile Validation ───────────────────────────────────────────

#[test]
fn chrome_148_windows_valid() {
    let p = chrome_148_windows();
    assert!(
        p.validate().is_ok(),
        "chrome_148_windows should be valid: {:?}",
        p.validate()
    );
    assert_eq!(p.browser_name, "Chrome");
}

#[test]
fn chrome_148_macos_valid() {
    let p = chrome_148_macos();
    assert!(
        p.validate().is_ok(),
        "chrome_148_macos should be valid: {:?}",
        p.validate()
    );
}

#[test]
fn firefox_135_macos_valid() {
    let p = firefox_135_macos();
    assert!(
        p.validate().is_ok(),
        "firefox_135_macos should be valid: {:?}",
        p.validate()
    );
    assert_eq!(p.browser_name, "Firefox");
}

#[test]
fn safari_iphone_valid() {
    let p = iphone_15_pro_safari_18();
    assert!(
        p.validate().is_ok(),
        "iphone_15_pro_safari_18 should be valid: {:?}",
        p.validate()
    );
    assert_eq!(p.browser_name, "Safari");
}

// ── Navigator Properties (V8 Required) ───────────────────────────────────

#[cfg(feature = "v8")]
async fn stealth_page() -> Page {
    let mut page = Page::from_html("<html><body></body></html>", true)
        .await
        .unwrap();
    page.set_profile(chrome_148_windows());
    page
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn navigator_webdriver_is_false() {
    let mut page = stealth_page().await;
    let result = page.evaluate("navigator.webdriver").unwrap();
    assert_eq!(
        result, "false",
        "navigator.webdriver should be false in stealth mode"
    );
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn navigator_webdriver_descriptor_removed() {
    let mut page = stealth_page().await;
    let result = page.evaluate(
        "Object.getOwnPropertyDescriptor(navigator, 'webdriver') === undefined ? 'true' : 'false'",
    ).unwrap();
    assert_eq!(result, "true", "webdriver descriptor should be removed");
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn navigator_user_agent_set() {
    let mut page = stealth_page().await;
    let ua = page.evaluate("navigator.userAgent").unwrap();
    assert!(ua.contains("Chrome"), "UA should contain Chrome: {ua}");
    assert!(ua.contains("Mozilla"), "UA should contain Mozilla: {ua}");
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn navigator_platform_set() {
    let mut page = stealth_page().await;
    let platform = page.evaluate("navigator.platform").unwrap();
    assert!(!platform.is_empty(), "platform should not be empty");
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn navigator_languages_array() {
    let mut page = stealth_page().await;
    let result = page.evaluate("Array.isArray(navigator.languages)").unwrap();
    assert_eq!(result, "true", "navigator.languages should be an array");
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn screen_dimensions_positive() {
    let mut page = stealth_page().await;
    let width: i32 = page.evaluate("screen.width").unwrap().parse().unwrap();
    let height: i32 = page.evaluate("screen.height").unwrap().parse().unwrap();
    assert!(width > 0, "screen width should be positive: {width}");
    assert!(height > 0, "screen height should be positive: {height}");
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn chrome_object_exists() {
    let mut page = stealth_page().await;
    let result = page.evaluate("typeof chrome").unwrap();
    assert_eq!(result, "object", "chrome object should exist");
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn chrome_csi_returns_timing() {
    let mut page = stealth_page().await;
    let result = page.evaluate("typeof chrome.csi().onloadT").unwrap();
    assert_eq!(result, "number", "chrome.csi().onloadT should be a number");
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn plugins_count_nonzero() {
    let mut page = stealth_page().await;
    let count: i32 = page
        .evaluate("navigator.plugins.length")
        .unwrap()
        .parse()
        .unwrap();
    assert!(count > 0, "plugins count should be > 0: {count}");
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn performance_memory_exists() {
    let mut page = stealth_page().await;
    let result = page
        .evaluate("typeof performance.memory.jsHeapSizeLimit")
        .unwrap();
    assert_eq!(
        result, "number",
        "performance.memory.jsHeapSizeLimit should exist"
    );
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn user_agent_data_brands() {
    let mut page = stealth_page().await;
    let count: i32 = page
        .evaluate("navigator.userAgentData.brands.length")
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(count, 3, "should have 3 brands (grease)");
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn chromium_brand_exists() {
    let mut page = stealth_page().await;
    let result = page
        .evaluate("navigator.userAgentData.brands.some(function(b){return b.brand==='Chromium'})")
        .unwrap();
    assert_eq!(result, "true", "Chromium brand should exist");
}

// ── Consistency Checks ───────────────────────────────────────────────────

#[cfg(feature = "v8")]
#[tokio::test]
async fn user_agent_consistent_with_platform() {
    let mut page = stealth_page().await;
    let ua = page.evaluate("navigator.userAgent").unwrap();
    let platform = page.evaluate("navigator.platform").unwrap();

    // Chrome on Windows should have Win32 platform
    if ua.contains("Windows") {
        assert_eq!(platform, "Win32", "Windows UA should have Win32 platform");
    }
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn multiple_evaluations_consistent() {
    let mut page = stealth_page().await;
    let ua1 = page.evaluate("navigator.userAgent").unwrap();
    let ua2 = page.evaluate("navigator.userAgent").unwrap();
    assert_eq!(ua1, ua2, "UA should be consistent across evaluations");
}

// ── Page-Level Stealth Flag ──────────────────────────────────────────────

#[tokio::test]
async fn stealth_flag_set_on_page() {
    let page = Page::from_html("<html><body></body></html>", true)
        .await
        .unwrap();
    assert!(page.stealth(), "stealth flag should be true");
}

#[tokio::test]
async fn non_stealth_flag_not_set() {
    let page = Page::from_html("<html><body></body></html>", false)
        .await
        .unwrap();
    assert!(!page.stealth(), "stealth flag should be false");
}

// ── Behavioral Profile ───────────────────────────────────────────────────

#[test]
fn mouse_trajectory_reasonable_length() {
    use hpx_browser::stealth::{BehaviorProfile, mouse_trajectory};
    let bp = BehaviorProfile::default();
    let points = mouse_trajectory((100.0, 100.0), (500.0, 500.0), 50.0, &bp);
    assert!(points.len() > 5, "trajectory should have enough points");
}

#[test]
fn keystroke_timings_positive() {
    use hpx_browser::stealth::{BehaviorProfile, keystroke_timings};
    let bp = BehaviorProfile::default();
    let timings = keystroke_timings("hello world", &bp);
    assert!(!timings.is_empty(), "should produce timings");
    for t in &timings {
        assert!(t.dwell_ms > 0.0, "dwell_ms should be positive");
        assert!(t.flight_ms >= 0.0, "flight_ms should be non-negative");
    }
}

/// The HTTP request and the JS navigator must describe the same browser.
///
/// A profile that reports Chrome 148 Windows in JS but sends Chrome 142/macOS
/// on the wire is trivially detectable and was the default behaviour before
/// the profile was wired into `HttpClient`.
#[cfg(feature = "v8")]
#[tokio::test]
async fn profile_is_consistent_between_http_and_javascript() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::oneshot,
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        let mut buf = [0u8; 1024];
        while !head.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = socket.read(&mut buf).await.unwrap();
            if read == 0 {
                break;
            }
            head.extend_from_slice(&buf[..read]);
        }
        let _ = socket
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
            .await;
        let _ = tx.send(String::from_utf8_lossy(&head).into_owned());
    });

    let mut page = Page::from_html("<html><body>hi</body></html>", true)
        .await
        .unwrap();
    page.set_allow_private_network(true);
    page.set_profile(chrome_148_windows());
    page.navigate(&format!("http://{addr}/")).await.unwrap();

    let head = rx.await.unwrap().to_ascii_lowercase();
    assert!(head.contains("chrome/148"), "HTTP UA: {head}");
    assert!(head.contains("sec-ch-ua"), "missing client hints: {head}");
    assert!(
        head.contains("sec-fetch-user"),
        "missing sec-fetch-user: {head}"
    );
    assert!(!head.contains("chrome/142"), "stale profile UA: {head}");

    assert_eq!(page.evaluate("navigator.hardwareConcurrency").unwrap(), "8");
    assert_eq!(page.evaluate("navigator.deviceMemory").unwrap(), "8");
    assert_eq!(page.evaluate("navigator.plugins.length").unwrap(), "5");
    assert_eq!(page.evaluate("screen.width").unwrap(), "1920");
    assert_eq!(page.evaluate("screen.availHeight").unwrap(), "1040");
    assert_eq!(
        page.evaluate("navigator.languages.join(',')").unwrap(),
        "en-US,en"
    );
}
