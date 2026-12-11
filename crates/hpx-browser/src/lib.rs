//! Headless browser engine for hpx: HTML parsing, rendering, CDP, and canvas support.
//!
//! # Lint policy
//!
//! The workspace denies blanket `#[allow]` attributes, so this crate uses
//! `#[expect]` with an explicit reason wherever a lint group cannot be
//! satisfied yet. Every expectation is self-cleaning: once the findings are
//! gone the expectation becomes unfulfilled and the build fails, which forces
//! the suppression to be removed together with the fix.

#![deny(unsafe_code)]
// The public API is documented incrementally; the expectation is crate-scoped
// because the findings are spread over every module.
#![expect(
    missing_docs,
    reason = "public API documentation is written incrementally"
)]
#![expect(
    missing_debug_implementations,
    reason = "Debug impls are added together with the API documentation"
)]
#![expect(
    clippy::cargo,
    reason = "dependency metadata lints are handled in a dedicated dependency pass"
)]
#![expect(
    rustdoc::invalid_html_tags,
    reason = "doc comments still contain unescaped generics from the port"
)]
#![cfg_attr(
    all(test, feature = "v8"),
    expect(clippy::cast_lossless, reason = "unit tests may use lossless casts")
)]
#![cfg_attr(
    test,
    expect(
        clippy::assert_is_empty,
        clippy::expect_used,
        clippy::ignore_without_reason,
        clippy::ignored_unit_patterns,
        clippy::map_unwrap_or,
        clippy::needless_raw_string_hashes,
        clippy::panic,
        clippy::print_stdout,
        clippy::redundant_clone,
        clippy::unreadable_literal,
        clippy::unwrap_used,
        reason = "unit tests may panic, unwrap, and use test-only idioms"
    )
)]
pub mod challenge;
pub mod crawl;
pub mod css_engine;
pub mod dom;
pub mod extract;
pub mod html_parser;
pub mod iframe;
pub mod js_value;
pub mod layout;
pub mod markdown;
pub mod net;
pub mod page;

/// Compatibility module: `ParallelPager` is unused and will be removed in
/// `hpx-browser` 3.0.
pub mod parallel;

/// Compatibility module: `PagePool` is unused and will be removed in
/// `hpx-browser` 3.0.
pub mod pool;
pub mod resource_loader;
pub mod stealth;
pub mod tls;
pub mod utils;
pub mod visibility;

#[cfg(feature = "v8")]
pub mod js_runtime;

#[cfg(feature = "v8")]
pub mod event_loop;

#[cfg(feature = "canvas")]
pub mod canvas;

#[cfg(feature = "render")]
pub mod render;

#[cfg(feature = "extract")]
pub mod article;

#[cfg(feature = "workers")]
pub mod workers;

#[cfg(feature = "cdp")]
pub mod protocol;

#[cfg(feature = "cdp-client")]
pub mod cdp_client;

#[cfg(feature = "cdp-client")]
pub mod chrome;

#[cfg(feature = "cdp-client")]
pub mod cdp_page;

#[cfg(feature = "cdp-client")]
pub mod locator;

#[cfg(feature = "cdp-client")]
pub mod har;
