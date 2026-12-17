//! Integration tests for browser CLI subcommands: `fetch`, `scrape`, `serve`.
//!
//! Uses a local axum fixture server. Requires `--allow-private-network` because
//! the browser engine treats loopback as a private network.

#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration tests exercise CLI error paths with unwrap/panic"
)]
#![allow(
    clippy::allow_attributes,
    clippy::assert_is_empty,
    clippy::borrow_as_ptr,
    clippy::cast_lossless,
    clippy::collapsible_if,
    clippy::collection_is_never_read,
    clippy::duration_suboptimal_units,
    clippy::expect_fun_call,
    clippy::expect_used,
    clippy::explicit_iter_loop,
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
    clippy::print_stderr,
    clippy::print_stdout,
    clippy::redundant_async_block,
    clippy::redundant_clone,
    clippy::redundant_pattern_matching,
    clippy::struct_field_names,
    clippy::type_complexity,
    clippy::unchecked_time_subtraction,
    clippy::unnecessary_cast,
    clippy::unnecessary_trailing_comma,
    clippy::unnested_or_patterns,
    clippy::unreadable_literal,
    clippy::use_self,
    clippy::useless_borrows_in_formatting,
    clippy::useless_vec,
    missing_docs,
    unfulfilled_lint_expectations
)]
use axum::{Router, routing::get};
use tokio::net::TcpListener;

async fn start_server() -> String {
    let app = Router::new()
        .route(
            "/",
            get(|| async {
                axum::response::Html(
                    r#"<!doctype html><html><head><title>T</title></head>
                       <body><h1>Hello Fixture</h1><a href="/next">next</a></body></html>"#,
                )
            }),
        )
        .route(
            "/next",
            get(|| async { axum::response::Html("<html><body>next page</body></html>") }),
        )
        .route("/plain.txt", get(|| async { "plain text body" }));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

/// Unique throwaway file for a spawned CLI's hotpath report.
fn hotpath_report_sink() -> std::path::PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::env::temp_dir().join(format!("hpx-hotpath-report-{}-{n}.txt", std::process::id()))
}

fn cmd() -> tokio::process::Command {
    let mut c = tokio::process::Command::new(env!("CARGO_BIN_EXE_hpx"));
    // Keep the child env clean of ambient proxies so local fixtures are reachable.
    c.env_remove("http_proxy")
        .env_remove("https_proxy")
        .env_remove("all_proxy")
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("ALL_PROXY");
    // With the crate's `hotpath` feature enabled (`--all-features`) the CLI
    // emits its profiler report on stdout at exit; sink it so assertions about
    // response bodies stay exact.
    c.env("HOTPATH_OUTPUT_PATH", hotpath_report_sink());
    c
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fetch_dump_original_returns_body() {
    let base = start_server().await;
    let output = cmd()
        .args([
            "fetch",
            &format!("{base}/plain.txt"),
            "--dump",
            "original",
            "--allow-private-network",
            "--quiet",
            "--wait",
            "0",
            "--timeout",
            "15",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "fetch failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "plain text body");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fetch_dump_html_contains_markup() {
    let base = start_server().await;
    let output = cmd()
        .args([
            "fetch",
            &format!("{base}/"),
            "--dump",
            "html",
            "--allow-private-network",
            "--quiet",
            "--wait",
            "0",
            "--timeout",
            "20",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "fetch html failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Hello Fixture") || stdout.contains("<html"),
        "unexpected html dump: {stdout}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fetch_dump_text_contains_visible_words() {
    let base = start_server().await;
    let output = cmd()
        .args([
            "fetch",
            &format!("{base}/"),
            "--dump",
            "text",
            "--allow-private-network",
            "--quiet",
            "--wait",
            "0",
            "--timeout",
            "20",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "fetch text failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Hello Fixture"),
        "text dump missing content: {stdout}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fetch_writes_output_file() {
    let base = start_server().await;
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("page.html");
    let output = cmd()
        .args([
            "fetch",
            &format!("{base}/"),
            "--dump",
            "html",
            "--allow-private-network",
            "--quiet",
            "--wait",
            "0",
            "--timeout",
            "20",
            "-o",
            out.to_str().unwrap(),
        ])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "fetch -o failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let written = std::fs::read_to_string(&out).unwrap();
    assert!(written.contains("Hello Fixture") || written.contains("<html"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scrape_multiple_urls_json() {
    let base = start_server().await;
    let output = cmd()
        .args([
            "scrape",
            &format!("{base}/"),
            &format!("{base}/next"),
            "--format",
            "json",
            "--allow-private-network",
            "--quiet",
            "--concurrency",
            "2",
            "--timeout",
            "30",
        ])
        .output()
        .await
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() || stdout.contains('{') || stdout.contains('['),
        "scrape failed status={:?} stdout={stdout} stderr={stderr}",
        output.status
    );
    assert!(
        stdout.contains(base.as_str()) || stdout.contains("url") || stdout.contains('['),
        "scrape produced no JSON-ish output: {stdout}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serve_starts_cdp_endpoint() {
    // Pick a free port.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let mut child = cmd()
        .args([
            "serve",
            "--port",
            &port.to_string(),
            "--quiet",
            "--workers",
            "1",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();

    // Wait until a TCP connect succeeds (server is listening).
    let mut up = false;
    for _ in 0..50 {
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
        {
            up = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(up, "CDP server did not start on port {port}");

    child.kill().await.ok();
    let _ = child.wait().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fetch_rejects_private_network_without_flag() {
    let base = start_server().await;
    let output = cmd()
        .args([
            "fetch",
            &format!("{base}/plain.txt"),
            "--dump",
            "original",
            "--quiet",
            "--wait",
            "0",
            "--timeout",
            "10",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        !output.status.success(),
        "expected SSRF rejection without --allow-private-network"
    );
    let err = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        err.contains("SSRF") || err.contains("forbidden") || err.contains("private"),
        "expected SSRF error, got: {err}"
    );
}

/// A listener that never accepts: connects complete in the kernel backlog,
/// but no response ever arrives, so a navigation to it never finishes.
/// Keep the listener alive for the whole test.
fn tarpit() -> (std::net::TcpListener, String) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    (listener, url)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fetch_timeout_exits_on_unresponsive_server() {
    let (_tarpit, url) = tarpit();
    // The fetch deadline is `timeout + wait + 10` = 10 s. The CLI must report
    // it and exit, not hang in runtime shutdown on the stuck page worker.
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(40),
        cmd()
            .args([
                "fetch",
                &url,
                "--dump",
                "html",
                "--allow-private-network",
                "--quiet",
                "--wait",
                "0",
                "--timeout",
                "0",
            ])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("hpx fetch did not exit after its deadline")
    .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "expected a timeout error");
    assert!(
        stderr.contains("fetch timed out after 10s"),
        "expected timeout error, got: {stderr}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scrape_honors_per_url_timeout() {
    let (_tarpit, url) = tarpit();
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        cmd()
            .args([
                "scrape",
                &url,
                "--format",
                "json",
                "--allow-private-network",
                "--quiet",
                "--timeout",
                "1",
            ])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("hpx scrape ignored its per-URL timeout")
    .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "scrape failed: stdout={stdout} stderr={stderr}"
    );
    let results: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(results[0]["url"], url.as_str());
    assert_eq!(results[0]["error"], "timed out after 1s");
}
