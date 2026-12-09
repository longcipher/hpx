//! Fixed-revision Web Platform Tests runner.
//!
//! The runner serves a local WPT checkout, injects a completion report into
//! each testharness page, drives it through [`hpx_browser::page::Page`], and
//! reports subtest results. It is intentionally opt-in: WPT needs a pinned
//! checkout and is not part of the default unit-test suite.

use std::{
    collections::HashSet,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    body::Body,
    http::{StatusCode, header},
    response::Response,
    routing::get,
};
use hpx_browser::page::Page;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// WPT revision this runner is pinned to.
pub const WPT_REVISION: &str = "03f14d4780c4d981bc84c65679b18e9327a1affe";

/// Runner error.
#[derive(Debug, Error)]
pub enum WptError {
    /// WPT checkout path does not exist.
    #[error("WPT root does not exist: {0}")]
    MissingRoot(PathBuf),
    /// Filesystem error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Browser navigation/evaluation error.
    #[error("browser error: {0}")]
    Browser(String),
}

/// One subtest result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Subtest {
    /// Subtest name.
    pub name: String,
    /// WPT status code (0 = PASS).
    pub status: u8,
    /// Failure message, if any.
    pub message: Option<String>,
}

/// One test file result.
#[derive(Debug, Clone, Serialize)]
pub struct TestResult {
    /// Relative WPT test path.
    pub path: String,
    /// Runner classification (PASS/FAIL/TIMEOUT/MISSING/ERROR).
    pub status: String,
    /// Subtest results parsed from testharness.
    pub subtests: Vec<Subtest>,
    /// Runner-level error, if any.
    pub error: Option<String>,
}

/// Aggregate report.
#[derive(Debug, Clone, Serialize)]
pub struct WptReport {
    /// Pinned WPT revision.
    pub revision: String,
    /// Per-file results.
    pub tests: Vec<TestResult>,
    /// Number of passing subtests.
    pub subtests_passed: usize,
    /// Total subtests observed.
    pub subtests_total: usize,
    /// Passing units over all units.
    ///
    /// A test file that produced no subtests counts as one unit, so a
    /// missing or crashed file lowers the rate instead of disappearing
    /// from the denominator.
    pub pass_rate: f64,
}

impl WptReport {
    /// `true` when every listed WPT file ran and every subtest passed.
    ///
    /// An empty file list is not a passing run: a runner that silently served
    /// nothing must not turn CI green.
    #[must_use]
    pub fn all_passed(&self) -> bool {
        !self.tests.is_empty()
            && self.subtests_total > 0
            && self.tests.iter().all(|test| test.status == "PASS")
            && self.subtests_passed == self.subtests_total
    }

    /// Number of test files that did not finish in `PASS`.
    #[must_use]
    pub fn failed_files(&self) -> usize {
        self.tests
            .iter()
            .filter(|test| test.status != "PASS")
            .count()
    }

    /// Render a Markdown summary with a per-file table and failing subtests.
    #[must_use]
    pub fn to_markdown(&self) -> String {
        let files_passed = self
            .tests
            .iter()
            .filter(|test| test.status == "PASS")
            .count();
        let mut out = String::new();
        out.push_str("# Web Platform Tests report\n\n");
        out.push_str(&format!("- Revision: `{}`\n", self.revision));
        out.push_str(&format!(
            "- Subtests: {}/{}\n",
            self.subtests_passed, self.subtests_total
        ));
        out.push_str(&format!("- Pass rate: {:.1}%\n", self.pass_rate * 100.0));
        out.push_str(&format!(
            "- Files: {files_passed} passed, {} total\n\n",
            self.tests.len()
        ));
        out.push_str("| File | Status | Subtests | Error |\n");
        out.push_str("| --- | --- | --- | --- |\n");
        for test in &self.tests {
            let passed = test
                .subtests
                .iter()
                .filter(|subtest| subtest.status == 0)
                .count();
            out.push_str(&format!(
                "| `{}` | {} | {}/{} | {} |\n",
                escape_markdown(&test.path),
                test.status,
                passed,
                test.subtests.len(),
                test.error.as_deref().map_or(String::new(), escape_markdown)
            ));
        }
        let failures: Vec<_> = self
            .tests
            .iter()
            .flat_map(|test| {
                test.subtests
                    .iter()
                    .filter(|subtest| subtest.status != 0)
                    .map(move |subtest| (test, subtest))
            })
            .collect();
        if !failures.is_empty() {
            out.push_str("\n## Failures\n\n");
            for (test, subtest) in failures {
                out.push_str(&format!(
                    "- `{}` — {} (status {}){}\n",
                    escape_markdown(&test.path),
                    escape_markdown(&subtest.name),
                    subtest.status,
                    subtest
                        .message
                        .as_deref()
                        .map_or(String::new(), |message| format!(
                            ": {}",
                            escape_markdown(message)
                        ))
                ));
            }
        }
        out
    }
}

fn escape_markdown(value: &str) -> String {
    value.replace('|', "\\|").replace('\n', " ")
}

/// Run a curated list of WPT test paths against `root`.
pub async fn run(root: &Path, tests: &[String], timeout: Duration) -> Result<WptReport, WptError> {
    if !root.is_dir() {
        return Err(WptError::MissingRoot(root.to_path_buf()));
    }
    let root = root.canonicalize().map_err(WptError::Io)?;
    let test_set: HashSet<String> = tests.iter().cloned().collect();
    let state = Arc::new(ServerState {
        root: root.clone(),
        tests: test_set,
    });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let app = axum::Router::new()
        .fallback(get(serve))
        .with_state(Arc::clone(&state));
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let mut page = Page::from_html("<html><body></body></html>", false)
        .await
        .map_err(|error| WptError::Browser(error.to_string()))?;
    page.set_allow_private_network(true);

    let mut results = Vec::with_capacity(tests.len());
    for path in tests {
        if !root.join(path).is_file() {
            results.push(TestResult {
                path: path.clone(),
                status: "MISSING".to_string(),
                subtests: Vec::new(),
                error: Some("test file not found in checkout".to_string()),
            });
            continue;
        }
        let url = format!("http://{addr}/{path}");
        let result = run_one(&mut page, &url, path, timeout).await;
        results.push(result);
    }

    server.abort();
    Ok(summarize(results))
}

async fn run_one(page: &mut Page, url: &str, path: &str, timeout: Duration) -> TestResult {
    let navigation = tokio::time::timeout(timeout, page.navigate(url)).await;
    if navigation.is_err() {
        return TestResult {
            path: path.to_string(),
            status: "TIMEOUT".to_string(),
            subtests: Vec::new(),
            error: Some("navigation timed out".to_string()),
        };
    }
    if let Ok(Err(error)) = navigation {
        return TestResult {
            path: path.to_string(),
            status: "ERROR".to_string(),
            subtests: Vec::new(),
            error: Some(error.to_string()),
        };
    }

    let deadline = Instant::now() + timeout;
    loop {
        page.pump_javascript().await;
        let done = page
            .evaluate("window.__hpx_wpt && window.__hpx_wpt.done === true")
            .unwrap_or_default();
        if done == "true" {
            break;
        }
        if Instant::now() >= deadline {
            return TestResult {
                path: path.to_string(),
                status: "TIMEOUT".to_string(),
                subtests: Vec::new(),
                error: Some("testharness did not finish".to_string()),
            };
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let raw = match page.evaluate("JSON.stringify(window.__hpx_wpt)") {
        Ok(raw) => raw,
        Err(error) => {
            return TestResult {
                path: path.to_string(),
                status: "ERROR".to_string(),
                subtests: Vec::new(),
                error: Some(format!("reading testharness report failed: {error}")),
            };
        }
    };
    let report: HarnessReport = match serde_json::from_str(&raw) {
        Ok(report) => report,
        Err(error) => {
            return TestResult {
                path: path.to_string(),
                status: "ERROR".to_string(),
                subtests: Vec::new(),
                error: Some(format!("malformed testharness report: {error}")),
            };
        }
    };
    if report.status != 0 {
        return TestResult {
            path: path.to_string(),
            status: "ERROR".to_string(),
            subtests: report.tests,
            error: Some(format!("testharness status {}", report.status)),
        };
    }
    if report.tests.is_empty() {
        return TestResult {
            path: path.to_string(),
            status: "ERROR".to_string(),
            subtests: Vec::new(),
            error: Some("testharness reported no subtests".to_string()),
        };
    }
    let failed = report.tests.iter().any(|subtest| subtest.status != 0);
    TestResult {
        path: path.to_string(),
        status: if failed {
            "FAIL".to_string()
        } else {
            "PASS".to_string()
        },
        subtests: report.tests,
        error: None,
    }
}

/// Shape of the report injected into the page by [`inject_report`].
#[derive(Debug, Deserialize)]
struct HarnessReport {
    /// WPT harness status: 0 = OK, 1 = ERROR, 2 = TIMEOUT, 3 = PRECONDITION_FAILED.
    status: u8,
    /// Subtest results recorded by testharness.
    #[serde(default)]
    tests: Vec<Subtest>,
}

fn summarize(tests: Vec<TestResult>) -> WptReport {
    let subtests_total = tests.iter().map(|test| test.subtests.len()).sum();
    let subtests_passed = tests
        .iter()
        .flat_map(|test| &test.subtests)
        .filter(|subtest| subtest.status == 0)
        .count();

    // A file that yielded no subtests (missing, timeout before the harness
    // ran, malformed report) still represents a failed unit. Counting only
    // subtests would let those files vanish from the pass rate entirely.
    let file_units = tests.iter().filter(|test| test.subtests.is_empty()).count();
    let file_units_passed = tests
        .iter()
        .filter(|test| test.subtests.is_empty() && test.status == "PASS")
        .count();
    let total_units = subtests_total + file_units;
    let passed_units = subtests_passed + file_units_passed;

    let pass_rate = if total_units == 0 {
        0.0
    } else {
        passed_units as f64 / total_units as f64
    };
    WptReport {
        revision: WPT_REVISION.to_string(),
        tests,
        subtests_passed,
        subtests_total,
        pass_rate,
    }
}

struct ServerState {
    root: PathBuf,
    tests: HashSet<String>,
}

async fn serve(
    uri: axum::http::Uri,
    axum::extract::State(state): axum::extract::State<Arc<ServerState>>,
) -> Response {
    let relative = uri.path().trim_start_matches('/');
    if relative.split('/').any(|part| part == "..") {
        return status(StatusCode::FORBIDDEN, "path traversal");
    }
    let full = state.root.join(relative);
    let Ok(bytes) = tokio::fs::read(&full).await else {
        return status(StatusCode::NOT_FOUND, "not found");
    };
    let content_type = mime_for(relative);
    let body = if relative.ends_with(".html") && state.tests.contains(relative) {
        Body::from(inject_report(&String::from_utf8_lossy(&bytes)))
    } else {
        Body::from(bytes)
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .body(body)
        .unwrap_or_else(|_| status(StatusCode::INTERNAL_SERVER_ERROR, "response"))
}

fn status(code: StatusCode, message: &str) -> Response {
    Response::builder()
        .status(code)
        .body(Body::from(message.to_string()))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

fn mime_for(path: &str) -> &'static str {
    match Path::new(path).extension().and_then(|value| value.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json",
        Some("png") => "image/png",
        Some("svg") => "image/svg+xml",
        _ => "application/octet-stream",
    }
}

/// Replace WPT's report script with one that records results on `window`.
#[must_use]
pub fn inject_report(html: &str) -> String {
    let report = r"<script>
window.__hpx_wpt = { done: false, tests: [] };
add_completion_callback(function(tests, status) {
  window.__hpx_wpt = {
    done: true,
    status: status.status,
    tests: tests.map(function(t) {
      return { name: t.name, status: t.status, message: t.message || null };
    })
  };
});
</script>";
    let without_report = html
        .replace(
            r#"<script src="/resources/testharnessreport.js"></script>"#,
            "",
        )
        .replace(
            r"<script src='/resources/testharnessreport.js'></script>",
            "",
        );
    if let Some(index) = without_report.find("</head>") {
        let mut out = String::with_capacity(without_report.len() + report.len());
        out.push_str(&without_report[..index]);
        out.push_str(report);
        out.push_str(&without_report[index..]);
        out
    } else {
        format!("{report}{without_report}")
    }
}

/// Read a test list, ignoring comments and blanks.
pub fn read_list(path: &Path) -> Result<Vec<String>, WptError> {
    let content = std::fs::read_to_string(path)?;
    Ok(content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(ToString::to_string)
        .collect())
}

/// Read the checkout's git HEAD, when available.
#[must_use]
pub fn checkout_revision(root: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["-C", root.to_str()?, "rev-parse", "HEAD"])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Start a local WPT server and return its address (used by tests).
pub async fn serve_root(root: &Path, tests: &[String]) -> Result<SocketAddr, WptError> {
    let root = root.canonicalize().map_err(WptError::Io)?;
    let state = Arc::new(ServerState {
        root,
        tests: tests.iter().cloned().collect(),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let app = axum::Router::new().fallback(get(serve)).with_state(state);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(addr)
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "tests may unwrap")]
mod tests {
    use super::*;

    #[test]
    fn injects_report_and_removes_original() {
        let html = r#"<html><head><script src="/resources/testharness.js"></script><script src="/resources/testharnessreport.js"></script></head><body></body></html>"#;
        let out = inject_report(html);
        assert!(!out.contains("testharnessreport.js"));
        assert!(out.contains("__hpx_wpt"));
        assert!(out.contains("add_completion_callback"));
    }

    #[test]
    fn list_reader_ignores_comments() {
        let dir = std::env::temp_dir();
        let path = dir.join("hpx-wpt-list-test.txt");
        std::fs::write(&path, "# c\n\ndom/a.html\nurl/b.html\n").unwrap();
        let list = read_list(&path).unwrap();
        assert_eq!(list, vec!["dom/a.html", "url/b.html"]);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn markdown_report_lists_files_and_failures() {
        let report = summarize(vec![
            TestResult {
                path: "dom/pass.html".into(),
                status: "PASS".into(),
                subtests: vec![Subtest {
                    name: "ok".into(),
                    status: 0,
                    message: None,
                }],
                error: None,
            },
            TestResult {
                path: "dom/fail.html".into(),
                status: "FAIL".into(),
                subtests: vec![Subtest {
                    name: "bad | name".into(),
                    status: 1,
                    message: Some("boom\nnext line".into()),
                }],
                error: None,
            },
        ]);
        let markdown = report.to_markdown();
        assert!(markdown.contains("- Subtests: 1/2"));
        assert!(markdown.contains("- Pass rate: 50.0%"));
        assert!(markdown.contains("- Files: 1 passed, 2 total"));
        assert!(markdown.contains("| `dom/fail.html` | FAIL | 0/1 |  |"));
        assert!(markdown.contains("## Failures"));
        assert!(markdown.contains("bad \\| name (status 1): boom next line"));
    }

    #[test]
    fn summary_counts_subtests() {
        let report = summarize(vec![TestResult {
            path: "a".into(),
            status: "FAIL".into(),
            subtests: vec![
                Subtest {
                    name: "pass".into(),
                    status: 0,
                    message: None,
                },
                Subtest {
                    name: "fail".into(),
                    status: 1,
                    message: None,
                },
            ],
            error: None,
        }]);
        assert_eq!(report.subtests_total, 2);
        assert_eq!(report.subtests_passed, 1);
        assert!((report.pass_rate - 0.5).abs() < f64::EPSILON);
    }

    #[test]
    fn pass_rate_counts_files_that_produced_no_subtests() {
        let report = summarize(vec![
            TestResult {
                path: "dom/pass.html".into(),
                status: "PASS".into(),
                subtests: vec![Subtest {
                    name: "ok".into(),
                    status: 0,
                    message: None,
                }],
                error: None,
            },
            TestResult {
                path: "dom/missing.html".into(),
                status: "MISSING".into(),
                subtests: Vec::new(),
                error: Some("404".into()),
            },
        ]);
        assert_eq!(report.subtests_total, 1);
        assert_eq!(report.subtests_passed, 1);
        // One passing subtest plus one file-level failure.
        assert!((report.pass_rate - 0.5).abs() < f64::EPSILON, "{report:?}");
    }
    #[test]
    fn report_predicates() {
        let passing = WptReport {
            revision: "r".into(),
            tests: vec![TestResult {
                path: "a".into(),
                status: "PASS".into(),
                subtests: vec![Subtest {
                    name: "s".into(),
                    status: 0,
                    message: None,
                }],
                error: None,
            }],
            subtests_passed: 1,
            subtests_total: 1,
            pass_rate: 1.0,
        };
        assert!(passing.all_passed());
        assert_eq!(passing.failed_files(), 0);

        let empty = WptReport {
            revision: "r".into(),
            tests: Vec::new(),
            subtests_passed: 0,
            subtests_total: 0,
            pass_rate: 0.0,
        };
        assert!(!empty.all_passed());
        assert_eq!(empty.failed_files(), 0);

        let failing = WptReport {
            revision: "r".into(),
            tests: vec![
                TestResult {
                    path: "a".into(),
                    status: "PASS".into(),
                    subtests: vec![Subtest {
                        name: "s".into(),
                        status: 0,
                        message: None,
                    }],
                    error: None,
                },
                TestResult {
                    path: "b".into(),
                    status: "FAIL".into(),
                    subtests: vec![Subtest {
                        name: "s".into(),
                        status: 1,
                        message: None,
                    }],
                    error: None,
                },
            ],
            subtests_passed: 1,
            subtests_total: 2,
            pass_rate: 0.5,
        };
        assert!(!failing.all_passed());
        assert_eq!(failing.failed_files(), 1);
        assert!(failing.to_markdown().contains("## Failures"));
    }

    #[test]
    fn escape_and_mime_helpers() {
        assert_eq!(escape_markdown("a|b\nc"), "a\\|b c");
        for (path, expected) in [
            ("a.html", "text/html; charset=utf-8"),
            ("a.js", "application/javascript; charset=utf-8"),
            ("a.css", "text/css; charset=utf-8"),
            ("a.json", "application/json"),
            ("a.png", "image/png"),
            ("a.svg", "image/svg+xml"),
            ("a.bin", "application/octet-stream"),
            ("noext", "application/octet-stream"),
        ] {
            assert_eq!(mime_for(path), expected, "{path}");
        }

        let response = status(StatusCode::NOT_FOUND, "missing");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn inject_report_without_head_prepends() {
        let out = inject_report("<html><body></body></html>");
        assert!(out.starts_with("<script>"));
        assert!(out.contains("__hpx_wpt"));
        let out = inject_report("<html><head></head><body></body></html>");
        assert!(out.contains("</head>"));
        assert!(!out.contains("testharnessreport.js"));
    }

    #[test]
    fn list_and_checkout_errors() {
        let missing = std::env::temp_dir().join("hpx-wpt-does-not-exist.txt");
        assert!(matches!(read_list(&missing), Err(WptError::Io(_))));
        assert!(checkout_revision(Path::new("/nonexistent-hpx-wpt-root")).is_none());
        assert!(checkout_revision(Path::new(env!("CARGO_MANIFEST_DIR"))).is_some());
    }

    #[tokio::test]
    async fn run_rejects_missing_root_and_reports_missing_files() {
        assert!(matches!(
            Box::pin(run(
                Path::new("/nonexistent-hpx-wpt-root"),
                &[],
                Duration::from_secs(1)
            ))
            .await,
            Err(WptError::MissingRoot(_))
        ));

        let dir = std::env::temp_dir().join("hpx-wpt-run-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let report = Box::pin(run(
            &dir,
            &["missing.html".to_string()],
            Duration::from_secs(1),
        ))
        .await
        .unwrap();
        assert_eq!(report.tests.len(), 1);
        assert_eq!(report.tests[0].status, "MISSING");
        assert_eq!(report.failed_files(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
