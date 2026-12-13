# Upstream Tracking

- Upstream: <https://github.com/infinitefield/yawc>
- Base: `yawc` 0.5.0 (MPL-2.0)
- License: MPL-2.0, inherited file-by-file from upstream
- Vendored into `hpx` as package `hpx-yawc`

## Custom patches

- hpx `Upgraded` transport integration
- Proxy and SOCKS5 connector wiring
- HTTP/2 extended CONNECT (RFC 8441) support
- hotpath instrumentation and optional `simd-mask`
- `zlib` backend selection
- Workspace dependency alignment and lint policy

Keep changes minimal and upstream-shaped. The MPL notices and upstream
LICENSE are shipped with the crate.
