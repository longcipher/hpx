# Migrating to hpx 3.0

hpx 3.0 folds the former `hpx-transport` crate into the core crate and splits
the result into two layers:

- `hpx::transport` — generic HTTP/WebSocket/SSE/IPC mechanics. No exchange
  names or venue conventions.
- `hpx::exchange` — exchange integration built on top of the transport layer.

There is no separate exchange transport package to add, version, or keep in
sync.

## Dependency

Before:

```toml
hpx = "2"
hpx-transport = "2"
```

After:

```toml
hpx = { version = "3", features = ["exchange-full"] }
```

`exchange-full` enables the complete exchange layer (including the generic
transports). Use `transport-full` when you only need the generic adapters.

| Feature | Contents |
| --- | --- |
| `transport` | typed errors, backoff, typed responses, fan-out, HTTP/connect adapters |
| `transport-rate-limit` | generic GCRA admission control |
| `transport-ws` | generic WebSocket supervisor |
| `transport-ipc` | Unix socket / Windows named pipe transport |
| `transport-metrics` | OpenTelemetry metrics |
| `transport-full` | all generic transport adapters except metrics |
| `exchange` | signed REST, exchange auth, quotas, book sync, split SSE |
| `exchange-full` | exchange layer plus IPC gateways |

## Import mapping

| Before | After |
| --- | --- |
| `hpx_transport::auth` | `hpx::exchange::auth` |
| `hpx_transport::exchange` | `hpx::exchange::rest` |
| `hpx_transport::websocket` | `hpx::transport::ws` (or `hpx::exchange::ws`) |
| `hpx_transport::sse` | `hpx::exchange::sse` |
| `hpx_transport::rate_limit` | `hpx::transport::rate_limit` |
| `hpx_transport::typed` | `hpx::transport::typed` |
| `hpx_transport::fanout` | `hpx::transport::fanout` |
| `hpx_transport::error` | `hpx::transport::error` |
| `hpx_transport::NoAuth` | `hpx::exchange::auth::NoAuth` |
| `hpx_transport::RestClient` | `hpx::exchange::rest::RestClient` |

The dependency-free governance layer that briefly lived in the workspace
`hpx-transport` crate moved to `hpx::exchange`:

- `hpx::exchange::quota` — server-calibrated quota pools.
- `hpx::exchange::message_signer` — per-message dynamic authentication.
- `hpx::exchange::book` — order-book snapshot/delta alignment.

## Generic transport changes

- `hpx::transport::websocket` is now `hpx::transport::ws`; the old module name
  is a deprecated re-export.
- `RateLimitCategory` is now `RateLimitClass` with generic classes
  `Read`, `AuthenticatedRead`, `Write`, `Stream`, and `Custom`. The exchange
  REST client maps public reads to `Read`, credentialed reads to
  `AuthenticatedRead`, mutations to `Write`, and streams to `Stream`.
- `HttpTransport`, `TransportConnect`, and `IpcTransport` are generic; they do
  not depend on exchange auth, quotas, or order books.

## WebSocket changes

The low-level `hpx::ws` API is unchanged. The supervisor is
`hpx::transport::ws` and keeps the `Connection`/`ConnectionHandle`/
`ConnectionStream` split, request/response correlation, topic subscriptions,
reconnect/backoff, auth-on-connect, and keyed/typed supervisors.

`WsConfig::max_message_size` is now passed to the underlying hpx WebSocket
handshake, so the supervisor's configured limit (16 MiB by default) is no
longer pre-empted by the low-level 1 MiB default.

## SSE changes

The generic `hpx::sse` parser and reconnecting stream are unchanged. The
split `SseConnection`/`SseHandle`/`SseStream` implementation moved to
`hpx::exchange::sse`.

`exchange::sse::SseConfig` gained an optional `client` field. Reuse one
hardened connection policy across REST and SSE:

```rust
use hpx::exchange::rest::RestConfig;
use hpx::exchange::sse::SseConfig;

let rest = RestConfig::new("https://api.exchange.com")
    .timeout(std::time::Duration::from_secs(10));
let client = rest.build_client()?;

let sse = SseConfig::new("https://api.exchange.com/v1/stream")
    .client(client);
```

## New transport contracts

- `hpx::transport::http::{HttpTransport, HttpConnect, HttpResponse}` — a
  typed HTTP adapter with base-URL joining, streaming response-size bounds,
  and `Retry-After` classification.
- `hpx::transport::connect::TransportConnect` — reusable connection
  descriptors implemented by HTTP, WebSocket, and IPC.
- `hpx::transport::ipc::{IpcTransport, IpcConnect, IpcConfig, IpcFraming}` —
  newline- or length-prefixed framing over local sockets.

## Versioning note

The removed crate must not publish a 3.0 release. Its last published version
(`2.4.1`) was a different exchange toolkit; keeping the name would create a
silent SemVer break. Use `hpx` 3.0 directly.
