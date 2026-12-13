# hpx-h3

Vendored fork of [hyperium/h3](https://github.com/hyperium/h3) used by the
`hpx` HTTP/3 client. It adds the RFC 9220 `:protocol` pseudo-header, the
Quinn transport backend (merged from the former `hpx-h3-quinn` crate), 0-RTT
detection hooks, and optional hotpath instrumentation.

The fork point and custom patches are tracked in [`UPSTREAM.md`](UPSTREAM.md).
This crate is an internal dependency of `hpx`; most users should depend on
`hpx` with the `http3` feature instead.
