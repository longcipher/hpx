//! Headless browser engine for hpx: HTML parsing, rendering, CDP, and canvas support.
//!
//! # Lint policy
//!
//! The workspace denies blanket `#[allow]` attributes, so this crate uses
//! `#[expect]` with an explicit reason wherever a lint group cannot be
//! satisfied yet. Every expectation is self-cleaning: once the findings are
//! gone the expectation becomes unfulfilled and the build fails, which forces
//! the suppression to be removed together with the fix.
//!
//! # Architecture
//!
//! This crate contains **two independent browser stacks**. They share the `hpx`
//! client and the `stealth` profile, but they differ in where rendering and
//! JavaScript happen:
//!
//! | | In-process stack | CDP stack |
//! |---|---|---|
//! | Entry point | [`page::Page`] | `cdp_page::CdpPage` |
//! | Renderer | `html_parser` + `css_engine` + `layout` (blitz) | External Chrome/Chromium |
//! | JavaScript | `js_runtime` / `event_loop` (V8, `v8` feature) | Chrome DevTools Protocol |
//! | Required features | `render`, optionally `v8`/`canvas` | `cdp`, `cdp-client` |
//! | Threading | V8 handles are `!Send`; keep one isolate per thread | One driver task per connection; CDP messages are `Send` |
//!
//! Choose [`page::Page`] when the page must run without an external browser
//! binary and the built-in renderer is sufficient (HTML/CSS/canvas, optional
//! JS). Choose `cdp_page::CdpPage` when the target needs real Chrome behaviour
//! (site-specific JS, extensions, exact rendering).
//!
//! Fingerprint data has exactly one source: the `hpx-emulation` crate. Profiles
//! in [`stealth`] map a label such as `chrome_147` to an
//! `hpx_emulation::Emulation`, which supplies the TLS, HTTP/1, and HTTP/2 wire
//! parameters. Do not add hard-coded cipher lists or SETTINGS tables here.
//!
//! [`page::Page`]: page::Page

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

pub mod resource_loader;
pub mod stealth;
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
