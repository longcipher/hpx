//! Crash/hang reliability sweep.
//!
//! Each URL runs in a fresh child process of this test binary, so a SIGABRT,
//! panic or hard timeout is classified as data instead of killing the whole
//! suite. Run with:
//!
//! ```text
//! cargo test -p hpx-browser --features v8 --test reliability -- --ignored --nocapture
//! ```

#![cfg(feature = "v8")]
#![allow(
    clippy::allow_attributes,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::unwrap_used,
    missing_docs,
    unfulfilled_lint_expectations
)]

use std::{
    io::Read as _,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[test]
#[ignore = "child worker: invoked by reliability_sweep"]
fn reliability_worker() {
    let Ok(url) = std::env::var("HPX_RELIABILITY_URL") else {
        std::process::exit(4);
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("worker runtime");
    let result = runtime.block_on(async {
        let mut page = hpx_browser::page::Page::from_html("<html><body></body></html>", false)
            .await
            .ok()?;
        let navigation = tokio::time::timeout(Duration::from_secs(45), page.navigate(&url)).await;
        match navigation {
            Ok(Ok(())) => {
                let text = page.text_content().await.unwrap_or_default();
                Some(!text.trim().is_empty())
            }
            _ => None,
        }
    });
    match result {
        Some(true) => std::process::exit(0),
        Some(false) => std::process::exit(2),
        None => std::process::exit(3),
    }
}

fn corpus() -> Vec<String> {
    let path = std::env::var("HPX_RELIABILITY_CORPUS").unwrap_or_else(|_| {
        format!(
            "{}/tests/data/compat_corpus.txt",
            env!("CARGO_MANIFEST_DIR")
        )
    });
    std::fs::read_to_string(path)
        .expect("corpus readable")
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| line.split('|').next().unwrap_or(line).trim().to_string())
        .collect()
}

#[test]
#[ignore = "network: live reliability sweep"]
fn reliability_sweep() {
    let bin = std::env::current_exe().expect("test binary");
    let timeout = std::env::var("HPX_RELIABILITY_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map_or(Duration::from_secs(60), Duration::from_secs);
    let mut rows = Vec::new();
    let mut crashes = 0usize;
    let mut timeouts = 0usize;

    for url in corpus() {
        let started = Instant::now();
        let mut child = Command::new(&bin)
            .args(["--ignored", "--exact", "reliability_worker", "--nocapture"])
            .env("HPX_RELIABILITY_URL", &url)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn reliability worker");
        let mut stdout = child.stdout.take().expect("stdout");
        let mut stderr = child.stderr.take().expect("stderr");
        let stdout_reader = std::thread::spawn(move || {
            let mut buffer = Vec::new();
            let _ = stdout.read_to_end(&mut buffer);
            buffer
        });
        let stderr_reader = std::thread::spawn(move || {
            let mut buffer = Vec::new();
            let _ = stderr.read_to_end(&mut buffer);
            buffer
        });
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                Err(_) => break None,
            }
        };
        let stdout = stdout_reader.join().unwrap_or_default();
        let stderr = stderr_reader.join().unwrap_or_default();
        let code = status.and_then(|status| status.code());
        let (kind, detail) = match (status, code) {
            (None, _) => {
                timeouts += 1;
                ("TIMEOUT".to_string(), "killed after deadline".to_string())
            }
            (Some(_), Some(0)) => ("PASS".to_string(), String::new()),
            (Some(_), Some(2)) => ("EMPTY".to_string(), "no visible text".to_string()),
            (Some(_), Some(3)) => (
                "FETCH_ERR".to_string(),
                String::from_utf8_lossy(&stderr)
                    .lines()
                    .last()
                    .unwrap_or("")
                    .to_string(),
            ),
            (Some(_), Some(101)) => {
                crashes += 1;
                (
                    "PANIC".to_string(),
                    String::from_utf8_lossy(&stderr)
                        .lines()
                        .last()
                        .unwrap_or("")
                        .to_string(),
                )
            }
            (Some(_), _) => {
                crashes += 1;
                ("CRASH".to_string(), format!("signal/exit {code:?}"))
            }
        };
        rows.push((
            url,
            kind,
            stdout.len(),
            started.elapsed().as_millis(),
            detail,
        ));
    }

    let total = rows.len();
    let passed = rows.iter().filter(|row| row.1 == "PASS").count();
    let rate = passed
        .checked_mul(100)
        .and_then(|value| value.checked_div(total))
        .unwrap_or(0);
    let mut report = String::from("# Reliability sweep\n\n");
    report.push_str(&format!(
        "URLs: {total} · PASS: {passed} · pass rate: {rate}% · crashes: {crashes} · timeouts: {timeouts}\n\n"
    ));
    report.push_str("| URL | result | bytes | ms | detail |\n|---|---|---|---|---|\n");
    for (url, kind, bytes, ms, detail) in &rows {
        report.push_str(&format!("| {url} | {kind} | {bytes} | {ms} | {detail} |\n"));
    }
    let path = format!(
        "{}/../../target/reliability-report.md",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::write(path, report).expect("write report");
    assert_eq!(crashes, 0, "reliability sweep found crashes");
    assert_eq!(timeouts, 0, "reliability sweep found hard timeouts");
}
