# Upstream Tracking

- Upstream: <https://github.com/0x676e67/http2>
- Base: `http2` 0.5.20 (MIT), itself a fork of `hyperium/h2`
- Build: own workspace root (`crates/hpx-http2/Cargo.toml`)
- Merge strategy: manual cherry-pick, run `cargo test --manifest-path
  crates/hpx-http2/Cargo.toml --lib`, then the `hpx` HTTP/2 integration tests.

## Custom patches

- Pseudo-header ordering (`PseudoOrder`/`PseudoId`)
- SETTINGS ordering and fingerprint hooks
- Priority/stream-dependency controls used by emulation profiles
- Edition 2024 migration and workspace dependency alignment

Keep changes minimal and upstream-shaped. Do not enable mutation testing on
this vendored fork.
