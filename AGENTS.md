# hpx Agent Instructions

## Non-negotiables

- Surgical edits only: every changed line must trace to the request. No drive-by refactors, no reformatting untouched code, no deleting pre-existing dead code (mention it instead).
- Fix root causes. Never silence a warning, weaken a check, or patch a symptom to make a gate pass.
- Never report completion while any `just` gate below fails. Report the failure verbatim and stop.
- Stop and ask when a request is ambiguous, conflicts with existing conventions, or requires credentials, publishing, or destructive operations.
- When a correction reveals a missing rule, add one specific rule here ("always X for Y", never "be careful with Y"); delete rules that never catch real errors.

## Scope

- `crates/hpx` is the core HTTP client plus the generic `transport` module (HTTP/WS/IPC primitives, typed errors, backoff, GCRA) and the `exchange` module (signed REST, exchange auth, quotas, order books, split SSE); `crates/hpx-browser` the headless browser engine; `crates/hpx-mcp` the stdio MCP server; `crates/hpx-wpt` the opt-in fixed-revision Web Platform Tests runner; `crates/hpx-dl` the segmented download engine; `crates/hpx-emulation` the browser fingerprint profiles; `crates/hpx-h3` a vendored `hyperium/h3` fork; `crates/hpx-http2` a vendored `0x676e67/http2` fork (HTTP/2 fingerprint extensions) built outside the workspace; `crates/hpx-streams` the response-stream codecs; `crates/yawc` (package `hpx-yawc`) the WebSocket client/server.
- `bin/hpx-cli` is the CLI; `bin/hpxless` is the standalone CDP-compatible browser server.
- `crates/yawc/yawcc` is its own workspace root and is not part of this workspace.
- The `fuzz` directories under `crates/*/fuzz` are excluded from the workspace on purpose: they pin their own graph, need nightly, and use `libfuzzer-sys`.
- `specs/` holds feature design specs and `docs/` holds design docs; both are historical context, not runtime configuration.
- English only in code, comments, docs, and commit messages.

## Execution

- Parallelize aggressively: dispatch subagents for independent research, exploration, and implementation.
- NEVER run two `cargo` commands concurrently, and never overlap file edits with a running `cargo` command (`target/` file lock): finish edits, wait, then run.
- NEVER use `git worktree`. Edit the current branch in place.
- TDD for behavior changes: failing test first, smallest change to pass, then run the mutation gate only when the current spec task declares `Mutation:`, and fix surviving mutants.

## Verification loop

After each feature or bug fix, in order; any failure means the task is not done:

```bash
just format
just lint
just test
just test-rustls
just doctest
```

`just test-all` is the nightly CI aggregator: fast nextest run, slow-test run, and doctests.

Commit hooks run in two stages (`just hooks` runs both). Pre-commit runs the
fast checks: fmt, cargo sort, rumdl, file hygiene, and Kingfisher. Pre-push runs
clippy with `-D warnings`, the nextest suite, doctests, and the rustls-backend
tests, so per-push CI runs `cargo check` and `cargo deny check` (supply-chain)
and the full gate runs nightly.

Never commit a real credential: keep `.env` and `.envrc` untracked, and
commit a placeholder `.env.example` instead.

Mutation testing is intentionally absent from the default loop and from CI. When a spec task
declares `Mutation: <src-glob>`, follow the `/pb-build` gate: write the changed file's diff to a
temp file and run `cargo mutants --in-diff <diff-file>` for that file only, with at most 3 files /
60 mutants / 300 s. Never add a whole-repo mutation recipe: `just check-mutation-scope` fails
`just lint` when an unbounded mutation command appears in a build or CI file.

`just test` runs `cargo nextest` with the default filter, which skips doctests and the three slow benchmark-style tests. `just doctest` runs `cargo test --workspace --all-features --doc`; `just test-slow` runs the excluded tests. All three run in `just test-all`.

`--all-features` enables `boring-tls`, which compiles the rustls backend (`tls/rustls.rs`) out; `just test-rustls` is the only gate that runs it.

## Workspace rules

- Never hand-type dependency versions. Add per-crate deps with `cargo add <crate> -p <crate>`. Shared deps go into root `[workspace.dependencies]` — numeric versions only, no features — and are referenced with `dep = { workspace = true }`.
- The local crates in `[workspace.dependencies]` must keep literal `version` fields: Cargo cannot inherit `[workspace.package].version` there. On a version bump, update `[workspace.package]` and those lines together.
- The toolchain is stable Rust 1.100.1 pinned in `rust-toolchain.toml`; CI installs that toolchain and the Justfile runs plain `cargo`, so local runs, CI and the CodSpeed baseline use the same compiler. Never add `+nightly` or a floating override that bypasses the pin; the explicit `+1.100.x` MSRV/benchmark jobs are intentional, and the fuzz/Miri recipes are the only `+nightly` users. Bump the patch version on purpose, in its own change.
- `.cargo/config.toml` sets `rustc-wrapper = "kache"` and the resolver/cooldown keys. Unset the compiler wrapper when invoking clippy manually (`RUSTC_WRAPPER=`), exactly as the Justfile does; CI also clears `RUSTC_WRAPPER` and `CARGO_BUILD_RUSTC_WRAPPER`.
- On aarch64 macOS the config pins `clang` plus `ld64.lld`; do not switch the linker without re-measuring link times.
- Workspace lints deny `unwrap_used`, `expect_used`, `panic`, `allow_attributes`, `todo`, `unimplemented`, `dbg_macro`, `print_stdout`, and `print_stderr`. The only escape hatch is `#[expect(lint, reason = "...")]`; the binaries use it for stdout output.
- `wildcard_imports` is allowed only for the generated browser profile modules; every other module must name its imports.
- `cognitive_complexity` is off on purpose: turning it on surfaces dozens of pre-existing violations in the protocol parsers and state machines and needs a separate, measured refactor.
- Cargo's native `unused_dependencies` lint is the unused-dependency gate; `getrandom` is declared for wasm builds only, in `crates/yawc`'s wasm32 target-specific dependencies.
- Mutation testing is configured in `.cargo/mutants.toml` (nextest as the test tool, vendored `crates/hpx-h3` excluded). A surviving mutant means a missing assertion.
- Building the browser stack needs the native packages `libfreetype-dev` and `libfontconfig1-dev`.
- Workspace MSRV is Rust 1.100.1. Prefer newly stabilized features and APIs over older workarounds; do not add feature gates for anything already stable in 1.100.
- `[workspace.lints.cargo]` enables Cargo's native `unused_dependencies` lint, the only unused-dependency check; do not reintroduce a third-party checker. Its level is `warn`, and `.cargo/config.toml` sets `build.warnings = "deny"` so a finding fails the gate.
- `.cargo/config.toml` sets resolver `incompatible-rust-versions = "fallback"` (MSRV-aligned resolution) and `registry.global-min-publish-age = "2 days"` (Rust 1.100 dependency cooldown); keep both. `just check-config-docs` asserts these keys are active rather than commented out.
- Always set `CARGO_RESOLVER_INCOMPATIBLE_PUBLISH_AGE=allow` inside the `just publish` recipe, never globally: a release publishes interdependent crates seconds apart, so the cooldown rejects the workspace's own just-published dependencies.
- `just no-test-deps` keeps `proptest`, `arbitrary` and `test-fuzz` out of the default dependency graph of the `hpx` crate.
- `just check-feature-matrix` (`cargo hack --each-feature`) is a diagnostic, not a gate: `hpx --no-default-features` and `hpx-streams --features hotpath` still have pre-existing feature debt. `just check-feature-propagation` (`zepter`) is a blocking nightly gate for feature forwarding between workspace crates. `just check-publish-features` still reproduces `cargo publish --verify` exactly.
- Nightly CI has an explicit MSRV 1.100.1 job that clears `RUSTFLAGS` and the compiler wrapper before checking at the MSRV. Nightly `just ci` also runs `check-feature-lints` (`cargo clippy` on the feature sets real consumers select); both are part of the full gate.

## Dependency choices

- This workspace *is* the HTTP client: never add `reqwest` or `hyper` as a new direct dependency.
- TLS backends: BoringSSL is the default, with `rustls-tls` and `openssl-tls` alternatives. Keep the backend behind the existing abstraction.
- WebSocket: the `hpx-yawc` crate, not `tokio-tungstenite`.
- Browser fingerprints: `hpx-emulation` supplies the profiles; do not hard-code JA3/JA4 values in call sites.
- Concurrent map/set: `scc`; read-heavy shared state: `arc-swap`. Never `dashmap`.
- Rate limiting: `governor`; parsers: `winnow`; network buffers: `bytes`.
- `hpx-dl` persists its queue in SQLite through `sqlx` runtime queries (`sqlx::query`, never the compile-time `query!` macros).
- Errors: `thiserror` in `crates/`, `eyre` in `bin/`. Concrete error types through `?`; no string errors.
- Logging: `tracing` only. Never `log`.
- Forbidden by default: `anyhow`, `log`, `reqwest`, `dashmap`.

## Code conventions

- Every new capability lands behind a `hpx` feature flag; the `hft` and `stealth` presets are the supported bundles, so a new flag must state whether it belongs in either.
- `--all-features` builds must stay green on macOS: BoringSSL FIPS is intentionally disabled because its `objcopy` step needs GNU `objcopy`.
- `hpx-h3` is a vendored fork: keep changes minimal and upstream-shaped, and never enable mutation testing on it.
- Fuzz targets are per crate under `crates/<crate>/fuzz`; build them with `just fuzz-build` and gate them with `just fuzz-smoke`. A crash is a finding, not a flake.
- Publishing order is dependency order: `hpx-http2`, `hpx-yawc`, `hpx-h3`, `hpx`, `hpx-browser`, `hpx-dl`, `hpx-emulation`, `hpx-streams`, `hpx-mcp`, `hpxless`, `hpx-cli`. Use `just publish`.
- Always keep `check-publish-features` as a dependency of both `just ci` and `just publish` when touching features or publishing: `cargo check --workspace --all-features` unifies workspace features, so only an isolated `cargo check -p <crate>` per publishable crate reproduces the feature set that `cargo publish --verify` compiles.
- Always strip the brackets from an IPv6 literal before using it as a TLS server name, a DNS query or a SOCKS address, and add them back (only if missing) when building `host:port` authorities or dial targets: `http::Uri::host` and `Url::host_str` both keep the brackets, so `ServerName::try_from(uri.host())` fails for `[::1]`.

## Performance

- Do not clone large values to read them. Borrow, `take`, or share through `Arc`; getters return references.
- Cap any length derived from untrusted input before `Vec::with_capacity` or a loop. This applies to protocol parsers (`h1`, `h2`, `h3`), CDP messages, and PAC scripts.
- Do not read the same state or socket value twice; build optional data lazily when only some paths need it.
- Prefer `const fn` and `#[inline]` for tiny accessors on hot paths. Every `unsafe` block carries a `// SAFETY:` comment stating the invariant.
- Never commit `#[ignore]` manual performance tests. Write a bench and report measured results; benchmark baselines are only meaningful with the pinned toolchain.
- Do not add a wrapper, trait, enum, or type alias with a single use. The exception is a type alias that replaces `#[allow(clippy::type_complexity)]`.
- Use combined `if let` chains instead of nesting, and `let Some(x) = x else { return };` for early exits.
- Put doc comments before attributes (`///` before `#[derive]`); keep imports at module scope, and use `use super::*;` in test modules.
- Assert exact errors and messages (snapbox-style) rather than `.contains(...)`.

## Agent rule layout

- This file is the single source of truth for the workspace. Reviewer-enforced style rules live in `.agents/skills/hpx-rust-style/SKILL.md`; load it before writing, refactoring, or reviewing Rust.
- `crates/hpx-browser/AGENTS.md` governs the browser engine, and `crates/hpx-h3/AGENTS.md` governs the vendored H3 fork. Read the nested file before changing that directory; the nested file may only add rules, never contradict this one.
- `just check-agents-md` verifies that every workspace crate is documented here and that all referenced rule files exist.
