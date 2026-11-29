# hpx-wpt

Opt-in runner for a small, pinned subset of the [Web Platform
Tests](https://github.com/web-platform-tests/wpt) against `hpx-browser`.

WPT is not vendored and is not part of the default test suite: the checkout is
large, and its harness expects features this engine is still growing. The
runner pins the revision it was written against
(`WPT_REVISION` in `src/lib.rs`) and refuses to run against a different
checkout unless `--allow-revision-mismatch` is passed.

## Usage

```bash
# One-time checkout at the pinned revision
git clone https://github.com/web-platform-tests/wpt wpt
git -C wpt checkout 03f14d4780c4d981bc84c65679b18e9327a1affe

# Run the curated list and write target/wpt-report.json
just wpt
# or
cargo run -p hpx-wpt -- --root wpt
```

The report contains per-file status (`PASS`, `FAIL`, `TIMEOUT`, `MISSING`,
`ERROR`), every subtest and its message, and the aggregate subtest pass rate.

## Test list

`tests.list` holds one repository-relative path per line; blank lines and `#`
comments are ignored. Files missing from the checkout are reported as
`MISSING` rather than failing the run, so the list tolerates WPT renames.

## How it works

The runner serves the checkout over loopback, injects a completion callback
that records `testharness.js` results on `window.__hpx_wpt`, navigates each
page, pumps the JavaScript event loop until the harness finishes (bounded by
`--timeout`), and reads the JSON report back through `Runtime.evaluate`.
