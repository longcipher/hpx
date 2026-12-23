# Changelog

## 3.0.4

### Changed

- Replaced `boa_engine` with `rquickjs` for the PAC script engine (removing the
  `hpx/boa_engine` feature and the `DioxusLabs/boa` git dependency) so the
  published `hpx` crate no longer conflicts with the ICU4X 2.4 stack required
  by Blitz `0.3.0-beta.8`.

### Fixed

- Resolved the yanked `saa 5.6.6` lock entry to `5.6.9` so the supply-chain
  advisory gate passes.
- Workspace version is 3.0.4, including the excluded `hpx-http2` crate.

## 3.0.3

### Changed

- Updated workspace dependencies to the latest versions compatible with the
  pinned Rust 1.100.1 toolchain and the two-day publish cooldown, including
  Tokio 1.55, BoringSSL 5.7.2, OpenSSL 0.10.83, tracing 0.1.45, scc 3.9.8,
  skia-safe 0.159, quick-xml 0.43 and printpdf 0.14.
- Upgraded the Blitz stack to `0.3.0-beta.8` along with Parley 0.14,
  Taffy 0.17, AnyRender 0.16, Vello CPU 0.20 and ICU4X 2.4; replaced
  `BaseDocument::resolve` with `resolve_at_time_origin` at the two call sites.
- Switched `boa_engine` (PAC scripts) to the `DioxusLabs/boa` fork carrying
  ICU4X 2.4 support until upstream Boa catches up, and allowed that git
  source in `deny.toml`.
- Workspace version is 3.0.3, including the excluded `hpx-http2` crate.

## 3.0.2

### Added

- Feature-gated hotpath profiling across the workspace: measured functions
  (`QuotaPool::try_acquire`, emulation profile builds), mutex wait/acquire
  (quota windows), channel throughput and latency (SSE command/event),
  stream yields (download body), byte-level I/O (checksum reads) and SQL
  query timings (CLI `--storage-path`), behind the per-crate `hotpath`,
  `hotpath-alloc` and `hotpath-callgrind` features.
- The `hotpath-rs` agent skill with its install lock file.

### Changed

- All criterion benchmarks use upstream `criterion` 0.8.2 through the
  `hotpath::criterion` adapters; the CodSpeed CI workflow is removed.
- Workspace version is 3.0.2, including the excluded `hpx-http2` crate.

## 3.0.1

### Fixed

- `hpx` builds with default features again; `dns::DnsError` no longer requires
  the `transport`-gated `thiserror` dependency.
- `SegmentDownloader::with_max_concurrency` clamps to
  `Semaphore::MAX_PERMITS` instead of panicking on an excessive value.
- `Retry-After` parsing rejects negative time components and years outside the
  four-digit IMF-fixdate range instead of shifting or overflowing the
  timestamp.
- Removed dead token-tracking state from `RateLimiter` and the stale doc link
  to the deleted `available()` method.
- The `hpx` / `hpx-browser` READMEs and the migration guide no longer document
  removed features and modules.

### Changed

- Workspace version is 3.0.1, including the excluded `hpx-http2` crate.

## 3.0.0 — Exchange transport consolidation

### Breaking changes

- The standalone `hpx-transport` crate is removed. Generic mechanics now
  live in `hpx::transport` and exchange conventions in `hpx::exchange`, both
  enabled by the `transport-*` / `exchange` feature family. Migrate
  `hpx_transport::auth` → `hpx::exchange::auth`,
  `hpx_transport::exchange` → `hpx::exchange::rest`,
  `hpx_transport::websocket` → `hpx::transport::ws`,
  `hpx_transport::sse` → `hpx::exchange::sse`, and
  `hpx_transport::rate_limit` → `hpx::transport::rate_limit`. The
  dependency-free quota/auth/book policy layer moved to
  `hpx::exchange::{quota, message_signer, book}`.
- `hpx::transport::ws` is the generic WebSocket supervisor; the low-level
  `hpx::ws` WebSocket client is unchanged. Exchange-facing aliases live under
  `hpx::exchange::ws`.
- `SseConfig` gained an optional preconfigured `Client`; use
  `RestConfig::build_client` to share one connection policy across REST and
  SSE.

### Added

- **Alloy-inspired transport primitives**:
  - `transport::http::{HttpTransport, HttpConnect, HttpResponse,
    HttpTransportSettings}` — a typed HTTP adapter with base-URL joining,
    streaming response-size bounds, and status/Retry-After classification.
  - `transport::connect::TransportConnect` — reusable connection descriptors
    implemented by HTTP, WebSocket, and IPC transports.
  - `transport::ipc::{IpcTransport, IpcConnect, IpcConfig, IpcFraming}` —
    newline- or length-prefixed framed transport over Unix domain sockets and
    Windows named pipes.
- **Exchange REST client**: `exchange::rest::{RestClient, RestConfig,
  ExchangeClient}` with HMAC/API-key/bearer/composite signing, per-request
  GCRA admission control, typed envelopes, and microsecond latency probes.
- **Generic WebSocket supervisor**: reconnect with jittered backoff,
  request/response correlation, topic subscriptions, auth-on-connect,
  resubscribe on reconnect, broadcast-lag resync, and keyed/typed supervisors.
- **Exchange SSE split connection**: `exchange::sse::{SseConnection, SseHandle, SseStream}`,
  protocol handlers, Last-Event-ID reconnect, POST bodies, and optional
  shared-client reuse.
- **Exchange governance layer**: server-calibrated quota pools, dynamic
  per-message signers, and order-book snapshot/delta alignment under
  `hpx::exchange`.
- **Feature family**: generic `transport`, `transport-rate-limit`,
  `transport-ws`, `transport-ipc`, `transport-metrics`, `transport-full`;
  exchange `exchange`, `exchange-full`. `hft` and `stealth` enable
  `exchange-full`.

### Changed

- Workspace version is 3.0.0, including the excluded `hpx-http2` crate.
- `just publish` no longer includes `hpx-transport`.

## 2.6.2

_This version was tagged locally but not published; its changes ship in 3.0.0._

### Added

- **HTTP/3 support** (feature-gated behind `http3` feature flag). Enable with `--features http3`.
  - Uses `quinn` for QUIC transport and `h3` crate for HTTP/3 framing.
  - `Client::builder().http3_only()` and `http3_prior_knowledge()` builder methods for HTTP/3 prior knowledge (RFC 9114 §3.1.1).
  - `Http3Options` for configuring QPACK, max field section size, and QUIC transport parameters (Chrome 143 baseline defaults).
  - `QuicConfig` for custom QUIC transport settings (low-level escape hatch over `quinn::TransportConfig`).
  - `H3Error` enum with 12 typed error variants (`Handshake`, `Framing`, `StreamReset`, `IdleClose`, `ZeroRttRejected`, `MigrationFailed`, `VersionNegotiationFailed`, `FlowControl`, `MaxConcurrentStreamsExceeded`, `GoAwayDrained`, `AltSvcUnreachable`, `Other`) exposed at crate root.
  - 13 integration tests covering ALPN negotiation, concurrent requests, streaming body, STOP_SENDING, reconnection, connection failure, and graceful shutdown.
  - Criterion benchmark for h3 vs h2 throughput comparison.
  - Alt-Svc discovery (RFC 7838): `AltSvcCache`, automatic h2→h3 upgrade via Alt-Svc headers, `prefer_http3()` builder method.
  - `H3FailureTracker` circuit breaker with 60s cooldown for QUIC connection failures.
  - 0-RTT resumption support (best-effort optimization, `enable_0rtt` in `Http3Options`).
  - Connection idle timeout with graceful GOAWAY shutdown.
  - WebSocket-over-h3 via Extended CONNECT (RFC 9220) with full WebSocket framing (text, binary, ping, pong, close), `H3WebSocket` transport.
  - Browser emulation macros for HTTP/3: Chrome 96/143, Firefox 88, Safari 14, Edge 96 with `http3_options` and QUIC transport parameter fingerprints.
  - `--http3`, `--prefer-http3`, `--emulation` CLI flags via `hpx-cli` crate.
  - HTTP/1 RFC gap closures: 100-continue (RFC 9110 §10.1.1), smuggling rejection (RFC 9112 §3.3), obs-fold rejected (RFC 9112 §2.3).
  - WebSocket permessage-deflate extension (RFC 7692) with compression/decompression and context takeover support.
  - Known limitations: no Alt-Svc over h1, WebSocket deflate requires the `ws` (or `ws-yawc`) feature.
- **Exchange transport governance (`hpx::transport`)** — a dependency-free policy layer for HFT adapters.
  - Three independent quota dimensions (`IpWeight`, `Order`, `WebSocketFrame`) with lazy fixed windows, server-header calibration (`X-MBX-USED-WEIGHT-1M`, `X-MBX-ORDER-COUNT-1M`) and `Retry-After` backoff.
  - Per-message dynamic authentication hooks (`MessageSigner`, `NonReusableSigner`, `StaticToken`) for short-lived per-subscription JWTs.
  - Snapshot + buffered-delta order-book alignment (`BookSync`) with sequence-gap detection and resync.
- **FIX SBE streaming** (`hpx-streams/sbe`) — zero-copy length-prefixed envelopes (`SbeCodec`, `SbeMessage`) and `Accept` / `X-MBX-SBE` schema negotiation with `406`/`415` JSON fallback.
- **Borrowed JSON frames** (`hpx-streams/borrowed-json`) — `BorrowedJsonFrame` path lookups over the `simd-json` tape with no per-field allocation.
- **Chrome 150–152 emulation profiles** — ML-DSA `SignatureScheme` codepoints, signature-algorithm GREASE and the `trust_anchors` (`0xCA34`) extension, covered by wire-level ClientHello tests.
- **Emulation fingerprint self-check** (`hpx_emulation::verify`) — independent JA4H, ordered-header and Akamai HTTP/2 signatures with golden-value tests.
- **Low-latency TCP tuning** — `TcpTuning` (`SO_BUSY_POLL`, `SO_INCOMING_CPU`, `SO_PRIORITY`, `TCP_QUICKACK`) applied at connect time, plus `QuickAckStream` / `QuickAckRead` re-arming after reads.
- **Pool prewarming and stale bounds** — `pool_stale_after()` retires half-open idle sockets and backgrounds a replacement in the last tenth of the retirement window.
- **`simd-mask` opt-in for `hpx-yawc`** — AVX2 (runtime-detected, ≥ 64 B) and NEON (≥ 64 KiB on aarch64) XOR masking.
  - The default dispatcher now always uses the 64-bit word path, which measures 12–15% faster than the 32-bit path at 1 KiB and avoids the `align_to_mut` prefix/suffix handling.

### Changed

- `hpx-yawc` now declares and ships the MPL-2.0 license of its upstream fork instead of the workspace Apache-2.0.
- `hpx::Error` now preserves the concrete transport kind (`is_io`, `is_body_write`, `is_shutdown`, `is_http2`) for core failures instead of flattening them into a request error; `is_request()` is `false` for those errors and the display text changes accordingly.
- HTTP/1 chunked trailers carrying `Content-Length`, `Transfer-Encoding`, or `Trailer` are rejected as invalid framing instead of being surfaced to the caller.
- `hpx-dl`'s `EngineConfig` is `#[non_exhaustive]` and exposes `scheduler_coalesce_delay` (default 50 ms) as a public configuration field. The `hpx-cli dl` command overrides it to 5 ms. Existing users must configure it through `EngineBuilder`.
- The hpx CLI build and hpx-dl example builds now also lint the feature sets real consumers select (`check-feature-lints`). Per-push CI runs `cargo deny check` in addition to `cargo check`.

### Fixed

- `hpx-browser`'s proxy integration test now compiles with default features; the `v8` and `socks` imports are gated like the tests that use them.
- `hpx::transport::message_signer`'s `NonReusableSigner` now serializes the interval check and uses `Option<u64>` instead of treating timestamp zero as "never issued".
- SBE decoding uses checked length/offset arithmetic, so a malformed envelope or a caller-supplied offset cannot wrap or panic.
- `TcpTuning::apply` keeps applying the remaining options when one is unsupported by the kernel or container, and reports the first real socket error afterwards.
- The connection-pool prewarm lead is capped at half the retirement window when `stale_after` is much larger than `idle_timeout`.
- `BookSync` bounds the resync buffer (`DEFAULT_MAX_BUFFERED_DELTAS`, configurable with `with_max_buffered`) and reports `BufferLimitReached` instead of growing without limit.
- CSP host-source expressions with a path now enforce that path when matching URLs; previously the path was parsed but ignored, allowing resources outside the declared directory.
- QPACK Huffman encoding no longer uses a thread-local scratch buffer; each encoder instance owns its scratch, removing a reentrancy panic and cross-connection coupling.
- CSV frame decoding resets the `csv_core` reader on every error path and shrinks reused buffers after large records.
