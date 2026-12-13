# hpx-http2

Vendored HTTP/2 client and server used by `hpx`. It is based on
[`http2` 0.5.20](https://crates.io/crates/http2), the fingerprint-aware fork
of [`hyperium/h2`](https://github.com/hyperium/h2), and keeps the upstream
library name `http2`.

The fork adds browser-fingerprint controls (pseudo-header ordering, SETTINGS
ordering, stream dependencies, initial window sizes) used by
`hpx-emulation`. It is built as its own workspace root so upstream
integration fixtures do not join the main workspace.
