//! Live-site compatibility corpus.
//!
//! This is an opt-in (`#[ignore]`) runner, modelled on OxiBrowser's corpus:
//! every URL runs with a wall-clock budget, the outcome is classified, and a
//! Markdown report is written under `target/`. It is intentionally separate
//! from the offline test suite so a live-site failure never masks a unit
//! regression.

#![cfg(feature = "v8")]
#![allow(
    clippy::allow_attributes,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::unwrap_used,
    missing_docs,
    unfulfilled_lint_expectations
)]

use std::time::{Duration, Instant};

use hpx_browser::page::Page;

#[derive(Debug)]
struct Outcome {
    url: String,
    note: String,
    status: &'static str,
    bytes: usize,
    elapsed_ms: u128,
    detail: String,
}

fn corpus_path() -> String {
    format!(
        "{}/tests/data/compat_corpus.txt",
        env!("CARGO_MANIFEST_DIR")
    )
}

fn report_path() -> String {
    format!(
        "{}/../../target/compat-report.md",
        env!("CARGO_MANIFEST_DIR")
    )
}

fn timeout() -> Duration {
    std::env::var("HPX_CORPUS_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.parse().ok())
        .map_or(Duration::from_secs(45), Duration::from_secs)
}

fn urls() -> Vec<(String, String)> {
    std::fs::read_to_string(corpus_path())
        .expect("corpus file readable")
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| match line.split_once('|') {
            Some((url, note)) => (url.trim().to_string(), note.trim().to_string()),
            None => (line.to_string(), String::new()),
        })
        .collect()
}

async fn run_one(url: String, note: String) -> Outcome {
    let started = Instant::now();
    let mut page = Page::from_html("<html><body></body></html>", false)
        .await
        .expect("page");
    let result = tokio::time::timeout(timeout(), page.navigate(&url)).await;
    let elapsed_ms = started.elapsed().as_millis();
    match result {
        Err(_) => Outcome {
            url,
            note,
            status: "TIMEOUT",
            bytes: 0,
            elapsed_ms,
            detail: format!("exceeded {}s", timeout().as_secs()),
        },
        Ok(Err(error)) => Outcome {
            url,
            note,
            status: "FETCH_ERR",
            bytes: 0,
            elapsed_ms,
            detail: error.to_string(),
        },
        Ok(Ok(())) => {
            let markdown = page.to_markdown();
            let bytes = markdown.len();
            if bytes == 0 {
                Outcome {
                    url,
                    note,
                    status: "EMPTY",
                    bytes,
                    elapsed_ms,
                    detail: "navigate succeeded but markdown is empty".into(),
                }
            } else {
                Outcome {
                    url,
                    note,
                    status: "PASS",
                    bytes,
                    elapsed_ms,
                    detail: String::new(),
                }
            }
        }
    }
}

#[tokio::test]
#[ignore = "network: fetches live compatibility corpus"]
async fn compat_corpus_report() {
    let entries = urls();
    assert!(!entries.is_empty(), "corpus is empty");

    let mut outcomes = Vec::with_capacity(entries.len());
    for (url, note) in entries {
        println!("fetching {url} …");
        outcomes.push(Box::pin(run_one(url, note)).await);
    }

    let total = outcomes.len();
    let passed = outcomes.iter().filter(|o| o.status == "PASS").count();
    let timeouts = outcomes.iter().filter(|o| o.status == "TIMEOUT").count();
    let empty = outcomes.iter().filter(|o| o.status == "EMPTY").count();
    let rate = (passed * 100) / total;

    let mut report = String::new();
    report.push_str("# Compatibility corpus report\n\n");
    report.push_str(&format!(
        "URLs: {total} · PASS: {passed} · EMPTY: {empty} · TIMEOUT: {timeouts} · pass rate: {rate}%\n\n"
    ));
    report.push_str("| URL | status | bytes | ms | note / detail |\n|---|---|---|---|---|\n");
    for outcome in &outcomes {
        report.push_str(&format!(
            "| {} | {} | {} | {} | {} |\n",
            outcome.url,
            outcome.status,
            outcome.bytes,
            outcome.elapsed_ms,
            if outcome.note.is_empty() {
                outcome.detail.clone()
            } else {
                format!("{} {}", outcome.note, outcome.detail)
            }
        ));
    }
    std::fs::write(report_path(), report).expect("write report");

    let minimum = std::env::var("HPX_CORPUS_MIN_RATE")
        .ok()
        .and_then(|value| value.parse::<usize>().ok());
    if let Some(minimum) = minimum {
        assert!(
            rate >= minimum,
            "corpus pass rate {rate}% is below HPX_CORPUS_MIN_RATE={minimum}%"
        );
    }
    assert_eq!(timeouts, 0, "corpus must not time out");
}
