//! `hpx-wpt` — run a pinned WPT subset through hpx-browser.

#![expect(clippy::print_stdout, reason = "CLI report summary")]

use std::{path::PathBuf, time::Duration};

use clap::Parser;
use hpx_wpt::{WPT_REVISION, checkout_revision, read_list, run};

#[derive(Debug, Parser)]
#[command(name = "hpx-wpt", about = "Fixed-revision WPT runner")]
struct Cli {
    /// Path to the web-platform-tests checkout.
    #[arg(long, env = "HPX_WPT_ROOT", default_value = "wpt")]
    root: PathBuf,
    /// Test list file.
    #[arg(long, default_value = "crates/hpx-wpt/tests.list")]
    list: PathBuf,
    /// Per-test timeout in seconds.
    #[arg(long, default_value_t = 30)]
    timeout: u64,
    /// Allow a checkout revision different from the pinned one.
    #[arg(long, default_value_t = false)]
    allow_revision_mismatch: bool,
    /// Report path.
    #[arg(long, default_value = "target/wpt-report.json")]
    report: PathBuf,
    /// Markdown report path.
    #[arg(long, default_value = "target/wpt-report.md")]
    markdown_report: PathBuf,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    if let Some(revision) = checkout_revision(&cli.root)
        && revision != WPT_REVISION
        && !cli.allow_revision_mismatch
    {
        return Err(format!(
            "WPT checkout is {revision}, expected pinned {WPT_REVISION}; pass --allow-revision-mismatch to run anyway"
        )
        .into());
    }
    let tests = read_list(&cli.list)?;
    let report = Box::pin(run(&cli.root, &tests, Duration::from_secs(cli.timeout))).await?;
    if let Some(parent) = cli.report.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&cli.report, serde_json::to_string_pretty(&report)?)?;
    if let Some(parent) = cli.markdown_report.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&cli.markdown_report, report.to_markdown())?;
    println!(
        "WPT {}: {}/{} subtests ({:.1}%), {} tests",
        report.revision,
        report.subtests_passed,
        report.subtests_total,
        report.pass_rate * 100.0,
        report.tests.len()
    );
    if !report.all_passed() {
        return Err(format!(
            "WPT run failed: {} of {} files did not pass",
            report.failed_files(),
            report.tests.len()
        )
        .into());
    }
    Ok(())
}
