#![deny(unused)]
#![deny(unsafe_code)]
#![deny(missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![cfg_attr(test, deny(warnings))]
// Unit tests are allowed to panic, unwrap, print, and use loose assertions.
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

//! # hpx
//!
//! An ergonomic all-in-one HTTP client for browser emulation with TLS, JA3/JA4, and HTTP/2
//! fingerprints.
//!
//! - Plain bodies, [JSON](#json), [urlencoded](#forms), multipart
//! - Cookies Store
//! - [Redirect Policy](#redirect-policies)
//! - Original Header
//! - Rotating [Proxies](#proxies)
//! - [Certificate Store](#certificate-store)
//! - [Tower](https://docs.rs/tower/latest/tower) Middleware
//! - [WebSocket](#websocket) Upgrade
//! - HTTPS via [BoringSSL](#tls)
//! - HTTP/2 over TLS [Emulation](#emulation)
//!
//! Additional learning resources include:
//!
//! - [The Rust Cookbook](https://doc.rust-lang.org/stable/book/ch00-00-introduction.html)
//!
//! ## Emulation
//!
//! The `emulation` module provides a way to simulate various browser TLS/HTTP2 fingerprints.
//!
//! ```rust,no_run
//! use hpx::BrowserProfile;
//!
//! #[tokio::main]
//! async fn main() -> hpx::Result<()> {
//!     // Use the API you're already familiar with
//!     let resp = hpx::get("https://tls.peet.ws/api/all")
//!         .emulation(BrowserProfile::Firefox)
//!         .send()
//!         .await?;
//!     println!("{}", resp.text().await?);
//!
//!     Ok(())
//! }
//! ```
//!
//! ## Websocket
//!
//! The `websocket` module provides a way to upgrade a connection to a websocket.
//!
//! ```rust,no_run
//! # #[cfg(feature = "ws")]
//! # #[tokio::main]
//! # async fn main() -> hpx::Result<()> {
//! use futures_util::{SinkExt, StreamExt, TryStreamExt};
//! use hpx::{header, ws::message::Message};
//!
//! // Use the API you're already familiar with
//! let websocket = hpx::websocket("wss://echo.websocket.org")
//!     .header(header::USER_AGENT, env!("CARGO_PKG_NAME"))
//!     .send()
//!     .await?;
//!
//! assert_eq!(websocket.version(), http::Version::HTTP_11);
//!
//! let (mut tx, mut rx) = websocket.into_websocket().await?.split();
//!
//! tokio::spawn(async move {
//!     for i in 1..11 {
//!         if let Err(err) = tx.send(Message::text(format!("Hello, World! {i}"))).await {
//!             eprintln!("failed to send message: {err}");
//!         }
//!     }
//! });
//!
//! while let Some(message) = rx.try_next().await? {
//!     if let Message::Text(text) = message {
//!         println!("received: {text}");
//!     }
//! }
//!
//! Ok(())
//! # }
//! # #[cfg(not(feature = "ws"))]
//! # fn main() {}
//! ```
//!
//! ## Making a GET request
//!
//! Making a GET request is simple.
//!
//! ```rust
//! # async fn run() -> hpx::Result<()> {
//! let body = hpx::get("https://www.rust-lang.org")
//!     .send()
//!     .await?
//!     .text()
//!     .await?;
//!
//! println!("body = {:?}", body);
//! # Ok(())
//! # }
//! ```
//!
//! **NOTE**: If you plan to perform multiple requests, it is best to create a
//! [`Client`][client] and reuse it, taking advantage of keep-alive connection
//! pooling.
//!
//! ## Making POST requests (or setting request bodies)
//!
//! There are several ways you can set the body of a request. The basic one is
//! by using the `body()` method of a [`RequestBuilder`][builder]. This lets you set the
//! exact raw bytes of what the body should be. It accepts various types,
//! including `String` and `Vec<u8>`. If you wish to pass a custom
//! type, you can use the `hpx::Body` constructors.
//!
//! ```rust
//! # use hpx::Error;
//! #
//! # async fn run() -> Result<(), Error> {
//! let client = hpx::Client::new();
//! let res = client
//!     .post("http://httpbin.org/post")
//!     .body("the exact body that is sent")
//!     .send()
//!     .await?;
//! # Ok(())
//! # }
//! ```
//!
//! ### Forms
//!
//! It's very common to want to send form data in a request body. This can be
//! done with any type that can be serialized into form data.
//!
//! This can be an array of tuples, or a `HashMap`, or a custom type that
//! implements [`Serialize`][serde].
//!
//! The feature `form` is required.
//!
//! ```rust
//! # use hpx::Error;
//! # #[cfg(feature = "form")]
//! # async fn run() -> Result<(), Error> {
//! // This will POST a body of `foo=bar&baz=quux`
//! let params = [("foo", "bar"), ("baz", "quux")];
//! let client = hpx::Client::new();
//! let res = client
//!     .post("http://httpbin.org/post")
//!     .form(&params)
//!     .send()
//!     .await?;
//! # Ok(())
//! # }
//! ```
//!
//! ### JSON
//!
//! There is also a `json` method helper on the [`RequestBuilder`][builder] that works in
//! a similar fashion the `form` method. It can take any value that can be
//! serialized into JSON. The feature `json` is required.
//!
//! ```rust
//! # use hpx::Error;
//! # use std::collections::HashMap;
//! #
//! # #[cfg(feature = "json")]
//! # async fn run() -> Result<(), Error> {
//! // This will POST a body of `{"lang":"rust","body":"json"}`
//! let mut map = HashMap::new();
//! map.insert("lang", "rust");
//! map.insert("body", "json");
//!
//! let client = hpx::Client::new();
//! let res = client
//!     .post("http://httpbin.org/post")
//!     .json(&map)
//!     .send()
//!     .await?;
//! # Ok(())
//! # }
//! ```
//!
//! ## Redirect Policies
//!
//! By default, the client does not handle HTTP redirects.
//! To customize this behavior, you can use [`redirect::Policy`][redirect] with ClientBuilder.
//!
//! ## Cookies
//!
//! The automatic storing and sending of session cookies can be enabled with
//! the `cookie_store` method on `ClientBuilder` (requires the `cookies` feature).
//!
//! ## Proxies
//!
//! **NOTE**: System proxies are **enabled** by default. Call
//! [`ClientBuilder::no_proxy()`] to opt out of automatic detection.
//!
//! When enabled, system proxies look in environment variables to set HTTP or
//! HTTPS proxies.
//!
//! `HTTP_PROXY` or `http_proxy` provide HTTP proxies for HTTP connections while
//! `HTTPS_PROXY` or `https_proxy` provide HTTPS proxies for HTTPS connections.
//! `ALL_PROXY` or `all_proxy` provide proxies for both HTTP and HTTPS connections.
//! If both the all proxy and HTTP or HTTPS proxy variables are set the more specific
//! HTTP or HTTPS proxies take precedence.
//!
//! `NO_PROXY` or `no_proxy` lists the destinations that bypass the proxy.
//!
//! These can be overwritten by adding a [`Proxy`] to `ClientBuilder`
//! i.e. `let proxy = hpx::Proxy::http("https://secure.example")?;`
//! or disabled by calling `ClientBuilder::no_proxy()`.
//!
//! The same environment variables can also be read explicitly:
//!
//! * [`Proxy::from_env()`] builds a single proxy rule from the environment.
//! * [`ClientBuilder::proxies_from_env()`] configures a client with the full
//!   set of environment rules, preserving the scheme-specific precedence.
//!
//! A proxy can also be chosen per request by a user-supplied function with
//! [`Proxy::custom()`], or bypassed for a single request with
//! [`RequestBuilder::no_proxy()`].
//!
//! With the `pac` feature a Proxy Auto-Config script can be used instead;
//! see `Proxy::pac()` (only available when that feature is enabled).
//!
//! `socks` feature is required if you have configured socks proxy like this:
//!
//! ```bash
//! export https_proxy=socks5://127.0.0.1:1086
//! ```
//!
//! * `http://` is the scheme for http proxy
//! * `https://` is the scheme for https proxy
//! * `socks4://` is the scheme for socks4 proxy
//! * `socks4a://` is the scheme for socks4a proxy
//! * `socks5://` is the scheme for socks5 proxy
//! * `socks5h://` is the scheme for socks5h proxy
//!
//! ### Proxy authentication
//!
//! A proxy that requires authentication answers with `407 Proxy
//! Authentication Required` and a `Proxy-Authenticate` challenge. hpx answers
//! the challenge and retries the request:
//!
//! * `Basic` (RFC 7617) is sent preemptively and needs no challenge.
//! * `Digest` (RFC 7616) is computed from the nonce and the request URI.
//! * `NTLM` uses the three-leg NTLMv2 handshake.
//!
//! ```no_run
//! use hpx::{Client, Proxy, ProxyAuthMethod};
//!
//! # async fn run() -> Result<(), hpx::Error> {
//! let client = Client::builder()
//!     .proxy(Proxy::https("http://proxy.local:8080")?.auth(
//!         "Aladdin",
//!         "open sesame",
//!         ProxyAuthMethod::Digest,
//!     ))
//!     .build()?;
//! # Ok(())
//! # }
//! ```
//!
//! ### HTTP/3 and proxies
//!
//! QUIC runs over UDP, so it cannot be tunnelled through an HTTP `CONNECT`
//! tunnel. The only proxy that can carry HTTP/3 is a SOCKS5 proxy that
//! relays UDP, which hpx uses automatically when the client's proxy
//! configuration resolves to exactly one such proxy.
//!
//! When the request would be proxied by a proxy the HTTP/3 path cannot use,
//! the request is never upgraded to HTTP/3: it falls back to TCP, which
//! honours the proxy. An explicit HTTP/3 request for such a destination
//! fails with [`Error::is_request()`] instead of connecting directly.
//!
//! ## TLS
//!
//! By default, clients will utilize BoringSSL transport layer security to connect to HTTPS targets.
//!
//! - Various parts of TLS can also be configured or even disabled on the `ClientBuilder`.
//!
//! ## Certificate Store
//!
//! By default, hpx uses Mozilla's root certificates through the webpki-root-certs crate.
//! This static root certificate bundle is not automatically updated and ignores any root
//! certificates installed on the host. You can disable default-features to use the system's default
//! certificate path. Additionally, hpx provides a certificate store for users to customize and
//! update certificates.
//!
//! Custom Certificate Store verification supports Root CA certificates, peer certificates, and
//! self-signed certificate SSL pinning.
//!
//! ## Optional Features
//!
//! The following are a list of [Cargo features][cargo-features] that can be
//! enabled or disabled:
//!
//! - **cookies**: Provides cookie session support.
//! - **gzip**: Provides response body gzip decompression.
//! - **brotli**: Provides response body brotli decompression.
//! - **zstd**: Provides response body zstd decompression.
//! - **deflate**: Provides response body deflate decompression.
//! - **query**: Provides query parameter serialization.
//! - **form**: Provides form data serialization.
//! - **json**: Provides serialization and deserialization for JSON bodies.
//! - **multipart**: Provides functionality for multipart forms.
//! - **charset**: Improved support for decoding text.
//! - **stream**: Adds support for `futures::Stream`.
//! - **socks**: Provides SOCKS5 and SOCKS4 proxy support.
//! - **ws**: Provides websocket support.
//! - **hickory-dns**: Enables a hickory-dns async resolver instead of default threadpool using
//!   `getaddrinfo`.
//! - **webpki-roots**: Use the webpki-root-certs crate for root certificates.
//!   The TLS backends (`boring-tls`, `rustls-tls`) enable this dependency
//!   themselves, so the feature only exists for explicit opt-in builds.
//! - **system-proxy**: Enable system proxy support.
//! - **tracing**: Enable tracing logging support.
//!
//! [client]: ./struct.Client.html
//! [response]: ./struct.Response.html
//! [get]: ./fn.get.html
//! [builder]: ./struct.RequestBuilder.html
//! [serde]: http://serde.rs
//! [redirect]: crate::redirect
//! [Proxy]: ./struct.Proxy.html
//! [cargo-features]: https://doc.rust-lang.org/stable/cargo/reference/manifest.html#the-features-section

// Unit tests are allowed to panic, unwrap, and print.
#![cfg_attr(
    test,
    allow(
        clippy::allow_attributes,
        clippy::assert_is_empty,
        clippy::borrow_as_ptr,
        clippy::cast_lossless,
        clippy::collection_is_never_read,
        clippy::collapsible_if,
        clippy::duration_suboptimal_units,
        clippy::explicit_iter_loop,
        clippy::expect_fun_call,
        clippy::expect_used,
        clippy::ignore_without_reason,
        clippy::ignored_unit_patterns,
        clippy::items_after_test_module,
        clippy::iter_kv_map,
        clippy::iter_with_drain,
        clippy::let_underscore_future,
        clippy::manual_div_ceil,
        clippy::manual_string_new,
        clippy::map_unwrap_or,
        clippy::needless_borrows_for_generic_args,
        clippy::needless_continue,
        clippy::needless_pass_by_ref_mut,
        clippy::needless_raw_string_hashes,
        clippy::nonminimal_bool,
        clippy::panic,
        clippy::print_stderr,
        clippy::print_stdout,
        clippy::redundant_async_block,
        clippy::redundant_clone,
        clippy::redundant_pattern_matching,
        clippy::struct_field_names,
        clippy::type_complexity,
        clippy::unchecked_time_subtraction,
        clippy::unreadable_literal,
        clippy::unnecessary_cast,
        clippy::unnecessary_trailing_comma,
        clippy::unnested_or_patterns,
        clippy::useless_borrows_in_formatting,
        clippy::useless_vec,
        clippy::use_self,
        clippy::unwrap_used,
        unfulfilled_lint_expectations,
    )
)]
#[cfg(feature = "cookies")]
use arc_swap as _;
#[cfg(feature = "rustls-tls")]
use const_oid as _;
#[cfg(feature = "rustls-tls")]
use der as _;
#[cfg(feature = "rustls-tls")]
use hmac as _;
#[cfg(feature = "openssl-tls")]
use openssl as _;
use parking_lot as _;
#[cfg(feature = "rustls-tls")]
use pkcs8 as _;
#[cfg(feature = "rustls-tls")]
use pkcs12 as _;
#[cfg(feature = "rustls-tls")]
use rustls as _;
#[cfg(feature = "rustls-tls")]
use rustls_pemfile as _;
#[cfg(feature = "rustls-tls")]
use rustls_pki_types as _;
#[cfg(all(feature = "rustls-tls", feature = "boring-tls"))]
use sha1 as _;
#[cfg(feature = "rustls-tls")]
use sha2 as _;
#[cfg(feature = "http1")]
use smallvec as _;
#[cfg(feature = "openssl-tls")]
use tokio_openssl as _;
#[cfg(feature = "rustls-tls")]
use tokio_rustls as _;
#[cfg(feature = "webpki-roots")]
use webpki_root_certs as _;
#[cfg(feature = "rustls-tls")]
use webpki_root_certs as _;

#[macro_use]
mod trace;
#[macro_use]
mod config;
mod client;
/// Request delay middleware for Tower services.
pub mod delay;
mod error;
mod ext;
mod hash;
pub mod hotpath;
mod into_uri;
mod proxy;
pub mod proxy_pool;
mod util;

#[cfg(feature = "cookies")]
pub mod cookie;
pub mod dns;
pub mod header;
/// Authentication middleware for HTTP requests.
#[cfg(feature = "auth")]
#[cfg_attr(docsrs, doc(cfg(feature = "auth")))]
pub mod auth {
    pub use crate::client::layer::auth::*;
}
/// Circuit breaker middleware for Tower services.
pub mod circuit_breaker {
    pub use crate::client::layer::circuit_breaker::*;
}
/// Lifecycle hooks for HTTP requests and responses.
pub mod hooks {
    pub use crate::client::layer::hooks::*;
}
/// Response recovery hooks for buffered status-based retries.
pub mod recovery {
    pub use crate::client::layer::recovery::*;
}
/// Exchange-specific integration layer (signed REST, order books, quotas).
#[cfg(feature = "exchange")]
#[cfg_attr(docsrs, doc(cfg(feature = "exchange")))]
pub mod exchange;
pub mod redirect;
pub mod retry;
pub mod tls;
/// Alloy-inspired transport primitives (HTTP, WebSocket, IPC, typed errors).
#[cfg(feature = "transport")]
#[cfg_attr(docsrs, doc(cfg(feature = "transport")))]
pub mod transport;
/// Typestate-pattern configuration builders with scoped contexts.
pub mod typestate {
    pub use crate::client::layer::config::typestate::*;
}
/// Automatic header value management.
pub mod auto_header {
    pub use crate::client::layer::auto_header::*;
}

pub use http::{Method, StatusCode, Uri, Version};
#[cfg(unix)]
use libc as _;

#[cfg(feature = "http1")]
pub use self::client::http1;
#[cfg(feature = "http2")]
pub use self::client::http2;
#[cfg(feature = "http3")]
pub use self::client::http3;
#[cfg(feature = "multipart")]
pub use self::client::multipart;
#[cfg(feature = "sse")]
#[cfg_attr(docsrs, doc(cfg(feature = "sse")))]
pub use self::client::sse;
#[cfg(feature = "ws-yawc")]
pub use self::client::ws;
pub use self::{
    client::{
        AsSendBody, Body, BrowserProfile, Client, ClientBuilder, ClientResponseBody, Emulation,
        EmulationBuilder, EmulationFactory, ReplayBody, Request, RequestBuilder, Response,
        Upgraded,
    },
    error::{Error, Result},
    ext::{ResponseBuilderExt, ResponseExt},
    into_uri::IntoUri,
    proxy::{IntoProxy, NoProxy, Proxy, ProxyAuthMethod},
    proxy_pool::{ProxyPool, ProxyPoolBuilder, ProxyPoolStrategy},
};
#[cfg(unix)]
pub use crate::client::conn::tcp_tuning::{QuickAckRead, tcp_quickack};
pub use crate::client::conn::tcp_tuning::{QuickAckStream, TcpTuning, TcpTuningError};
pub mod tower_compat {
    //! Tower-native compatibility for composing hpx with the broader tower ecosystem.
    //!
    //! See [`TowerServiceExt`] and [`HpxRequestExt`] for details.
    pub use crate::client::tower_compat::{HpxAdapter, HpxRequestExt, HpxService, TowerServiceExt};
}
// Re-export `H3Error` at the crate root for direct access (e.g.
// `hpx::H3Error`). The canonical definition lives in `crate::error`. The
// `http3` feature gates both the definition and this re-export.
#[cfg(feature = "http3")]
pub use crate::error::H3Error;

const fn _assert_impls() {
    const fn assert_send<T: Send>() {}
    const fn assert_sync<T: Sync>() {}
    const fn assert_clone<T: Clone>() {}

    assert_send::<Client>();
    assert_sync::<Client>();
    assert_clone::<Client>();

    assert_send::<Request>();
    assert_send::<RequestBuilder>();
    #[cfg(feature = "ws-yawc")]
    assert_send::<ws::WebSocketRequestBuilder>();

    assert_send::<Response>();
    #[cfg(feature = "ws-yawc")]
    assert_send::<ws::WebSocketResponse>();
    #[cfg(feature = "ws-yawc")]
    assert_send::<ws::WebSocket>();

    assert_send::<Error>();
    assert_sync::<Error>();
}

/// Shortcut method to quickly make a `GET` request.
///
/// See also the methods on the [`hpx::RequestBuilder`](./struct.RequestBuilder.html)
/// type.
///
/// **NOTE**: This function creates a new internal `Client` on each call,
/// and so should not be used if making many requests. Create a
/// [`Client`](./struct.Client.html) instead.
///
/// # Examples
///
/// ```rust
/// # async fn run() -> hpx::Result<()> {
/// let body = hpx::get("https://www.rust-lang.org")
///     .send()
///     .await?
///     .text()
///     .await?;
/// # Ok(())
/// # }
/// ```
#[inline]
pub fn get<T: IntoUri>(uri: T) -> RequestBuilder {
    Client::new().get(uri)
}

/// Shortcut method to quickly make a `POST` request.
///
/// See also the methods on the [`hpx::RequestBuilder`](./struct.RequestBuilder.html)
/// type.
///
/// **NOTE**: This function creates a new internal `Client` on each call,
/// and so should not be used if making many requests. Create a
/// [`Client`](./struct.Client.html) instead.
///
/// # Examples
///
/// ```rust
/// # async fn run() -> hpx::Result<()> {
/// let res = hpx::post("https://httpbin.org/post")
///     .body("example body")
///     .send()
///     .await?;
/// # Ok(())
/// # }
/// ```
#[inline]
pub fn post<T: IntoUri>(uri: T) -> RequestBuilder {
    Client::new().post(uri)
}

/// Shortcut method to quickly make a `PUT` request.
///
/// See also the methods on the [`hpx::RequestBuilder`](./struct.RequestBuilder.html)
/// type.
///
/// **NOTE**: This function creates a new internal `Client` on each call,
/// and so should not be used if making many requests. Create a
/// [`Client`](./struct.Client.html) instead.
///
/// # Examples
///
/// ```rust
/// # async fn run() -> hpx::Result<()> {
/// let res = hpx::put("https://httpbin.org/put")
///     .body("update content")
///     .send()
///     .await?;
/// # Ok(())
/// # }
/// ```
#[inline]
pub fn put<T: IntoUri>(uri: T) -> RequestBuilder {
    Client::new().put(uri)
}

/// Shortcut method to quickly make a `DELETE` request.
///
/// See also the methods on the [`hpx::RequestBuilder`](./struct.RequestBuilder.html)
/// type.
///
/// **NOTE**: This function creates a new internal `Client` on each call,
/// and so should not be used if making many requests. Create a
/// [`Client`](./struct.Client.html) instead.
///
/// # Examples
///
/// ```rust
/// # async fn run() -> hpx::Result<()> {
/// let res = hpx::delete("https://httpbin.org/delete").send().await?;
/// # Ok(())
/// # }
/// ```
#[inline]
pub fn delete<T: IntoUri>(uri: T) -> RequestBuilder {
    Client::new().delete(uri)
}

/// Shortcut method to quickly make a `HEAD` request.
///
/// See also the methods on the [`hpx::RequestBuilder`](./struct.RequestBuilder.html)
/// type.
///
/// **NOTE**: This function creates a new internal `Client` on each call,
/// and so should not be used if making many requests. Create a
/// [`Client`](./struct.Client.html) instead.
///
/// # Examples
///
/// ```rust
/// # async fn run() -> hpx::Result<()> {
/// let res = hpx::head("https://httpbin.org/get").send().await?;
/// # Ok(())
/// # }
/// ```
#[inline]
pub fn head<T: IntoUri>(uri: T) -> RequestBuilder {
    Client::new().head(uri)
}

/// Shortcut method to quickly make a `PATCH` request.
///
/// See also the methods on the [`hpx::RequestBuilder`](./struct.RequestBuilder.html)
/// type.
///
/// **NOTE**: This function creates a new internal `Client` on each call,
/// and so should not be used if making many requests. Create a
/// [`Client`](./struct.Client.html) instead.
///
/// # Examples
///
/// ```rust
/// # async fn run() -> hpx::Result<()> {
/// let res = hpx::patch("https://httpbin.org/patch")
///     .body("patch content")
///     .send()
///     .await?;
/// # Ok(())
/// # }
/// ```
#[inline]
pub fn patch<T: IntoUri>(uri: T) -> RequestBuilder {
    Client::new().patch(uri)
}

/// Shortcut method to quickly make an `OPTIONS` request.
///
/// See also the methods on the [`hpx::RequestBuilder`](./struct.RequestBuilder.html)
/// type.
///
/// **NOTE**: This function creates a new internal `Client` on each call,
/// and so should not be used if making many requests. Create a
/// [`Client`](./struct.Client.html) instead.
///
/// # Examples
///
/// ```rust
/// # async fn run() -> hpx::Result<()> {
/// let res = hpx::options("https://httpbin.org/get").send().await?;
/// # Ok(())
/// # }
/// ```
#[inline]
pub fn options<T: IntoUri>(uri: T) -> RequestBuilder {
    Client::new().options(uri)
}

/// Shortcut method to quickly make a request with a custom HTTP method.
///
/// See also the methods on the [`hpx::RequestBuilder`](./struct.RequestBuilder.html)
/// type.
///
/// **NOTE**: This function creates a new internal `Client` on each call,
/// and so should not be used if making many requests. Create a
/// [`Client`](./struct.Client.html) instead.
///
/// # Examples
///
/// ```rust
/// # async fn run() -> hpx::Result<()> {
/// use http::Method;
/// let res = hpx::request(Method::TRACE, "https://httpbin.org/trace")
///     .send()
///     .await?;
/// # Ok(())
/// # }
/// ```
#[inline]
pub fn request<T: IntoUri>(method: Method, uri: T) -> RequestBuilder {
    Client::new().request(method, uri)
}

/// Shortcut method to quickly make a WebSocket request.
///
/// See also the methods on the
/// [`hpx::ws::WebSocketRequestBuilder`](./ws/struct.WebSocketRequestBuilder.html) type.
///
/// **NOTE**: This function creates a new internal `Client` on each call,
/// and so should not be used if making many requests. Create a
/// [`Client`](./struct.Client.html) instead.
///
/// # Examples
///
/// ```rust,no_run
/// # async fn run() -> hpx::Result<()> {
/// use futures_util::{SinkExt, StreamExt, TryStreamExt};
/// use hpx::{header, ws::message::Message};
///
/// let resp = hpx::websocket("wss://echo.websocket.org")
///     .header(header::USER_AGENT, env!("CARGO_PKG_NAME"))
///     .send()
///     .await?;
///
/// assert_eq!(resp.version(), http::Version::HTTP_11);
///
/// let websocket = resp.into_websocket().await?;
///
/// let (mut tx, mut rx) = websocket.split();
///
/// tokio::spawn(async move {
///     for i in 1..11 {
///         if let Err(err) = tx.send(Message::text(format!("Hello, World! {i}"))).await {
///             eprintln!("failed to send message: {err}");
///         }
///     }
/// });
///
/// while let Some(message) = rx.try_next().await? {
///     if let Message::Text(text) = message {
///         println!("received: {text}");
///     }
/// }
/// # Ok(())
/// # }
/// ```
#[inline]
#[cfg(feature = "ws-yawc")]
#[cfg_attr(docsrs, doc(cfg(feature = "ws-yawc")))]
pub fn websocket<T: IntoUri>(uri: T) -> ws::WebSocketRequestBuilder {
    Client::new().websocket(uri)
}
