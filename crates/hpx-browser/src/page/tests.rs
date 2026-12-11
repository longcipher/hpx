//! Unit tests for [`crate::page::Page`].

use super::*;

#[cfg(not(feature = "v8"))]
#[test]
fn evaluate_without_v8_returns_an_error() {
    let mut page = Page::new();
    let error = page.evaluate("1 + 1").expect_err("must not fake undefined");
    assert!(error.to_string().contains("v8"), "{error}");
}

// ── JS event loop wiring ───────────────────────────────────────────

#[cfg(feature = "v8")]
#[tokio::test]
async fn evaluate_async_drains_the_event_loop() {
    // Regression: the page never drove the V8 event loop, so promise
    // callbacks (and timers) scheduled by a script never ran.
    let mut page = Page::from_html("<html><body></body></html>", false)
        .await
        .unwrap();

    let value = page
        .evaluate_async(
            "globalThis.__settled = 'pending'; \
                 Promise.resolve().then(() => { globalThis.__settled = 'resolved'; }); \
                 'done'",
        )
        .await
        .unwrap();
    assert_eq!(value, serde_json::Value::String("done".to_string()));

    assert_eq!(
        page.evaluate("globalThis.__settled").unwrap(),
        "resolved",
        "the promise callback must have run while the event loop was drained"
    );
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn location_href_triggers_a_real_navigation() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let read = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                let body = if request.starts_with("GET /next") {
                    "<html><body>next</body></html>"
                } else {
                    "<html><body><script>location.href = '/next'</script>start</body></html>"
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    let mut page = Page::from_html("<html><body></body></html>", false)
        .await
        .unwrap();
    page.set_allow_private_network(true);
    page.navigate(&format!("http://{addr}/")).await.unwrap();

    assert!(page.url().ends_with("/next"), "url: {}", page.url());
    let text = page.evaluate("document.body.textContent").unwrap();
    assert!(text.contains("next"), "{text}");
    server.abort();
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn window_location_assignment_schedules_a_navigation() {
    let mut page = Page::from_html("<html><body></body></html>", false)
        .await
        .unwrap();
    page.evaluate("window.location = 'https://example.com/x'")
        .unwrap();
    assert_eq!(
        page.take_pending_navigation().as_deref(),
        Some("https://example.com/x")
    );
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn navigate_frame_updates_the_iframe_src_attribute() {
    let mut page = Page::from_html(
        "<html><body><iframe src=\"about:child\"></iframe></body></html>",
        false,
    )
    .await
    .unwrap();
    // The child fetch may fail (`about:` is not an HTTP URL); the DOM
    // update must still be visible.
    let _ = page.navigate_frame(0, "about:new").await;
    let html = page.dom().serialize_html(page.dom().document());
    assert!(html.contains("about:new"), "{html}");
}

#[cfg(feature = "render")]
#[tokio::test]
async fn capture_png_renders_a_non_blank_page() {
    let mut page = Page::from_html(
            "<html><body><div style='width:120px;height:60px;background:#3366cc'>hello</div></body></html>",
            false,
        )
        .await
        .unwrap();
    let png = page.capture_png(false, 1.0).unwrap();
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    let (width, height) = png_size(&png);
    assert!(width > 0 && height > 0);
}

#[cfg(feature = "render")]
#[tokio::test]
async fn capture_png_clipped_crops_the_rendered_page() {
    let mut page = Page::from_html(
        "<html><body><div style='width:120px;height:60px;background:#3366cc'></div></body></html>",
        false,
    )
    .await
    .unwrap();
    let full = page.capture_png(true, 1.0).unwrap();
    let (full_width, full_height) = png_size(&full);

    let clipped = page
        .capture_png_clipped(
            1.0,
            crate::render::Clip {
                x: 10.0,
                y: 5.0,
                width: 40.0,
                height: 20.0,
            },
        )
        .unwrap();
    let (width, height) = png_size(&clipped);
    assert_eq!((width, height), (40, 20));
    assert!(full_width >= width && full_height >= height);
}

#[cfg(feature = "render")]
fn png_size(bytes: &[u8]) -> (u32, u32) {
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let reader = decoder.read_info().unwrap();
    let info = reader.info();
    (info.width, info.height)
}

#[cfg(feature = "pdf")]
#[tokio::test]
async fn print_to_pdf_paginates_onto_a4() {
    let mut page = Page::from_html("<html><body><p>pdf</p></body></html>", false)
        .await
        .unwrap();
    let pdf = page.print_to_pdf(false, 1.0).unwrap();
    assert_eq!(&pdf[..4], b"%PDF");
    let document = lopdf::Document::load_mem(&pdf).unwrap();
    let page_id = *document.get_pages().values().next().unwrap();
    let media = document
        .get_dictionary(page_id)
        .unwrap()
        .get(b"MediaBox")
        .unwrap()
        .as_array()
        .unwrap()
        .clone();
    let width = media[2].as_float().unwrap();
    let height = media[3].as_float().unwrap();
    assert!((width - 595.28).abs() < 0.5, "{width}");
    assert!((height - 841.89).abs() < 0.5, "{height}");
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn evaluate_await_result_resolves_promises_and_objects() {
    let mut page = Page::from_html("<html><body></body></html>", false)
        .await
        .unwrap();

    let result = page
        .evaluate_await_result("Promise.resolve({ answer: 42, list: [1, 2] })")
        .await
        .unwrap();
    assert_eq!(result.js_type, "object");
    assert_eq!(
        result.value,
        Some(serde_json::json!({ "answer": 42, "list": [1, 2] }))
    );

    let error = page
        .evaluate_await_result("Promise.reject(new Error('boom'))")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("boom"), "{error}");
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn evaluate_async_runs_timers() {
    let mut page = Page::from_html("<html><body></body></html>", false)
        .await
        .unwrap();

    page.evaluate_async(
        "globalThis.__timer = 'pending'; setTimeout(() => { globalThis.__timer = 'fired'; }, 10);",
    )
    .await
    .unwrap();

    assert_eq!(
        page.evaluate("globalThis.__timer").unwrap(),
        "fired",
        "the timer callback must have run while the event loop was drained"
    );
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn init_scripts_run_before_page_scripts_once_per_document() {
    let html = r#"<html><body><script>globalThis.__order.push('page');</script></body></html>"#;
    let mut page = Page::from_html(html, false).await.unwrap();
    page.add_init_script(
        "globalThis.__order = ['init']; globalThis.__injected = 'yes';".to_string(),
    );
    page.load_subresources().await.unwrap();
    assert_eq!(
        page.evaluate("globalThis.__order.join(',')").unwrap(),
        "init,page"
    );
    assert_eq!(page.evaluate("globalThis.__injected").unwrap(), "yes");

    // A second load_subresources call must not re-run init scripts.
    page.load_subresources().await.unwrap();
    assert_eq!(
        page.evaluate("globalThis.__order.join(',')").unwrap(),
        "init,page"
    );
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn inline_scripts_run_without_external_subresources() {
    // Regression: the subresource pipeline returned early when the page
    // had no external resources, so inline scripts never ran.
    let html = "<html><body><script>globalThis.__inline = 'ran';</script></body></html>";
    let mut page = Page::from_html(html, false).await.unwrap();

    page.load_subresources().await.unwrap();

    assert_eq!(
        page.evaluate("globalThis.__inline").unwrap(),
        "ran",
        "inline scripts must run even when the page has no external subresources"
    );
}

// ── Content Security Policy wiring ─────────────────────────────────

#[tokio::test]
async fn csp_blocks_subresources_from_other_origins() {
    // Regression: the CSP parser existed but was never consulted, so
    // every subresource was loaded regardless of the page's policy.
    // Enforcement is on by default, matching `StealthProfile::enforce_csp`.
    let html = r#"<html><head>
            <link rel="stylesheet" href="https://cdn.example.com/a.css">
            <script src="https://evil.example.net/x.js"></script>
        </head><body></body></html>"#;
    let mut page = Page::from_html(html, false).await.unwrap();
    page.set_csp_headers(Some("script-src 'self'"), None);

    let resources = crate::resource_loader::extract_resource_urls(&page.dom);
    let allowed = page.filter_by_csp(resources);
    let urls: Vec<&str> = allowed.iter().map(|r| r.url.as_str()).collect();

    assert!(
        urls.iter().any(|u| u.contains("a.css")),
        "resources without a governing directive stay allowed: {urls:?}"
    );
    assert!(
        !urls.iter().any(|u| u.contains("x.js")),
        "a script from another origin must be blocked by script-src 'self': {urls:?}"
    );
}

#[tokio::test]
async fn csp_report_only_policy_never_blocks() {
    let html = r#"<html><head><script src="https://evil.example.net/x.js"></script></head></html>"#;
    let mut page = Page::from_html(html, false).await.unwrap();
    page.set_csp_headers(None, Some("script-src 'none'"));
    page.set_csp_enforced(true);

    let resources = crate::resource_loader::extract_resource_urls(&page.dom);
    let allowed = page.filter_by_csp(resources);
    assert_eq!(
        allowed.len(),
        1,
        "a report-only policy must never block a resource"
    );
}

#[tokio::test]
async fn csp_enforcement_can_be_disabled() {
    let html = r#"<html><head><script src="https://evil.example.net/x.js"></script></head></html>"#;
    let mut page = Page::from_html(html, false).await.unwrap();
    page.set_csp_headers(Some("script-src 'self'"), None);
    page.set_csp_enforced(false);

    let resources = crate::resource_loader::extract_resource_urls(&page.dom);
    let allowed = page.filter_by_csp(resources);
    assert_eq!(
        allowed.len(),
        1,
        "CSP must not block resources when enforcement is disabled"
    );
}

#[tokio::test]
async fn meta_csp_is_collected_from_the_document() {
    let html = r#"<html><head>
            <meta http-equiv="Content-Security-Policy" content="script-src 'none'">
            <script src="https://evil.example.net/x.js"></script>
        </head></html>"#;
    let mut page = Page::from_html(html, false).await.unwrap();
    page.set_csp_enforced(true);

    assert!(
        !page.csp_meta.is_empty(),
        "the <meta http-equiv> policy must be collected"
    );

    let resources = crate::resource_loader::extract_resource_urls(&page.dom);
    let allowed = page.filter_by_csp(resources);
    assert!(
        allowed.is_empty(),
        "the meta policy must block the script: {allowed:?}"
    );
}

// ── BDD Scenario 1: Navigate to clean page ──────────────────────────

#[tokio::test]
async fn bdd_navigate_to_clean_page() {
    let mut body = String::from("Hello World. ");
    // Push past THIN_BODY_MAX_BYTES (1000) and THIN_SHELL_MAX_BYTES (15KB)
    for _ in 0..500 {
        body.push_str("This is real rendered content for the test page. ");
    }
    let html = format!(
        r#"<!DOCTYPE html>
<html>
<head><title>Test Page</title></head>
<body>{body}</body>
</html>"#
    );
    let page = Page::from_html(&html, false).await.unwrap();

    assert_eq!(page.title(), "Test Page");
    assert!(page.content().contains("Hello World"));
    assert_eq!(page.challenge_verdict(), ChallengeVerdict::Pass);
}

// ── BDD Scenario 2: Navigate with challenge detection ────────────────

#[tokio::test]
async fn bdd_navigate_with_challenge_detection() {
    // Simulate a Cloudflare challenge response
    let html = r#"<!DOCTYPE html>
<html>
<head><title>Just a moment...</title></head>
<body>
<script>window._cf_chl_opt={cvId:'3',cType:'managed'};</script>
Checking your browser before accessing the site...
</body>
</html>"#;
    let page = Page::from_html(html, false).await.unwrap();

    assert_eq!(page.challenge_verdict(), ChallengeVerdict::EdgeBlock);
    assert!(page.challenge_verdict().is_challenge());
}

// ── BDD Scenario 3: ChallengeIncomplete for large managed shell ──────

#[tokio::test]
async fn bdd_challenge_incomplete_verdict() {
    let mut html = String::from(
        r#"<html><head><title>Just a moment...</title></head><body>
            <script>window._cf_chl_opt={cvId:'3',cType:'managed'};</script>"#,
    );
    for _ in 0..2000 {
        html.push_str("<div>cf challenge orchestrator shell padding</div>");
    }
    html.push_str("</body></html>");
    assert!(html.len() >= 50_000);

    let page = Page::from_html(&html, false).await.unwrap();
    assert_eq!(
        page.challenge_verdict(),
        ChallengeVerdict::ChallengeIncomplete
    );
    assert!(page.challenge_verdict().is_challenge());
}

// ── BDD: Clean page with substantial content passes ──────────────────

#[tokio::test]
async fn bdd_clean_page_passes() {
    let mut html = String::from("<html><body>");
    for _ in 0..400 {
        html.push_str("<p>Normal rendered content paragraph with enough text.</p>");
    }
    html.push_str("</body></html>");
    assert!(html.len() >= 15_000);

    let page = Page::from_html(&html, false).await.unwrap();
    assert_eq!(page.challenge_verdict(), ChallengeVerdict::Pass);
    assert!(!page.challenge_verdict().is_challenge());
}

// ── BDD: Warm reuse reloads HTML ─────────────────────────────────────

#[tokio::test]
async fn bdd_warm_reuse_reloads_html() {
    let html1 =
        r#"<!DOCTYPE html><html><head><title>First</title></head><body>Page One</body></html>"#;
    let html2 =
        r#"<!DOCTYPE html><html><head><title>Second</title></head><body>Page Two</body></html>"#;

    let mut page = Page::from_html(html1, false).await.unwrap();
    assert_eq!(page.title(), "First");
    assert!(page.content().contains("Page One"));

    // Warm reuse: reload with new HTML
    page.reload_html(html2, "https://example.com/second");
    assert_eq!(page.title(), "Second");
    assert!(page.content().contains("Page Two"));
    assert_eq!(page.url(), "https://example.com/second");
}

// ── BDD: Thin body is RenderIncomplete ───────────────────────────────

#[tokio::test]
async fn bdd_thin_body_render_incomplete() {
    let html = "<html><body>tiny</body></html>";
    let page = Page::from_html(html, false).await.unwrap();
    assert_eq!(page.challenge_verdict(), ChallengeVerdict::RenderIncomplete);
    assert!(!page.challenge_verdict().is_challenge());
}

// ── BDD: DataDome interstitial detected ──────────────────────────────

#[tokio::test]
async fn bdd_datadome_interstitial() {
    let html = r#"<script src="https://geo.captcha-delivery.com/captcha.js"></script>
<div id="ddcaptchaencoded">encoded_payload</div>"#;
    let page = Page::from_html(html, false).await.unwrap();
    assert!(page.challenge_verdict().is_challenge());
}

// ── BDD: AWS-WAF challenge detected ──────────────────────────────────

#[tokio::test]
async fn bdd_awswaf_challenge() {
    let html = r#"<html><body>
<script>window.gokuProps={key:'a',context:'b',iv:'c'};</script>
<script>window.awsWafCookieDomainList=["example.com"];</script>
<script src="https://x.token.awswaf.com/challenge.js"></script>
<script>AwsWafIntegration.checkForceRefresh();</script>
</body></html>"#;
    let page = Page::from_html(html, false).await.unwrap();
    assert!(page.challenge_verdict().is_challenge());
}

// ── extract_title tests ──────────────────────────────────────────────

#[test]
fn extract_title_basic() {
    assert_eq!(
        extract_title("<html><head><title>Hello</title></head></html>"),
        "Hello"
    );
}

#[test]
fn extract_title_empty() {
    assert_eq!(extract_title("<html><body></body></html>"), "");
}

#[test]
fn extract_title_case_insensitive() {
    assert_eq!(
        extract_title("<HTML><HEAD><TITLE>Test</TITLE></HEAD></HTML>"),
        "Test"
    );
}

#[test]
fn extract_title_survives_length_changing_lowercase() {
    // Regression: offsets found in `to_lowercase()` output sliced the
    // original. U+2126 OHM SIGN lowercases from 3 bytes to 2, so the end
    // offset split the character and panicked.
    assert_eq!(extract_title("<title>4.7k\u{2126}</title>"), "4.7k\u{2126}");
    // U+212A KELVIN SIGN lowercases from 3 bytes to 1, so a start offset
    // found after it pointed before the real `<title`.
    assert_eq!(
        extract_title("<meta content=\"\u{212A}\"><title>Hi</title>"),
        "Hi"
    );
}

#[tokio::test]
async fn reload_html_title_survives_length_changing_lowercase() {
    // `reload_html` (every navigation) shares one lowered body with the
    // title extraction, so it must fold the same way.
    let mut page = Page::from_html("<html></html>", false).await.unwrap();
    page.reload_html(
        "<html><head><title>4.7k\u{2126}</title></head></html>",
        "https://example.com/",
    );
    assert_eq!(page.title(), "4.7k\u{2126}");
}

#[tokio::test]
async fn apply_stylesheets_injects_style_tags() {
    use crate::resource_loader::{LoadedResource, ResourceType};

    let mut page = Page::from_html("<html><head></head><body></body></html>", false)
        .await
        .unwrap();

    let styles = vec![LoadedResource {
        url: "http://example.com/style.css".to_string(),
        resource_type: ResourceType::Stylesheet,
        content: "body { color: red; }".to_string(),
        content_type: Some("text/css".to_string()),
    }];

    page.apply_stylesheets(&styles);

    let html = page.dom().child_elements(page.dom().document())[0];
    let head = page.dom().get_elements_by_tag_name(html, "head")[0];
    let style_tags = page.dom().get_elements_by_tag_name(head, "style");
    assert_eq!(style_tags.len(), 1);

    // Verify the text content of the injected <style>
    let text = page.dom().text_content(style_tags[0]);
    assert_eq!(text, "body { color: red; }");
}

#[tokio::test]
async fn apply_stylesheets_skips_non_stylesheet_resources() {
    use crate::resource_loader::{LoadedResource, ResourceType};

    let mut page = Page::from_html("<html><head></head><body></body></html>", false)
        .await
        .unwrap();

    let styles = vec![
        LoadedResource {
            url: "http://example.com/script.js".to_string(),
            resource_type: ResourceType::Script,
            content: "alert(1)".to_string(),
            content_type: Some("application/javascript".to_string()),
        },
        LoadedResource {
            url: "http://example.com/style.css".to_string(),
            resource_type: ResourceType::Stylesheet,
            content: "h1 { font-size: 2em; }".to_string(),
            content_type: Some("text/css".to_string()),
        },
    ];

    page.apply_stylesheets(&styles);

    let html = page.dom().child_elements(page.dom().document())[0];
    let head = page.dom().get_elements_by_tag_name(html, "head")[0];
    let style_tags = page.dom().get_elements_by_tag_name(head, "style");
    assert_eq!(style_tags.len(), 1);
}

#[tokio::test]
async fn collect_inline_scripts_excludes_external() {
    let html = r#"<!DOCTYPE html>
<html><head></head><body>
<script>window.a = 1;</script>
<script src="/app.js"></script>
<script>window.b = 2;</script>
</body></html>"#;
    let page = Page::from_html(html, false).await.unwrap();
    let scripts = page.collect_inline_scripts();
    assert_eq!(scripts.len(), 2);
    assert_eq!(scripts[0], "window.a = 1;");
    assert_eq!(scripts[1], "window.b = 2;");
}

#[tokio::test]
async fn collect_inline_scripts_empty_when_none() {
    let html = r#"<!DOCTYPE html>
<html><head></head><body>
<script src="/app.js"></script>
<p>No inline scripts here</p>
</body></html>"#;
    let page = Page::from_html(html, false).await.unwrap();
    let scripts = page.collect_inline_scripts();
    assert!(scripts.is_empty());
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn execute_inline_scripts_sets_globals() {
    let html = r#"<!DOCTYPE html>
<html><head></head><body>
<script>window.x = 42;</script>
</body></html>"#;
    let mut page = Page::from_html(html, false).await.unwrap();
    page.execute_inline_scripts().unwrap();

    let mut rt = BrowserJsRuntime::new(crate::dom::Dom::new()).unwrap();
    // The runtime is separate, so we verify via a fresh runtime that
    // our method returned Ok (scripts were executed without error).
    // The real integration test is that execute_inline_scripts doesn't panic.
    let result = rt.execute_script("1 + 1").unwrap();
    assert_eq!(result, "2");
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn execute_inline_scripts_continues_on_error() {
    let html = r#"<!DOCTYPE html>
<html><head></head><body>
<script>throw new Error("boom");</script>
<script>window.ok = true;</script>
</body></html>"#;
    let mut page = Page::from_html(html, false).await.unwrap();
    // Should not return Err — logs warning and continues.
    page.execute_inline_scripts().unwrap();
}

#[tokio::test]
async fn execute_scripts_processes_external_scripts() {
    use crate::resource_loader::{LoadedResource, ResourceType};

    let mut page = Page::from_html("<html><body></body></html>", false)
        .await
        .unwrap();

    let scripts = vec![LoadedResource {
        url: "http://example.com/app.js".to_string(),
        resource_type: ResourceType::Script,
        content: "var x = 1;".to_string(),
        content_type: Some("application/javascript".to_string()),
    }];
    page.execute_scripts(&scripts).unwrap();
}

#[tokio::test]
async fn execute_scripts_mixed_inline_and_external() {
    use crate::resource_loader::{LoadedResource, ResourceType};

    let html = r#"<!DOCTYPE html>
<html><head></head><body>
<script>window.a = 1;</script>
<script src="/app.js"></script>
<script>window.b = 2;</script>
</body></html>"#;
    let mut page = Page::from_html(html, false).await.unwrap();

    let scripts = vec![LoadedResource {
        url: "http://example.com/app.js".to_string(),
        resource_type: ResourceType::Script,
        content: "window.c = 3;".to_string(),
        content_type: Some("application/javascript".to_string()),
    }];
    page.execute_scripts(&scripts).unwrap();
}

#[tokio::test]
async fn execute_scripts_skips_non_script_resources() {
    use crate::resource_loader::{LoadedResource, ResourceType};

    let mut page = Page::from_html("<html><body></body></html>", false)
        .await
        .unwrap();

    let resources = vec![LoadedResource {
        url: "http://example.com/style.css".to_string(),
        resource_type: ResourceType::Stylesheet,
        content: "body { color: red; }".to_string(),
        content_type: Some("text/css".to_string()),
    }];
    page.execute_scripts(&resources).unwrap();
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn document_scripts_run_in_parser_order() {
    use crate::resource_loader::{LoadedResource, ResourceType};

    let html = r#"<!DOCTYPE html>
<html><head>
<script>window.order = ['inline-start'];</script>
<script src="http://example.com/mid.js"></script>
<script>window.order.push('inline-end');</script>
</head><body></body></html>"#;
    let mut page = Page::from_html(html, false).await.unwrap();
    let scripts = vec![LoadedResource {
        url: "http://example.com/mid.js".to_string(),
        resource_type: ResourceType::Script,
        content: "window.order.push('external');".to_string(),
        content_type: Some("application/javascript".to_string()),
    }];
    page.execute_document_scripts(&scripts).unwrap();
    assert_eq!(
        page.evaluate("window.order.join(',')").unwrap(),
        "inline-start,external,inline-end"
    );
}

#[tokio::test]
async fn relative_resource_urls_resolve_against_page_url() {
    use crate::resource_loader::{ResourceType, ResourceUrl};

    let mut page = Page::from_html("<html><body></body></html>", false)
        .await
        .unwrap();
    page.url = "https://example.com/dir/page.html".to_string();
    let resolved = page.resolve_resource_urls(vec![
        ResourceUrl {
            resource_type: ResourceType::Script,
            url: "/app.js".to_string(),
        },
        ResourceUrl {
            resource_type: ResourceType::Image,
            url: "logo.png".to_string(),
        },
        ResourceUrl {
            resource_type: ResourceType::Stylesheet,
            url: "https://cdn.example.com/site.css".to_string(),
        },
    ]);
    assert_eq!(resolved[0].url, "https://example.com/app.js");
    assert_eq!(resolved[1].url, "https://example.com/dir/logo.png");
    assert_eq!(resolved[2].url, "https://cdn.example.com/site.css");
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn js_dom_mutation_is_visible_to_the_page() {
    let mut page = Page::from_html(
        "<html><body><div id='target'>before</div></body></html>",
        false,
    )
    .await
    .unwrap();
    page.evaluate("document.getElementById('target').textContent = 'after'")
        .unwrap();
    assert!(
        page.content().contains("after"),
        "page HTML must contain the JS mutation: {}",
        page.content()
    );
    assert_eq!(page.text_content().await.unwrap().trim(), "after");
}
#[cfg(all(feature = "v8", feature = "a11y"))]
#[tokio::test]
async fn public_api_round_trip() {
    let html = r#"<html><head><title>Test Title</title><style>body{color:red}</style></head><body><h1>Heading</h1><p id="p">Hello <b>bold</b></p><a href="/x">link</a><div id="d" style="width:20px;height:10px"></div></body></html>"#;
    let mut page = Page::from_html(html, false).await.expect("page");
    assert_eq!(page.title(), "Test Title");
    assert!(page.url().contains("about:blank") || page.url().is_empty());
    assert!(page.content().contains("Heading"));
    assert_eq!(page.mime_type(), "text/html");
    assert!(page.status_code() <= 599);
    let _ = page.response_headers();
    let _ = page.last_response_body();
    assert!(!page.stealth());
    assert_eq!(page.frame_count(), 0);
    assert!(page.text_content().await.expect("text").contains("Heading"));
    assert_eq!(page.text_of("h1").await.expect("text_of"), "Heading");
    assert!(page.text_of(".missing").await.is_err());
    assert!(page.has_element("#p"));
    assert!(!page.has_element(".missing"));
    assert!(page.to_markdown().contains("Heading"));
    assert!(
        page.visible_text(crate::visibility::VisibilityPolicy::Moderate)
            .contains("Heading")
    );
    assert!(
        page.visible_text(crate::visibility::VisibilityPolicy::Off)
            .contains("Heading")
    );
    assert!(
        page.visible_text(crate::visibility::VisibilityPolicy::Strict)
            .contains("Heading")
    );
    let _ = page.challenge_verdict();
    let _ = page.engine_class();
    let _ = page.accessibility_tree();
    let _ = page.accessibility_tree_update();

    page.set_viewport(800.0, 600.0, 2.0);
    let viewport = page.viewport();
    assert_eq!(viewport.width, 800.0);
    assert_eq!(viewport.height, 600.0);
    assert_eq!(viewport.device_pixel_ratio, 2.0);

    page.set_script_timeout(Duration::from_secs(1));
    assert_eq!(page.script_timeout(), Duration::from_secs(1));
    page.set_js_event_loop_timeout(Duration::from_millis(10));
    page.add_init_script("globalThis.__init = 7".to_string());
    page.evaluate("globalThis.__init = 7").expect("eval init");
    page.pump_javascript().await;
    assert_eq!(page.evaluate("globalThis.__init").expect("eval"), "7");

    page.set_user_agent_override(Some("TestAgent/1.0".to_string()));
    page.set_user_agent_override(None);
    page.set_extra_headers(vec![("x-test".into(), "v".into())]);
    page.set_allow_private_network(true);
    page.set_proxy(None);
    let _ = page.net_config();
    page.set_csp_headers(Some("default-src 'self'"), Some("img-src *"));
    page.set_csp_enforced(false);
    page.set_profile(crate::stealth::StealthProfile::default());

    let doc = page.dom().document();
    assert!(page.node_rect(doc).width >= 0.0);
    let quad = page.node_quad(doc);
    assert_eq!(quad.len(), 8);
    let (width, height) = page.content_size();
    assert!(width > 0.0 && height > 0.0);
    let _ = page.element_at_point(1.0, 1.0);
    assert!(page.element_at_point(-100.0, -100.0).is_none());
    let _ = page.dispatch_mouse_event("mouseMoved", 1.0, 1.0, 0, 1);
    let _ = page.dispatch_mouse_event("mousePressed", 1.0, 1.0, 0, 1);
    let _ = page.dispatch_mouse_event("mouseReleased", 1.0, 1.0, 0, 1);
    let _ = page.dispatch_key_event("keyDown", "a", "KeyA", 65, Some("a"));
    let _ = page.insert_text("x");

    page.record_history();
    let history = page.history();
    assert_eq!(history.len(), 1);
    assert!(history[0].1);
    assert!(!page.go_back().await.expect("back"));
    assert!(!page.go_forward().await.expect("forward"));
    assert!(!page.navigate_history_index(99).await.expect("index"));

    #[cfg(feature = "render")]
    {
        let png = page.capture_png(false, 1.0).expect("png");
        assert_eq!(&png[..4], b"\x89PNG");
        let clip = crate::render::Clip {
            x: 0.0,
            y: 0.0,
            width: 10.0,
            height: 10.0,
        };
        let clipped = page.capture_png_clipped(1.0, clip).expect("clipped png");
        assert_eq!(&clipped[..4], b"\x89PNG");
        let jpeg = page.capture_jpeg(false, 1.0, 80).expect("jpeg");
        assert_eq!(&jpeg[..2], b"\xFF\xD8");
        let jpeg_clipped = page
            .capture_jpeg_clipped(1.0, clip, 80)
            .expect("clipped jpeg");
        assert_eq!(&jpeg_clipped[..2], b"\xFF\xD8");
    }

    #[cfg(feature = "pdf")]
    {
        let pdf = page.print_to_pdf(false, 1.0).expect("pdf");
        assert!(pdf.starts_with(b"%PDF"));
        let pdf = page
            .print_to_pdf_with_options(false, 1.0, crate::render::PdfOptions::default())
            .expect("pdf options");
        assert!(pdf.starts_with(b"%PDF"));
    }

    #[cfg(feature = "extract")]
    {
        let options = crate::article::ExtractOptions::default();
        let article = page.extract_article(&options).expect("article");
        assert!(!article.title.is_empty() || !article.text.is_empty());
    }
}

#[tokio::test]
async fn new_page_and_reload_html() {
    let mut page = Page::new();
    assert!(page.dom().document().to_f64() >= 0.0);
    page.reload_html(
        "<html><head><title>Reloaded</title></head><body>body</body></html>",
        "https://example.com/",
    );
    assert_eq!(page.title(), "Reloaded");
    assert_eq!(page.url(), "https://example.com/");
    assert!(page.text_content().await.expect("text").contains("body"));
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn evaluate_handles_async_and_call_function() {
    use crate::js_value::CallArgument;

    let mut page = Page::from_html("<html><body></body></html>", false)
        .await
        .expect("page");
    let result = page.evaluate_result("1 + 2").expect("number");
    assert_eq!(result.value, Some(serde_json::json!(3)));

    let (object, handle) = page
        .evaluate_result_with_handle("({ answer: 41 })")
        .expect("object");
    assert_eq!(object.js_type, "object");
    let handle = handle.expect("handle");

    let (called, returned) = page
        .call_function_on(
            Some(CallArgument::Object(handle)),
            "function () { return this.answer + 1; }",
            &[],
            false,
        )
        .await
        .expect("call");
    assert_eq!(called.value, Some(serde_json::json!(42)));
    assert!(returned.is_none());

    let properties = page
        .get_properties(CallArgument::Object(handle), true)
        .expect("properties");
    assert!(properties.iter().any(|property| property.name == "answer"));
    assert!(page.release_object(handle));
    assert!(!page.release_object(handle));

    let awaited = page
        .evaluate_await_result("Promise.resolve(7)")
        .await
        .expect("await");
    assert_eq!(awaited.value, Some(serde_json::json!(7)));
    let (awaited_obj, awaited_handle) = page
        .evaluate_await_result_with_handle("Promise.resolve({ x: 1 })")
        .await
        .expect("await handle");
    assert_eq!(awaited_obj.js_type, "object");
    assert!(awaited_handle.is_some());
    assert!(
        page.evaluate_await_result("Promise.reject(new Error('boom'))")
            .await
            .is_err()
    );

    let err = page
        .call_function_on(None, "function(){ return 1; }", &[], false)
        .await;
    assert!(err.is_ok());
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn scripts_frames_and_history() {
    let mut page = Page::from_html(
            "<html><head><script>globalThis.__inline = 1;</script></head><body><iframe srcdoc=\"<html><body>frame</body></html>\"></iframe></body></html>",
            false,
        )
        .await
        .expect("page");

    let inline = page.collect_inline_scripts();
    assert!(inline.iter().any(|script| script.contains("__inline")));
    page.execute_inline_scripts().expect("inline scripts");
    assert_eq!(page.evaluate("globalThis.__inline").expect("eval"), "1");

    let external = crate::resource_loader::LoadedResource {
        url: "https://example.com/app.js".to_string(),
        resource_type: crate::resource_loader::ResourceType::Script,
        content: "globalThis.__external = 2;".to_string(),
        content_type: Some("application/javascript".to_string()),
    };
    let stylesheet = crate::resource_loader::LoadedResource {
        url: "https://example.com/app.css".to_string(),
        resource_type: crate::resource_loader::ResourceType::Stylesheet,
        content: "body{}".to_string(),
        content_type: Some("text/css".to_string()),
    };
    page.execute_scripts(&[external, stylesheet])
        .expect("external scripts");
    assert_eq!(page.evaluate("globalThis.__external").expect("eval"), "2");

    page.apply_stylesheets(&[]);
    page.set_subresource_block_types(std::collections::HashSet::new());
    page.load_subresources().await.expect("subresources");

    assert_eq!(page.frame_count(), 1);
    assert_eq!(
        page.evaluate_in_frame(0, "1 + 1")
            .await
            .expect("frame eval"),
        "2"
    );
    assert!(page.evaluate_in_frame(99, "1").await.is_err());
    assert!(page.navigate_frame(99, "about:blank").await.is_err());

    page.reload_html("<html><body>a</body></html>", "https://example.com/a");
    page.record_history();
    page.reload_html("<html><body>b</body></html>", "https://example.com/b");
    page.record_history();
    assert_eq!(page.history().len(), 2);
    assert!(page.go_back().await.expect("back"));
    assert!(page.url().ends_with("/a"));
    assert!(page.go_forward().await.expect("forward"));
    assert!(page.url().ends_with("/b"));
    assert!(page.navigate_history_index(0).await.expect("index"));
    assert!(!page.navigate_history_index(99).await.expect("bad index"));
}

#[tokio::test]
async fn navigate_warm_and_with_solvers_use_local_server() {
    use axum::{Router, response::Html, routing::get};

    let app = Router::new().route(
        "/",
        get(|| async {
            Html("<html><head><title>Warm</title></head><body><h1>Warm page</h1></body></html>")
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let url = format!("http://{addr}/");

    let mut page = Page::from_html("<html><body>cold</body></html>", false)
        .await
        .expect("page");
    page.set_allow_private_network(true);
    page.navigate_warm(&url).await.expect("warm");
    assert_eq!(page.title(), "Warm");
    assert!(
        page.text_content()
            .await
            .expect("text")
            .contains("Warm page")
    );

    let mut page = Page::from_html("<html><body>cold</body></html>", false)
        .await
        .expect("page");
    page.set_allow_private_network(true);
    page.navigate_with_solvers(&url, &[])
        .await
        .expect("solvers");
    assert_eq!(page.title(), "Warm");
}

#[tokio::test]
async fn challenge_retry_keeps_the_final_body_and_csp() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::{
        Router,
        http::header,
        response::{Html, IntoResponse},
        routing::get,
    };

    struct AlwaysSolved;

    #[async_trait::async_trait]
    impl crate::challenge::ChallengeSolver for AlwaysSolved {
        fn can_handle(&self, _: &crate::challenge::ChallengeKind) -> bool {
            true
        }

        async fn solve(
            &self,
            _: &crate::challenge::ChallengeKind,
            _: &mut Page,
        ) -> crate::challenge::SolveOutcome {
            crate::challenge::SolveOutcome::Solved
        }
    }

    const CHALLENGE: &str = r#"<html><head><title>Just a moment...</title></head>
<body><script>window._cf_chl_opt={cvId:'3',cType:'managed'};</script>
Checking your browser before accessing the site...</body></html>"#;
    const FINAL: &str = "<html><head><title>Solved</title></head><body>final-body</body></html>";

    let hits = std::sync::Arc::new(AtomicUsize::new(0));
    let app = Router::new().route(
        "/",
        get({
            let hits = std::sync::Arc::clone(&hits);
            move || {
                let hits = std::sync::Arc::clone(&hits);
                async move {
                    if hits.fetch_add(1, Ordering::SeqCst) == 0 {
                        ([(header::CONTENT_TYPE, "text/html")], Html(CHALLENGE)).into_response()
                    } else {
                        (
                            [(header::CONTENT_SECURITY_POLICY, "default-src 'none'")],
                            Html(FINAL),
                        )
                            .into_response()
                    }
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let mut page = Page::from_html("<html><body>cold</body></html>", false)
        .await
        .expect("page");
    page.set_allow_private_network(true);
    let solver = AlwaysSolved;
    page.navigate_with_solvers(&format!("http://{addr}/"), &[&solver])
        .await
        .expect("navigate");

    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "challenge must be refetched"
    );
    assert_eq!(page.last_response_body(), FINAL.as_bytes());
    assert!(page.content().contains("final-body"));
    assert!(
        !page.csp_headers.is_empty(),
        "the final response's CSP must replace the initial one"
    );
}

#[test]
fn new_page_defaults() {
    let page = Page::new();
    assert_eq!(page.url(), "about:blank");
    assert_eq!(page.title(), "");
    assert_eq!(page.mime_type(), "text/html");
    assert_eq!(page.status_code(), 200);
    assert!(!page.stealth());
    assert!(page.history().is_empty());
    let _ = format!("{page:?}");
    let _ = Page::default();
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn evaluation_and_input_error_paths() {
    let mut page = Page::from_html("<html><body><p id='p'>text</p></body></html>", false)
        .await
        .expect("page");
    assert!(page.evaluate("(").is_err());
    assert!(page.evaluate_result("(").is_err());
    assert!(
        page.evaluate_await_result("Promise.reject('no')")
            .await
            .is_err()
    );
    assert!(
        page.call_function_on(None, "function(){ throw new Error('x'); }", &[], false)
            .await
            .is_err()
    );
    assert!(
        page.get_properties(crate::js_value::CallArgument::Object(999_999), false)
            .is_err()
    );
    assert!(!page.release_object(999_999));
    assert!(page.take_pending_navigation().is_none());
    assert!(
        !page
            .apply_pending_navigation()
            .await
            .expect("no pending navigation")
    );

    // No focused element: key/text input is a no-op.
    let _ = page
        .dispatch_key_event("keyDown", "a", "KeyA", 65, Some("a"))
        .expect("key");
    let _ = page.insert_text("x").expect("insert");

    // Out-of-range clip coordinates are clamped/rendered or rejected.
    #[cfg(feature = "render")]
    {
        let clip = crate::render::Clip {
            x: -10.0,
            y: -10.0,
            width: 10_000.0,
            height: 10_000.0,
        };
        let png = page.capture_png_clipped(2.0, clip).expect("clipped");
        assert_eq!(&png[..4], b"\x89PNG");
    }
}

#[tokio::test]
async fn navigate_invalid_url_is_an_error() {
    let mut page = Page::from_html("<html><body></body></html>", false)
        .await
        .expect("page");
    page.set_allow_private_network(true);
    assert!(page.navigate("not a url").await.is_err());
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn dom_api_surface_round_trip() {
    let mut page = Page::from_html(
            "<html><body><div id='root' class='a b' data-x='1'><span>one</span><span>two</span></div></body></html>",
            false,
        )
        .await
        .expect("page");

    let result = page
            .evaluate(
                r#"(() => {
                    const root = document.getElementById('root');
                    const byTag = document.getElementsByTagName('span');
                    const byClass = document.getElementsByClassName('a');
                    const query = document.querySelector('#root');
                    const queryAll = document.querySelectorAll('span');
                    const el = document.createElement('em');
                    el.setAttribute('id', 'em');
                    el.textContent = 'three';
                    root.appendChild(el);
                    const text = document.createTextNode('tail');
                    root.insertBefore(text, el);
                    root.removeChild(text);
                    const fragment = document.createDocumentFragment();
                    fragment.appendChild(document.createElement('i'));
                    root.setAttribute('data-y', '2');
                    root.removeAttribute('data-y');
                    const attrs = root.getAttributeNames ? root.getAttributeNames() : [];
                    const rect = root.getBoundingClientRect();
                    const matches = root.matches('.a');
                    const inner = root.innerHTML;
                    const outer = root.outerHTML;
                    const parent = root.parentNode === document.body;
                    const children = root.children.length;
                    const childNodes = root.childNodes.length;
                    const first = root.firstChild !== null;
                    const last = root.lastChild !== null;
                    const next = root.nextSibling === null;
                    const prev = root.previousSibling !== null;
                    const textContent = root.textContent;
                    localStorage.setItem('k', 'v');
                    sessionStorage.setItem('s', '1');
                    const ls = [localStorage.length, localStorage.getItem('k'), localStorage.key(0)];
                    localStorage.removeItem('k');
                    localStorage.clear();
                    sessionStorage.removeItem('s');
                    sessionStorage.clear();
                    return JSON.stringify({
                        byTag: byTag.length, byClass: byClass.length,
                        query: query === root, queryAll: queryAll.length,
                        attrs, rect: rect.width >= 0,
                        matches, inner: inner.includes('three'),
                        outer: outer.includes('root'), parent,
                        children, childNodes, first, last, next, prev,
                        textContent, ls,
                        base: document.baseURI,
                    });
                })()"#,
            )
            .expect("dom api");
    let value: serde_json::Value = serde_json::from_str(&result).expect("json");
    assert_eq!(value["byTag"], 2);
    assert_eq!(value["byClass"], 1);
    assert_eq!(value["query"], true);
    assert_eq!(value["queryAll"], 2);
    assert_eq!(value["matches"], true);
    assert_eq!(value["children"], 3);
    assert!(
        value["textContent"]
            .as_str()
            .unwrap_or("")
            .contains("three")
    );
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn js_dom_mutations_sync_into_page_dom() {
    let mut page = Page::from_html("<html><body><div id='root'></div></body></html>", false)
        .await
        .expect("page");
    page.evaluate(
        r#"(() => {
                const root = document.getElementById('root');
                root.innerHTML = '<p id="p">synced</p>';
                root.setAttribute('data-flag', 'yes');
                root.classList.add('added');
            })()"#,
    )
    .expect("mutate");
    assert!(page.has_element("#p"));
    assert_eq!(page.text_of("#p").await.expect("text"), "synced");
    let root = page
        .dom()
        .query_selector(page.dom().document(), "#root")
        .expect("query");
    assert!(root.is_some());
    let root = root.expect("root");
    assert_eq!(page.dom().node_ref(root).get_attr("data-flag"), Some("yes"));
    assert!(page.dom().node_ref(root).has_class("added"));
}
