//! CPU-bound harness for the HTML parser and DOM builder.
//!
//! Parses the same generated document repeatedly and reports wall time and
//! throughput. Run one size at a time so hotpath reports are comparable:
//!
//! ```text
//! cargo run --release -p hpx-browser --example hotpath_parse \
//!   --features hotpath -- large
//! ```
//!
//! `HPX_PARSE_ITERS` overrides the iteration count. `HOTPATH_OUTPUT_PATH` and
//! `HOTPATH_OUTPUT_FORMAT` select the hotpath report destination.

#![expect(
    clippy::print_stdout,
    clippy::unwrap_used,
    reason = "benchmark harness prints its measurements"
)]
#![allow(
    clippy::allow_attributes,
    clippy::cast_precision_loss,
    clippy::items_after_test_module,
    clippy::panic,
    clippy::redundant_clone,
    missing_docs,
    unfulfilled_lint_expectations
)]

use std::{hint::black_box, time::Instant};

use hpx_browser::html_parser::parse_html;

fn document(size: &str) -> String {
    match size {
        "small" => "<html><head><title>t</title></head><body><p>hello</p></body></html>".to_owned(),
        "medium" => format!(
            "<html><head><title>test</title></head><body>{}</body></html>",
            "<p>line</p>".repeat(500)
        ),
        "large" => format!(
            "<html><head><title>test</title></head><body>{}</body></html>",
            "<div class=\"item\"><span>content</span><a href=\"#\">link</a></div>".repeat(2000)
        ),
        other => panic!("unknown size {other}"),
    }
}

fn iterations(size: &str) -> usize {
    std::env::var("HPX_PARSE_ITERS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(match size {
            "small" => 100,
            "medium" => 100,
            _ => 20,
        })
}

fn main() {
    let size = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "small".to_owned());
    let html = document(&size);
    let iters = iterations(&size).max(1);

    #[cfg(feature = "hotpath")]
    let _guard = hotpath::HotpathGuardBuilder::new("hpx_browser_parse").build();

    // Warm the parser's lazily initialized state before timing.
    black_box(parse_html(&html));

    let start = Instant::now();
    for _ in 0..iters {
        black_box(parse_html(&html));
    }
    let elapsed = start.elapsed();
    println!(
        "[{size}] bytes={} iters={iters} elapsed={elapsed:?} per_parse={:?}",
        html.len(),
        elapsed / u32::try_from(iters).unwrap()
    );
}
