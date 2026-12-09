//! End-to-end runner test against a synthetic WPT checkout.
//!
//! The fixture mirrors the parts of `testharness.js` the injected report
//! relies on, so the runner is exercised through a real navigation, script
//! execution, timer drain and report parse.

#![expect(clippy::unwrap_used, reason = "tests may unwrap")]

use std::{path::PathBuf, time::Duration};

const HARNESS: &str = r"
window.__wpt_tests = [];
window.__wpt_callbacks = [];
function add_completion_callback(cb) {
  setTimeout(function () {
    var results = [];
    for (var i = 0; i < window.__wpt_tests.length; i++) {
      var t = window.__wpt_tests[i];
      try {
        t.fn();
        results.push({ name: t.name, status: 0, message: null });
      } catch (e) {
        results.push({ name: t.name, status: 1, message: String(e) });
      }
    }
    cb(results, { status: 0 });
  }, 0);
}
function test(fn, name) { window.__wpt_tests.push({ fn: fn, name: name }); }
function assert_true(value, message) {
  if (!value) { throw new Error(message || 'assert_true failed'); }
}
";

const TEST: &str = r#"<!doctype html>
<html><head>
<script src="/resources/testharness.js"></script>
<script src="/resources/testharnessreport.js"></script>
</head><body>
<script>
test(function () { assert_true(document.body !== null); }, 'body exists');
test(function () { assert_true(1 + 1 === 3, 'math is broken'); }, 'math works');
</script>
</body></html>
"#;

fn fixture_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!("hpx-wpt-fixture-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("resources")).unwrap();
    std::fs::create_dir_all(root.join("dom")).unwrap();
    std::fs::write(root.join("resources/testharness.js"), HARNESS).unwrap();
    std::fs::write(root.join("dom/demo.html"), TEST).unwrap();
    root
}

#[tokio::test]
async fn runner_collects_subtests_and_reports_missing_files() {
    let root = fixture_root();
    let tests = vec!["dom/demo.html".to_string(), "dom/missing.html".to_string()];
    let report = Box::pin(hpx_wpt::run(&root, &tests, Duration::from_secs(10)))
        .await
        .unwrap();

    assert_eq!(report.subtests_total, 2, "{report:?}");
    assert_eq!(report.subtests_passed, 1, "{report:?}");
    // One of two subtests passed, and the missing file is a third unit.
    assert!(
        (report.pass_rate - 1.0 / 3.0).abs() < f64::EPSILON,
        "{report:?}"
    );

    let demo = report
        .tests
        .iter()
        .find(|test| test.path == "dom/demo.html")
        .unwrap();
    assert_eq!(demo.status, "FAIL", "{demo:?}");
    assert_eq!(demo.subtests.len(), 2, "{demo:?}");
    assert_eq!(demo.subtests[0].name, "body exists");
    assert_eq!(demo.subtests[0].status, 0);
    assert_eq!(demo.subtests[1].name, "math works");
    assert_eq!(demo.subtests[1].status, 1);
    assert_eq!(
        demo.subtests[1].message.as_deref(),
        Some("Error: math is broken")
    );

    let missing = report
        .tests
        .iter()
        .find(|test| test.path == "dom/missing.html")
        .unwrap();
    assert_eq!(missing.status, "MISSING");

    let _ = std::fs::remove_dir_all(root);
}
