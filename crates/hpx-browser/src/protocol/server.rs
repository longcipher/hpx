//! WebSocket CDP server — accepts connections and dispatches to CdpSession.

use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use hpx_yawc::{Frame, frame::OpCode};
use tokio::{net::TcpListener, sync::watch};

use crate::{
    protocol::{
        intercept::{FetchBroker, SharedFetchBroker},
        session::CdpSession,
        types::*,
    },
    resource_loader::ResourceType,
    stealth::StealthProfile,
};

/// A CDP server failed to start.
#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    /// The listener thread exited before reporting its bound port.
    #[error("server thread failed to start: {0}")]
    ThreadStart(#[source] std::sync::mpsc::RecvError),
    /// The listener thread reported a failed initialization.
    #[error("server initialization failed")]
    InitFailed,
    /// Binding or driving the CDP socket failed.
    #[error("CDP I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Per-server network / resource-loading options applied to every page.
#[derive(Clone)]
pub struct ServerOptions {
    /// Outbound proxy for navigations and subresource fetches.
    pub proxy: Option<hpx::Proxy>,
    /// Resource types that must not be fetched (images, stylesheets, …).
    pub block_types: HashSet<ResourceType>,
    /// Public port advertised in `/json` URLs (load-balancer parent port).
    pub advertise_port: Option<u16>,
    /// Navigate the initial page to this URL before the first command.
    pub initial_url: Option<String>,
    /// Allow loopback / RFC1918 navigations (tests and local dev servers).
    pub allow_private_network: bool,
    /// Maximum number of simultaneous CDP WebSocket connections.
    pub max_connections: usize,
    /// Wall-clock budget for one CDP command. A page that blocks inside a
    /// synchronous V8 call must not wedge the connection forever.
    pub command_timeout: Duration,
}

/// Server-wide resource limits independent of per-page options.
#[derive(Clone, Debug)]
pub struct ServerLimits {
    /// Maximum number of targets one CDP connection may create.
    pub max_targets_per_connection: usize,
    /// Maximum number of target actors (and therefore V8 threads) across the
    /// whole server.
    pub max_targets: usize,
    /// Address the CDP listener binds to.
    pub bind_host: std::net::IpAddr,
}

impl Default for ServerLimits {
    fn default() -> Self {
        Self {
            max_targets_per_connection: 16,
            max_targets: 64,
            bind_host: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        }
    }
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            proxy: None,
            block_types: HashSet::new(),
            advertise_port: None,
            initial_url: None,
            allow_private_network: false,
            max_connections: 64,
            command_timeout: Duration::from_secs(30),
        }
    }
}

/// A running CDP server. Stops when dropped.
pub struct CdpServer {
    port: u16,
    host: std::net::IpAddr,
    shutdown: Arc<AtomicBool>,
    shutdown_tx: watch::Sender<bool>,
    connections: Arc<AtomicUsize>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl CdpServer {
    /// Start a CDP WebSocket server on `127.0.0.1:{port}`.
    /// Each WebSocket connection gets its own isolated [`Page`](crate::page::Page).
    pub fn start(
        html: &str,
        port: u16,
        stealth: bool,
        profile: Option<StealthProfile>,
    ) -> Result<Self, ServerError> {
        Self::start_with_options(html, port, stealth, profile, ServerOptions::default())
    }

    /// Start a CDP WebSocket server with proxy / resource-block options.
    ///
    /// Each connection runs on its own OS thread with a current-thread Tokio
    /// runtime and `LocalSet`. V8 isolates are `!Send`, so a page must be
    /// created and used on one thread; giving every connection its own thread
    /// removes the old process-wide V8 mutex that serialized every client.
    pub fn start_with_options(
        html: &str,
        port: u16,
        stealth: bool,
        profile: Option<StealthProfile>,
        options: ServerOptions,
    ) -> Result<Self, ServerError> {
        Self::start_with_options_and_limits(
            html,
            port,
            stealth,
            profile,
            options,
            ServerLimits::default(),
        )
    }

    /// Start a CDP WebSocket server with explicit server-wide limits.
    pub fn start_with_options_and_limits(
        html: &str,
        port: u16,
        stealth: bool,
        profile: Option<StealthProfile>,
        options: ServerOptions,
        limits: ServerLimits,
    ) -> Result<Self, ServerError> {
        let html = html.to_string();
        let bind_host = limits.bind_host;
        let target_slots = Arc::new(tokio::sync::Semaphore::new(limits.max_targets.max(1)));
        let shutdown = Arc::new(AtomicBool::new(false));
        let (shutdown_tx, _) = watch::channel(false);
        let shutdown_tx_clone = shutdown_tx.clone();
        let shutdown_clone = Arc::clone(&shutdown);
        let connections = Arc::new(AtomicUsize::new(0));
        let connections_clone = Arc::clone(&connections);
        let (port_tx, port_rx) = std::sync::mpsc::channel();

        let thread = std::thread::spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    tracing::error!("CdpServer: failed to build tokio runtime: {}", e);
                    return;
                }
            };

            rt.block_on(async move {
                let listener = match TcpListener::bind((bind_host, port)).await {
                    Ok(l) => l,
                    Err(e) => {
                        tracing::error!("CdpServer: failed to bind CDP port: {}", e);
                        port_tx.send(0).ok();
                        return;
                    }
                };
                let actual_port = match listener.local_addr() {
                    Ok(addr) => addr.port(),
                    Err(e) => {
                        tracing::error!("CdpServer: failed to read local addr: {}", e);
                        port_tx.send(0).ok();
                        return;
                    }
                };
                port_tx.send(actual_port).ok();

                accept_loop(
                    listener,
                    AcceptContext {
                        html: Arc::new(html),
                        stealth,
                        profile,
                        options,
                        limits,
                        target_slots,
                        shutdown: shutdown_clone,
                        shutdown_tx: shutdown_tx_clone,
                        connections: connections_clone,
                    },
                )
                .await;
            });
        });

        let actual_port = port_rx.recv().map_err(ServerError::ThreadStart)?;

        if actual_port == 0 {
            return Err(ServerError::InitFailed);
        }

        Ok(Self {
            port: actual_port,
            host: bind_host,
            shutdown,
            shutdown_tx,
            connections,
            thread: Some(thread),
        })
    }

    /// Start on port 0 (OS-assigned) — useful for tests.
    pub fn start_ephemeral(html: &str) -> Result<Self, ServerError> {
        Self::start(html, 0, false, None)
    }

    /// The port the server is listening on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Number of live CDP connections.
    #[must_use]
    pub fn active_connections(&self) -> usize {
        self.connections.load(Ordering::Relaxed)
    }

    /// WebSocket URL for CDP clients.
    pub fn ws_url(&self) -> String {
        let host = match self.host {
            std::net::IpAddr::V4(ip) => ip.to_string(),
            std::net::IpAddr::V6(ip) => format!("[{ip}]"),
        };
        format!("ws://{host}:{}", self.port)
    }

    /// Signal the server to stop accepting new connections and ask live
    /// sessions to finish their current command and exit.
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
        let _ = self.shutdown_tx.send(true);
    }
}

impl Drop for CdpServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        let _ = self.shutdown_tx.send(true);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Decrements the live-connection counter even when a handler panics.
struct ConnectionGuard(Arc<AtomicUsize>);

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

struct AcceptContext {
    html: Arc<String>,
    stealth: bool,
    profile: Option<StealthProfile>,
    options: ServerOptions,
    limits: ServerLimits,
    target_slots: Arc<tokio::sync::Semaphore>,
    shutdown: Arc<AtomicBool>,
    shutdown_tx: watch::Sender<bool>,
    connections: Arc<AtomicUsize>,
}

async fn accept_loop(listener: TcpListener, context: AcceptContext) {
    let max_connections = context.options.max_connections.max(1);
    loop {
        if context.shutdown.load(Ordering::Relaxed) {
            break;
        }

        let accept = tokio::time::timeout(Duration::from_millis(100), listener.accept()).await;

        match accept {
            Ok(Ok((mut stream, addr))) => {
                if context.connections.load(Ordering::Relaxed) >= max_connections {
                    // Refuse overload instead of queueing unbounded work.
                    use tokio::io::AsyncWriteExt;
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    let _ = stream.shutdown().await;
                    tracing::warn!(
                        max_connections,
                        "CDP connection refused: per-server connection cap reached"
                    );
                    continue;
                }

                context.connections.fetch_add(1, Ordering::Relaxed);
                let guard = ConnectionGuard(Arc::clone(&context.connections));
                let html = Arc::clone(&context.html);
                let profile = context.profile.clone();
                let options = context.options.clone();
                let limits = context.limits.clone();
                let target_slots = Arc::clone(&context.target_slots);
                let shutdown = Arc::clone(&context.shutdown);
                let shutdown_rx = context.shutdown_tx.subscribe();
                std::thread::spawn(move || {
                    let _guard = guard;
                    let rt = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(rt) => rt,
                        Err(e) => {
                            tracing::error!("CDP connection runtime failed: {}", e);
                            return;
                        }
                    };
                    let local = tokio::task::LocalSet::new();
                    rt.block_on(local.run_until(async move {
                        if let Err(e) = handle_connection(
                            stream,
                            &html,
                            context.stealth,
                            profile,
                            options,
                            limits,
                            target_slots,
                            shutdown,
                            shutdown_rx,
                        )
                        .await
                        {
                            tracing::warn!("CDP connection from {} error: {}", addr, e);
                        }
                    }));
                });
            }
            Ok(Err(e)) => {
                tracing::warn!("CDP accept error: {}", e);
            }
            Err(_) => {} // timeout — check shutdown again
        }
    }
}

fn bad_request(msg: &str) -> hyper::Response<String> {
    hyper::Response::builder()
        .status(hyper::StatusCode::BAD_REQUEST)
        .body(msg.to_string())
        .unwrap_or_else(|_| hyper::Response::new(String::new()))
}

fn forbidden(msg: &str) -> hyper::Response<String> {
    let mut response = hyper::Response::new(msg.to_string());
    *response.status_mut() = hyper::StatusCode::FORBIDDEN;
    response
}

/// Whether a `Host` header value names the loopback interface: `localhost`,
/// an IPv4 loopback address or a bracketed IPv6 loopback address, each with
/// an optional port.
///
/// The server binds `127.0.0.1`, yet any web page the user visits can still
/// reach it through DNS rebinding: an attacker-controlled name is pointed at
/// `127.0.0.1`, and the browser then sends that name in `Host`.
fn is_loopback_host(host: &str) -> bool {
    // Split off an optional port. A `]` after the last colon means that
    // colon sits inside a bracketed IPv6 literal, not before a port.
    let name = match host.rsplit_once(':') {
        Some((name, port)) if !port.contains(']') => {
            if port.parse::<u16>().is_err() {
                return false;
            }
            name
        }
        _ => host,
    };
    if let Some(ipv6) = name.strip_prefix('[').and_then(|n| n.strip_suffix(']')) {
        return ipv6
            .parse::<std::net::Ipv6Addr>()
            .is_ok_and(|ip| ip.is_loopback());
    }
    name.eq_ignore_ascii_case("localhost")
        || name
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback())
}

#[expect(
    clippy::too_many_arguments,
    reason = "connection setup carries the server options and shutdown handles"
)]
async fn handle_connection(
    stream: tokio::net::TcpStream,
    html: &str,
    stealth: bool,
    profile: Option<StealthProfile>,
    options: ServerOptions,
    limits: ServerLimits,
    target_slots: Arc<tokio::sync::Semaphore>,
    _shutdown: Arc<AtomicBool>,
    shutdown_rx: watch::Receiver<bool>,
) -> Result<(), Box<dyn std::error::Error>> {
    use hyper_util::rt::TokioIo;

    // Peek to check for HTTP vs WebSocket
    let mut buf = [0u8; 512];
    let n = stream.peek(&mut buf).await?;
    let peek = String::from_utf8_lossy(&buf[..n]);
    tracing::debug!(
        bytes = n,
        first_line = peek.lines().next().unwrap_or(""),
        "CDP connection peek"
    );

    if peek.starts_with("GET ") && !peek.contains("Upgrade:") && !peek.contains("upgrade:") {
        tracing::debug!("CDP connection treated as plain HTTP");
        return handle_http(stream, &options).await;
    }

    // Use hyper to handle the upgrade to WebSocket (HTTP/1 + HTTP/2)
    let io = TokioIo::new(stream);
    let html = html.to_string();
    // Keep the connection thread's LocalSet alive after hyper hands the
    // upgraded stream to the WebSocket task. Without this the runtime drops as
    // soon as `serve_connection` returns and the spawned upgrade future is
    // never polled.
    let (upgrade_done_tx, mut upgrade_done_rx) = tokio::sync::mpsc::unbounded_channel::<()>();

    let service =
        hyper::service::service_fn(move |mut req: hyper::Request<hyper::body::Incoming>| {
            let html = html.clone();
            let profile = profile.clone();
            let options = options.clone();
            let limits = limits.clone();
            let target_slots = Arc::clone(&target_slots);
            let shutdown_rx = shutdown_rx.clone();
            let upgrade_done_tx = upgrade_done_tx.clone();
            async move {
                // Refuse handshakes a web page could have sent. Browsers put
                // `Origin` on every WebSocket handshake while CDP clients such
                // as Puppeteer and Playwright send none (Chrome refuses such
                // handshakes too unless `--remote-allow-origins` lists the
                // origin), and a DNS-rebound page arrives with its own `Host`.
                if req.headers().contains_key(hyper::header::ORIGIN) {
                    return Ok::<_, std::convert::Infallible>(forbidden(
                        "WebSocket handshakes with an Origin header are not allowed",
                    ));
                }
                let host_is_allowed = limits.bind_host.is_loopback()
                    && req
                        .headers()
                        .get(hyper::header::HOST)
                        .and_then(|host| host.to_str().ok())
                        .is_some_and(is_loopback_host);
                if limits.bind_host.is_loopback() && !host_is_allowed {
                    return Ok(forbidden("Host must name a loopback address"));
                }

                if req
                    .headers()
                    .get(hyper::header::SEC_WEBSOCKET_KEY)
                    .is_none()
                {
                    return Ok::<_, std::convert::Infallible>(bad_request(
                        "missing Sec-WebSocket-Key",
                    ));
                }

                if req
                    .headers()
                    .get(hyper::header::SEC_WEBSOCKET_VERSION)
                    .map(|v| v.as_bytes())
                    != Some(b"13")
                {
                    return Ok(bad_request("invalid Sec-WebSocket-Version"));
                }

                let (response, upgrade_fut) = match hpx_yawc::WebSocket::upgrade(&mut req) {
                    Ok(r) => {
                        tracing::debug!(
                            status = r.0.status().as_u16(),
                            "CDP websocket upgrade accepted"
                        );
                        r
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "CDP websocket upgrade rejected");
                        return Ok(bad_request(&format!("upgrade error: {e}")));
                    }
                };

                tokio::task::spawn_local(async move {
                    let _done = upgrade_done_tx;
                    tracing::debug!("CDP upgrade task started");
                    match upgrade_fut.await {
                        Ok(ws) => {
                            tracing::debug!("CDP websocket upgraded");
                            if let Err(e) = handle_ws_connection(
                                ws,
                                &html,
                                stealth,
                                profile,
                                options,
                                limits,
                                Arc::clone(&target_slots),
                                shutdown_rx,
                            )
                            .await
                            {
                                tracing::warn!("CDP websocket error: {}", e);
                            }
                        }
                        Err(e) => tracing::warn!("CDP upgrade error: {}", e),
                    }
                });

                Ok(response.map(|_| String::new()))
            }
        });

    let result = hyper::server::conn::http1::Builder::new()
        .serve_connection(io, service)
        .with_upgrades()
        .await;
    tracing::debug!(?result, "CDP hyper connection finished");
    result.map_err(|e| std::io::Error::other(e.to_string()))?;

    // If an upgrade task was spawned it owns a sender until the WebSocket
    // session ends; waiting here keeps the LocalSet (and V8 isolate thread)
    // alive for the lifetime of the session.
    while upgrade_done_rx.recv().await.is_some() {}

    Ok(())
}

/// Cached target metadata for `Target.getTargets` / `TargetInfo`.
#[derive(Debug, Clone)]
struct TargetInfoSnapshot {
    title: String,
    url: String,
}

impl Default for TargetInfoSnapshot {
    fn default() -> Self {
        Self {
            title: String::new(),
            url: "about:blank".to_string(),
        }
    }
}

enum ActorCommand {
    Request {
        request: CdpRequest,
        respond: tokio::sync::oneshot::Sender<(String, Vec<CdpEvent>)>,
    },
    Shutdown,
}

/// One page + V8 isolate, owned by a dedicated OS thread.
///
/// rusty_v8 keeps the current isolate in thread-local state and multiple
/// isolates on one thread corrupt each other's handle scopes. A target actor
/// gives every page its own thread and routes CDP commands over a channel.
struct TargetActor {
    tx: tokio::sync::mpsc::Sender<ActorCommand>,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct TargetSpec {
    html: String,
    initial_url: Option<String>,
    frame_id: String,
    stealth: bool,
    profile: Option<StealthProfile>,
    options: ServerOptions,
    info: Arc<parking_lot::Mutex<TargetInfoSnapshot>>,
    broker: SharedFetchBroker,
}

impl TargetActor {
    async fn spawn(spec: TargetSpec, slots: Arc<tokio::sync::Semaphore>) -> Result<Self, String> {
        let permit = slots
            .try_acquire_owned()
            .map_err(|_| "server target limit reached".to_string())?;
        let TargetSpec {
            html,
            initial_url,
            frame_id,
            stealth,
            profile,
            options,
            info,
            broker,
        } = spec;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<ActorCommand>(32);
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
        let thread_info = Arc::clone(&info);
        let thread = std::thread::spawn(move || {
            // Hold the global target slot until this thread actually exits,
            // not just until the actor is dropped: a target stuck in a
            // synchronous V8 call must keep counting against `max_targets`.
            let _permit = permit;
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(error) => {
                    let _ = ready_tx.send(Err(format!("target runtime: {error}")));
                    return;
                }
            };
            let local = tokio::task::LocalSet::new();
            rt.block_on(local.run_until(async move {
                let mut page = match crate::page::Page::from_html(&html, stealth).await {
                    Ok(page) => page,
                    Err(error) => {
                        let _ = ready_tx.send(Err(error.to_string()));
                        return;
                    }
                };
                apply_page_options(&mut page, &options, profile.as_ref());
                page.set_fetch_broker(Arc::clone(&broker));
                if let Some(url) = initial_url.as_deref()
                    && let Err(error) = navigate_page(&mut page, url).await
                {
                    tracing::warn!(url, error = %error, "target initial navigation failed");
                }
                update_target_info(&thread_info, &page);
                let mut cdp = CdpSession::new();
                cdp.set_frame_id(frame_id);
                let _ = ready_tx.send(Ok(()));

                while let Some(command) = rx.recv().await {
                    match command {
                        ActorCommand::Request { request, respond } => {
                            let (response, events) = cdp.handle_request(&mut page, &request).await;
                            update_target_info(&thread_info, &page);
                            let _ = respond.send((response, events));
                        }
                        ActorCommand::Shutdown => break,
                    }
                }
            }));
        });

        match ready_rx.await {
            Ok(Ok(())) => Ok(Self {
                tx,
                thread: Some(thread),
            }),
            Ok(Err(error)) => Err(error),
            Err(error) => Err(format!("target actor exited before ready: {error}")),
        }
    }

    async fn request(&self, request: CdpRequest) -> Option<(String, Vec<CdpEvent>)> {
        let (respond, response_rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(ActorCommand::Request { request, respond })
            .await
            .ok()?;
        response_rx.await.ok()
    }
}

impl Drop for TargetActor {
    fn drop(&mut self) {
        let _ = self.tx.try_send(ActorCommand::Shutdown);
        // Do not join: a target can be in a synchronous V8 call. The watchdog
        // bounds it and the thread exits after the command completes.
        let _ = self.thread.take();
    }
}

fn update_target_info(
    info: &Arc<parking_lot::Mutex<TargetInfoSnapshot>>,
    page: &crate::page::Page,
) {
    let mut info = info.lock();
    info.title = page.title().to_string();
    info.url = page.url().to_string();
}

struct TargetState {
    target_id: String,
    session_id: String,
    browser_context_id: String,
    info: Arc<parking_lot::Mutex<TargetInfoSnapshot>>,
    actor: Arc<TargetActor>,
    attached: bool,
    event_session: Arc<parking_lot::Mutex<Option<String>>>,
}

#[derive(Clone)]
struct TargetHandle {
    actor: Arc<TargetActor>,
    event_session: Arc<parking_lot::Mutex<Option<String>>>,
}

struct BrowserConnection {
    targets: Vec<TargetState>,
    broker: SharedFetchBroker,
    next_target: u64,
    next_session: u64,
    next_context: u64,
    auto_attach: bool,
    stealth: bool,
    profile: Option<StealthProfile>,
    options: ServerOptions,
    max_targets: usize,
    target_slots: Arc<tokio::sync::Semaphore>,
}

impl BrowserConnection {
    async fn new(
        html: &str,
        stealth: bool,
        profile: Option<StealthProfile>,
        options: ServerOptions,
        broker: SharedFetchBroker,
        target_slots: Arc<tokio::sync::Semaphore>,
        max_targets_per_connection: usize,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let max_targets = max_targets_per_connection.max(1);
        let info = Arc::new(parking_lot::Mutex::new(TargetInfoSnapshot::default()));
        let actor = TargetActor::spawn(
            TargetSpec {
                html: html.to_string(),
                initial_url: options.initial_url.clone(),
                frame_id: "frame-1".to_string(),
                stealth,
                profile: profile.clone(),
                options: options.clone(),
                info: Arc::clone(&info),
                broker: Arc::clone(&broker),
            },
            Arc::clone(&target_slots),
        )
        .await
        .map_err(std::io::Error::other)?;
        Ok(Self {
            broker,
            targets: vec![TargetState {
                target_id: "target-1".to_string(),
                session_id: "session-1".to_string(),
                browser_context_id: "context-1".to_string(),
                info,
                actor: Arc::new(actor),
                attached: false,
                event_session: Arc::new(parking_lot::Mutex::new(None)),
            }],
            next_target: 2,
            next_session: 2,
            next_context: 2,
            auto_attach: false,
            stealth,
            profile,
            options,
            max_targets,
            target_slots,
        })
    }

    fn default_context(&self) -> String {
        self.targets.first().map_or_else(
            || "context-1".to_string(),
            |target| target.browser_context_id.clone(),
        )
    }

    fn target_index(&self, target_id: &str) -> Option<usize> {
        self.targets
            .iter()
            .position(|target| target.target_id == target_id)
    }

    fn session_index(&self, session_id: Option<&str>) -> Option<usize> {
        match session_id {
            // The default session belongs to the first target. Once the last
            // target is closed there is no default session left; returning
            // `Some(0)` here would index an empty vector.
            None | Some("browser-session") => (!self.targets.is_empty()).then_some(0),
            Some(session_id) => self
                .targets
                .iter()
                .position(|target| target.session_id == session_id),
        }
    }

    fn target_handle(&self, index: usize) -> TargetHandle {
        TargetHandle {
            actor: Arc::clone(&self.targets[index].actor),
            event_session: Arc::clone(&self.targets[index].event_session),
        }
    }

    fn handle_for_session(&self, session_id: Option<&str>) -> Option<TargetHandle> {
        self.session_index(session_id)
            .map(|index| self.target_handle(index))
    }

    fn target_info(&self, index: usize) -> serde_json::Value {
        let target = &self.targets[index];
        let info = target.info.lock().clone();
        serde_json::json!({
            "targetId": target.target_id,
            "type": "page",
            "title": info.title,
            "url": info.url,
            "attached": target.attached,
            "canAccessOpener": false,
            "browserContextId": target.browser_context_id,
        })
    }

    fn attached_event(&self, index: usize) -> CdpEvent {
        let target = &self.targets[index];
        CdpEvent::new(
            "Target.attachedToTarget",
            serde_json::json!({
                "sessionId": target.session_id,
                "targetInfo": self.target_info(index),
                "waitingForDebugger": false,
            }),
        )
    }

    async fn create_target(
        &mut self,
        url: &str,
        browser_context_id: Option<String>,
    ) -> Result<(String, CdpEvent), String> {
        if self.targets.len() >= self.max_targets {
            return Err(format!(
                "target limit reached ({}) for this CDP connection",
                self.max_targets
            ));
        }
        let target_number = self.next_target;
        self.next_target += 1;
        let session_number = self.next_session;
        self.next_session += 1;
        let target_id = format!("target-{target_number}");
        let session_id = format!("session-{session_number}");
        let info = Arc::new(parking_lot::Mutex::new(TargetInfoSnapshot::default()));
        let actor = TargetActor::spawn(
            TargetSpec {
                html: String::new(),
                initial_url: Some(url.to_string()),
                frame_id: format!("frame-{target_number}"),
                stealth: self.stealth,
                profile: self.profile.clone(),
                options: self.options.clone(),
                info: Arc::clone(&info),
                broker: Arc::clone(&self.broker),
            },
            Arc::clone(&self.target_slots),
        )
        .await?;

        self.targets.push(TargetState {
            target_id: target_id.clone(),
            session_id,
            browser_context_id: browser_context_id.unwrap_or_else(|| self.default_context()),
            info,
            actor: Arc::new(actor),
            attached: false,
            event_session: Arc::new(parking_lot::Mutex::new(None)),
        });
        let index = self.targets.len() - 1;
        let created = CdpEvent::new(
            "Target.targetCreated",
            serde_json::json!({ "targetInfo": self.target_info(index) }),
        );
        Ok((target_id, created))
    }

    /// Handle the `Target.*` methods that need shared browser state.
    ///
    /// Returns `None` for an unknown `Target.*` method so the normal
    /// `CdpSession` dispatcher can produce the protocol `-32601` error.
    async fn handle_target(&mut self, req: &CdpRequest) -> Option<(String, Vec<CdpEvent>)> {
        let params = &req.params;
        let ok = |value: serde_json::Value| to_json(&CdpResponse::ok(req.id, value));
        let mut events = Vec::new();

        match req.method.as_str() {
            "Target.getTargets" => {
                let target_infos: Vec<serde_json::Value> = (0..self.targets.len())
                    .map(|index| self.target_info(index))
                    .collect();
                Some((
                    ok(serde_json::json!({ "targetInfos": target_infos })),
                    events,
                ))
            }
            "Target.getTargetInfo" => {
                let Some(index) = params
                    .get("targetId")
                    .and_then(|value| value.as_str())
                    .and_then(|target_id| self.target_index(target_id))
                else {
                    return Some((
                        to_json(&CdpError::internal(req.id, "No target with given id found")),
                        events,
                    ));
                };
                Some((
                    ok(serde_json::json!({ "targetInfo": self.target_info(index) })),
                    events,
                ))
            }
            "Target.setDiscoverTargets" => {
                let discover = params
                    .get("discover")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(true);
                if discover {
                    for index in 0..self.targets.len() {
                        events.push(CdpEvent::new(
                            "Target.targetCreated",
                            serde_json::json!({ "targetInfo": self.target_info(index) }),
                        ));
                    }
                }
                Some((ok(serde_json::json!({})), events))
            }
            "Target.setAutoAttach" => {
                self.auto_attach = params
                    .get("autoAttach")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(true);
                if self.auto_attach {
                    for index in 0..self.targets.len() {
                        self.targets[index].attached = true;
                        *self.targets[index].event_session.lock() =
                            Some(self.targets[index].session_id.clone());
                        events.push(self.attached_event(index));
                    }
                }
                Some((ok(serde_json::json!({})), events))
            }
            "Target.attachToTarget" => {
                let target_id = params
                    .get("targetId")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                let Some(index) = self.target_index(target_id) else {
                    return Some((
                        to_json(&CdpError::internal(req.id, "unknown target id")),
                        events,
                    ));
                };
                self.targets[index].attached = true;
                *self.targets[index].event_session.lock() =
                    Some(self.targets[index].session_id.clone());
                let session_id = self.targets[index].session_id.clone();
                events.push(self.attached_event(index));
                Some((ok(serde_json::json!({ "sessionId": session_id })), events))
            }
            "Target.attachToBrowserTarget" => Some((
                ok(serde_json::json!({ "sessionId": "browser-session" })),
                events,
            )),
            "Target.detachFromTarget" => {
                if let Some(index) =
                    self.session_index(params.get("sessionId").and_then(|value| value.as_str()))
                {
                    self.targets[index].attached = false;
                    *self.targets[index].event_session.lock() = None;
                }
                Some((ok(serde_json::json!({})), events))
            }
            "Target.createTarget" => {
                let url = params
                    .get("url")
                    .and_then(|value| value.as_str())
                    .unwrap_or("about:blank");
                let context = params
                    .get("browserContextId")
                    .and_then(|value| value.as_str())
                    .map(ToString::to_string);
                match self.create_target(url, context).await {
                    Ok((target_id, created)) => {
                        events.push(created);
                        if self.auto_attach {
                            let index = self.targets.len() - 1;
                            self.targets[index].attached = true;
                            *self.targets[index].event_session.lock() =
                                Some(self.targets[index].session_id.clone());
                            events.push(self.attached_event(index));
                        }
                        Some((ok(serde_json::json!({ "targetId": target_id })), events))
                    }
                    Err(error) => Some((to_json(&CdpError::internal(req.id, &error)), events)),
                }
            }
            "Target.closeTarget" => {
                let target_id = params
                    .get("targetId")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                if let Some(index) = self.target_index(target_id) {
                    let target = self.targets.remove(index);
                    events.push(CdpEvent::new(
                        "Target.targetDestroyed",
                        serde_json::json!({ "targetId": target.target_id }),
                    ));
                    if target.attached {
                        events.push(CdpEvent::new(
                            "Target.detachedFromTarget",
                            serde_json::json!({ "sessionId": target.session_id }),
                        ));
                    }
                    Some((ok(serde_json::json!({ "success": true })), events))
                } else {
                    Some((ok(serde_json::json!({ "success": false })), events))
                }
            }
            "Target.createBrowserContext" => {
                let context_id = format!("context-{}", self.next_context);
                self.next_context += 1;
                Some((
                    ok(serde_json::json!({ "browserContextId": context_id })),
                    events,
                ))
            }
            "Target.disposeBrowserContext" => {
                let context_id = params
                    .get("browserContextId")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                let mut index = self.targets.len();
                while index > 1 {
                    index -= 1;
                    if self.targets[index].browser_context_id == context_id {
                        let target = self.targets.remove(index);
                        events.push(CdpEvent::new(
                            "Target.targetDestroyed",
                            serde_json::json!({ "targetId": target.target_id }),
                        ));
                    }
                }
                Some((ok(serde_json::json!({})), events))
            }
            "Target.activateTarget" => Some((ok(serde_json::json!({})), events)),
            _ => None,
        }
    }

    async fn dispatch_handle(handle: TargetHandle, req: CdpRequest) -> (String, Vec<CdpEvent>) {
        let Some((response, mut events)) = handle.actor.request(req.clone()).await else {
            return (
                to_json(&CdpError::internal(req.id, "target actor is unavailable")),
                Vec::new(),
            );
        };
        if let Some(session_id) = handle.event_session.lock().clone() {
            for event in &mut events {
                if event.session_id.is_none() {
                    event.session_id = Some(session_id.clone());
                }
            }
        }
        (response, events)
    }
}

fn apply_page_options(
    page: &mut crate::page::Page,
    options: &ServerOptions,
    profile: Option<&StealthProfile>,
) {
    page.set_proxy(options.proxy.clone());
    page.set_subresource_block_types(options.block_types.clone());
    page.set_allow_private_network(options.allow_private_network);
    if let Some(profile) = profile {
        #[cfg(feature = "v8")]
        page.set_profile(profile.clone());
        #[cfg(not(feature = "v8"))]
        let _ = profile;
    }
}

async fn navigate_page(
    page: &mut crate::page::Page,
    url: &str,
) -> Result<(), crate::page::PageError> {
    if url == "about:blank" {
        page.reload_html("", "about:blank");
        page.load_subresources().await
    } else if let Some(html) = url.strip_prefix("data:text/html,") {
        page.reload_html(html, url);
        page.load_subresources().await
    } else {
        page.navigate(url).await
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "connection setup carries the server options, limits and shutdown handles"
)]
async fn handle_ws_connection(
    mut ws: hpx_yawc::WebSocket<hpx_yawc::HttpStream>,
    html: &str,
    stealth: bool,
    profile: Option<StealthProfile>,
    options: ServerOptions,
    limits: ServerLimits,
    target_slots: Arc<tokio::sync::Semaphore>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), Box<dyn std::error::Error>> {
    let command_timeout = options.command_timeout;
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    let broker = Arc::new(FetchBroker::new(event_tx));
    let mut connection = BrowserConnection::new(
        html,
        stealth,
        profile,
        options,
        Arc::clone(&broker),
        target_slots,
        limits.max_targets_per_connection,
    )
    .await?;
    let (completion_tx, mut completion_rx) =
        tokio::sync::mpsc::unbounded_channel::<(String, Vec<CdpEvent>)>();

    loop {
        tokio::select! {
            frame = ws.next() => {
                let Some(frame) = frame else { break };
                if frame.opcode() == OpCode::Close {
                    break;
                }
                if frame.opcode() != OpCode::Text {
                    continue;
                }
                let text = frame.as_str()?;
                let req: CdpRequest = match serde_json::from_str(text) {
                    Ok(request) => request,
                    Err(error) => {
                        let err_msg = format!(
                            r#"{{"error":{{"code":-32700,"message":"Parse error: {}"}}}}"#,
                            error.to_string().replace('"', "'")
                        );
                        ws.send(Frame::text(err_msg)).await?;
                        continue;
                    }
                };

                if req.method.starts_with("Fetch.") {
                    let (response, events) = broker.handle_command(&req).await;
                    for event in events {
                        ws.send(Frame::text(to_json(&event))).await?;
                    }
                    ws.send(Frame::text(response)).await?;
                    continue;
                }

                if req.method.starts_with("Target.")
                    && let Some(result) = connection.handle_target(&req).await {
                        let (response, events) = result;
                        for event in events {
                            ws.send(Frame::text(to_json(&event))).await?;
                        }
                        ws.send(Frame::text(response)).await?;
                        continue;
                    }

                // Browser-level commands do not belong to any target. Keep
                // `Browser.getVersion` working after the last target has been
                // closed instead of failing with "unknown session id".
                if req.method == "Browser.getVersion" {
                    let response = serde_json::json!({
                        "id": req.id,
                        "result": {
                            "protocolVersion": "1.3",
                            "product": concat!("hpx-browser/", env!("CARGO_PKG_VERSION")),
                            "revision": "0",
                            "userAgent": "Mozilla/5.0 hpx-browser",
                            "jsVersion": "V8",
                        }
                    });
                    ws.send(Frame::text(response.to_string())).await?;
                    continue;
                }

                let Some(handle) = connection.handle_for_session(req.session_id.as_deref()) else {
                    let error = to_json(&CdpError::internal(req.id, "unknown session id"));
                    ws.send(Frame::text(error)).await?;
                    continue;
                };
                let completion_tx = completion_tx.clone();
                tokio::spawn(async move {
                    let id = req.id;
                    let result = match tokio::time::timeout(
                        command_timeout,
                        BrowserConnection::dispatch_handle(handle, req),
                    )
                    .await
                    {
                        Ok(result) => result,
                        Err(_) => (
                            to_json(&CdpError::internal(id, "CDP command timed out")),
                            Vec::new(),
                        ),
                    };
                    let _ = completion_tx.send(result);
                });
            }
            Some((response, events)) = completion_rx.recv() => {
                for event in events {
                    ws.send(Frame::text(to_json(&event))).await?;
                }
                ws.send(Frame::text(response)).await?;
            }
            Some(event) = event_rx.recv() => {
                // Asynchronous events (e.g. Fetch.requestPaused) must reach
                // the client while the originating command is still pending.
                ws.send(Frame::text(to_json(&event))).await?;
            }
            () = wait_for_shutdown(&mut shutdown_rx) => break,
        }
    }

    Ok(())
}

/// Resolve when the server asks connections to stop.
///
/// The caller must check `*shutdown_rx.borrow()` before awaiting `changed()`;
/// `watch` replays the latest value, so a shutdown that raced with the loop is
/// observed on the next iteration.
async fn wait_for_shutdown(shutdown_rx: &mut watch::Receiver<bool>) {
    if *shutdown_rx.borrow_and_update() {
        return;
    }
    let _ = shutdown_rx.changed().await;
}

async fn handle_http(
    stream: tokio::net::TcpStream,
    options: &ServerOptions,
) -> Result<(), Box<dyn std::error::Error>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut stream = stream;
    let mut buf = vec![0u8; 4096];
    let n = stream.read(&mut buf).await?;
    let request = String::from_utf8_lossy(&buf[..n]);
    let path = request
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .unwrap_or("/");

    // `/json/version` and `/json` hand out the WebSocket URL, so a DNS-rebound
    // page must not read them either (see `is_loopback_host`). A missing `Host`
    // is refused as well: HTTP/1.1 requires it and every browser sends it.
    let host = request
        .lines()
        .skip(1)
        .take_while(|line| !line.is_empty())
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("host").then_some(value.trim())
        });
    if !host.is_some_and(is_loopback_host) {
        let resp = "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        stream.write_all(resp.as_bytes()).await?;
        return Ok(());
    }

    let addr = stream.local_addr()?;
    let public_port = options.advertise_port.unwrap_or_else(|| addr.port());
    let ws_root = format!("ws://127.0.0.1:{public_port}");
    let browser_ws = format!("{ws_root}/devtools/browser");
    let page_ws = format!("{ws_root}/devtools/page/target-1");
    let target = serde_json::json!({
        "description": "",
        "devtoolsFrontendUrl": "",
        "id": "target-1",
        "title": "",
        "type": "page",
        "url": "about:blank",
        "webSocketDebuggerUrl": page_ws,
    });

    let body = match path {
        "/hello" => {
            let resp = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 5\r\nConnection: close\r\n\r\nHello";
            stream.write_all(resp.as_bytes()).await?;
            return Ok(());
        }
        "/json/version" | "/devtools/browser" => serde_json::json!({
            "Browser": "hpx-browser/0.1.0",
            "Protocol-Version": "1.3",
            "User-Agent": "hpx-browser/0.1.0",
            "V8-Version": "12.x",
            "WebKit-Version": "0",
            "webSocketDebuggerUrl": browser_ws,
        })
        .to_string(),
        "/json" | "/json/list" => serde_json::json!([target]).to_string(),
        path if path.starts_with("/devtools/page/") => target.to_string(),
        "/json/new" => target.to_string(),
        path if path.starts_with("/json/close/") => "Target is closing".to_string(),
        _ => {
            let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            stream.write_all(resp.as_bytes()).await?;
            return Ok(());
        }
    };

    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    stream.write_all(resp.as_bytes()).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[test]
    fn server_starts_and_stops() {
        let server = CdpServer::start_ephemeral("<html><body>Hello</body></html>").unwrap();
        assert!(server.port() > 0);
        assert!(server.ws_url().contains("127.0.0.1"));
        drop(server);
    }

    #[test]
    fn cdp_server_accepts_stealth_param() {
        let server = CdpServer::start("<html></html>", 0, true, None).expect("should start");
        assert!(server.port() > 0);
        drop(server);
    }

    #[test]
    fn loopback_host_accepts_only_loopback_names() {
        for host in [
            "localhost",
            "LocalHost:9222",
            "127.0.0.1",
            "127.0.0.1:9222",
            "127.1.2.3",
            "[::1]",
            "[::1]:9222",
        ] {
            assert!(is_loopback_host(host), "{host} should be accepted");
        }
        for host in [
            "",
            "evil.example",
            "evil.example:9222",
            "localhost.evil.example",
            "127.0.0.1.nip.io",
            "192.168.1.10:9222",
            "::1",
            "[::2]:9222",
            "[::1]x",
            "localhost:",
            "localhost:http",
        ] {
            assert!(!is_loopback_host(host), "{host} should be refused");
        }
    }

    /// Send one raw request and return what the server answers first.
    async fn raw_response(port: u16, request: &str) -> String {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut buf = vec![0u8; 4096];
        let n = stream.read(&mut buf).await.unwrap();
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }

    fn ws_upgrade_request(host: &str, origin: Option<&str>) -> String {
        let origin = origin.map_or_else(String::new, |o| format!("Origin: {o}\r\n"));
        format!(
            "GET / HTTP/1.1\r\nHost: {host}\r\n{origin}Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        )
    }

    #[tokio::test]
    async fn ws_upgrade_from_a_web_page_is_forbidden() {
        // Regression: the upgrade never looked at `Origin` or `Host`, so any
        // page the user visited could drive the browser over CDP.
        let server = CdpServer::start_ephemeral("<html></html>").unwrap();
        let port = server.port();

        let cross_origin =
            ws_upgrade_request(&format!("127.0.0.1:{port}"), Some("https://evil.example"));
        let response = raw_response(port, &cross_origin).await;
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");

        let rebound = ws_upgrade_request(&format!("evil.example:{port}"), None);
        let response = raw_response(port, &rebound).await;
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");

        let local = ws_upgrade_request(&format!("localhost:{port}"), None);
        let response = raw_response(port, &local).await;
        assert!(response.starts_with("HTTP/1.1 101"), "{response}");
    }

    #[tokio::test]
    async fn json_endpoints_refuse_a_non_loopback_host() {
        // Regression: a DNS-rebound page could read `webSocketDebuggerUrl`.
        let server = CdpServer::start_ephemeral("<html></html>").unwrap();
        let port = server.port();
        let request = |host: &str| {
            format!("GET /json/version HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n")
        };

        let response = raw_response(port, &request(&format!("rebind.example:{port}"))).await;
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");
        assert!(!response.contains("webSocketDebuggerUrl"), "{response}");

        let no_host = "GET /json/version HTTP/1.1\r\nConnection: close\r\n\r\n";
        let response = raw_response(port, no_host).await;
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");

        let response = raw_response(port, &request(&format!("[::1]:{port}"))).await;
        assert!(response.contains("webSocketDebuggerUrl"), "{response}");
    }

    async fn ws_handshake(
        stream: &mut tokio::net::TcpStream,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let key_bytes: [u8; 16] = rand::random();
        let key = base64_encode(&key_bytes);

        let request = format!(
            "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n\r\n",
            key
        );
        stream.write_all(request.as_bytes()).await?;

        let mut buf = vec![0u8; 4096];
        let n = stream.read(&mut buf).await?;
        let response = String::from_utf8_lossy(&buf[..n]);
        assert!(
            response.contains("101"),
            "WebSocket upgrade failed: {response}"
        );

        Ok(())
    }

    fn base64_encode(bytes: &[u8]) -> String {
        const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
            let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
            let triple = (b0 << 16) | (b1 << 8) | b2;
            out.push(CHARS[((triple >> 18) & 0x3F) as usize] as char);
            out.push(CHARS[((triple >> 12) & 0x3F) as usize] as char);
            if chunk.len() > 1 {
                out.push(CHARS[((triple >> 6) & 0x3F) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(CHARS[(triple & 0x3F) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }

    fn ws_encode_text(payload: &str) -> Vec<u8> {
        let payload_bytes = payload.as_bytes();
        let len = payload_bytes.len();
        let mut frame = Vec::new();
        frame.push(0x81); // FIN + text opcode
        if len < 126 {
            frame.push(len as u8 | 0x80); // masked
        } else if len < 65536 {
            frame.push(0x7E | 0x80);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x7F | 0x80);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        let mask: [u8; 4] = rand::random();
        frame.extend_from_slice(&mask);
        for (i, &b) in payload_bytes.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }
        frame
    }

    async fn ws_read_text(
        stream: &mut tokio::net::TcpStream,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let mut header = [0u8; 2];
        stream.read_exact(&mut header).await?;
        let opcode = header[0] & 0x0F;
        let masked = header[1] & 0x80 != 0;
        let mut len = (header[1] & 0x7F) as u64;
        if len == 126 {
            let mut b = [0u8; 2];
            stream.read_exact(&mut b).await?;
            len = u16::from_be_bytes(b) as u64;
        } else if len == 127 {
            let mut b = [0u8; 8];
            stream.read_exact(&mut b).await?;
            len = u64::from_be_bytes(b);
        }
        let mut mask = [0u8; 4];
        if masked {
            stream.read_exact(&mut mask).await?;
        }
        let mut payload = vec![0u8; len as usize];
        stream.read_exact(&mut payload).await?;
        if masked {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
        }
        if opcode == 0x8 {
            return Err("connection closed".into());
        }
        Ok(String::from_utf8(payload)?)
    }

    #[test]
    fn multi_page_concurrent_navigations() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();

        rt.block_on(local.run_until(async {
            let server = CdpServer::start_ephemeral("<html><body>init</body></html>").unwrap();
            let port = server.port();

            let mut handles = Vec::new();
            for i in 0..10 {
                let addr = format!("127.0.0.1:{}", port);
                handles.push(tokio::task::spawn_local(async move {
                    let mut stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
                    ws_handshake(&mut stream).await.unwrap();

                    let navigate_msg = serde_json::json!({
                        "id": 1,
                        "method": "Page.navigate",
                        // Use a data URL: this test is about concurrent
                        // connection handling, not live-network reachability.
                        "params": { "url": format!("data:text/html,<html><body>page{}</body></html>", i) }
                    })
                    .to_string();

                    stream
                        .write_all(&ws_encode_text(&navigate_msg))
                        .await
                        .unwrap();

                    let response = ws_read_text(&mut stream).await.unwrap();
                    let parsed: serde_json::Value = serde_json::from_str(&response).unwrap();
                    assert!(
                        parsed.get("result").is_some(),
                        "Expected result in response for page {i}: {response}"
                    );
                    assert!(
                        parsed["result"].get("frameId").is_some(),
                        "Missing frameId for page {i}: {response}"
                    );
                    i
                }));
            }

            let mut results = Vec::new();
            for h in handles {
                results.push(h.await.unwrap());
            }
            results.sort_unstable();
            assert_eq!(results, (0..10).collect::<Vec<_>>());

            drop(server);
        }));
    }
    async fn ws_call(
        stream: &mut tokio::net::TcpStream,
        id: u64,
        method: &str,
        params: serde_json::Value,
        session_id: Option<&str>,
    ) -> serde_json::Value {
        let mut message = serde_json::json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(session_id) = session_id {
            message["sessionId"] = serde_json::Value::String(session_id.to_string());
        }
        stream
            .write_all(&ws_encode_text(&message.to_string()))
            .await
            .expect("write");
        loop {
            let response = ws_read_text(stream).await.expect("read");
            let value: serde_json::Value = serde_json::from_str(&response).expect("json");
            if value.get("id").and_then(|id| id.as_u64()) == Some(id) {
                return value;
            }
        }
    }

    #[test]
    fn target_domain_lifecycle_over_websocket() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();

        rt.block_on(local.run_until(async {
            let server = CdpServer::start_ephemeral("<html><body>init</body></html>").unwrap();
            let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", server.port()))
                .await
                .unwrap();
            ws_handshake(&mut stream).await.unwrap();

            let version = ws_call(
                &mut stream,
                1,
                "Browser.getVersion",
                serde_json::json!({}),
                None,
            )
            .await;
            assert!(version.get("result").is_some(), "{version}");

            let targets = ws_call(
                &mut stream,
                2,
                "Target.getTargets",
                serde_json::json!({}),
                None,
            )
            .await;
            let infos = targets["result"]["targetInfos"]
                .as_array()
                .expect("targets");
            assert!(!infos.is_empty());
            let target_id = infos[0]["targetId"]
                .as_str()
                .expect("target id")
                .to_string();

            let unknown = ws_call(
                &mut stream,
                3,
                "Target.getTargetInfo",
                serde_json::json!({"targetId": "missing"}),
                None,
            )
            .await;
            assert!(unknown.get("error").is_some(), "{unknown}");

            let known = ws_call(
                &mut stream,
                4,
                "Target.getTargetInfo",
                serde_json::json!({"targetId": target_id}),
                None,
            )
            .await;
            assert!(known["result"].get("targetInfo").is_some(), "{known}");

            let discover = ws_call(
                &mut stream,
                5,
                "Target.setDiscoverTargets",
                serde_json::json!({"discover": true}),
                None,
            )
            .await;
            assert!(discover.get("result").is_some(), "{discover}");

            let auto = ws_call(
                &mut stream,
                6,
                "Target.setAutoAttach",
                serde_json::json!({"autoAttach": true}),
                None,
            )
            .await;
            assert!(auto.get("result").is_some(), "{auto}");

            let attach = ws_call(
                &mut stream,
                7,
                "Target.attachToTarget",
                serde_json::json!({"targetId": target_id}),
                None,
            )
            .await;
            let session_id = attach["result"]["sessionId"]
                .as_str()
                .expect("session")
                .to_string();

            let eval = ws_call(
                &mut stream,
                8,
                "Runtime.evaluate",
                serde_json::json!({"expression": "1 + 1", "returnByValue": true}),
                Some(&session_id),
            )
            .await;
            assert!(eval.get("result").is_some(), "{eval}");

            let browser_session = ws_call(
                &mut stream,
                9,
                "Target.attachToBrowserTarget",
                serde_json::json!({}),
                None,
            )
            .await;
            assert!(browser_session["result"].get("sessionId").is_some());

            let context = ws_call(
                &mut stream,
                10,
                "Target.createBrowserContext",
                serde_json::json!({}),
                None,
            )
            .await;
            let context_id = context["result"]["browserContextId"]
                .as_str()
                .expect("context id")
                .to_string();

            let created = ws_call(
                &mut stream,
                11,
                "Target.createTarget",
                serde_json::json!({
                    "url": "data:text/html,<html><body>new</body></html>",
                    "browserContextId": context_id,
                }),
                None,
            )
            .await;
            let new_target = created["result"]["targetId"]
                .as_str()
                .expect("new target")
                .to_string();

            let new_info = ws_call(
                &mut stream,
                12,
                "Target.getTargetInfo",
                serde_json::json!({"targetId": new_target}),
                None,
            )
            .await;
            assert!(new_info["result"].get("targetInfo").is_some());

            let closed = ws_call(
                &mut stream,
                13,
                "Target.closeTarget",
                serde_json::json!({"targetId": new_target}),
                None,
            )
            .await;
            assert_eq!(closed["result"]["success"], true, "{closed}");

            let disposed = ws_call(
                &mut stream,
                14,
                "Target.disposeBrowserContext",
                serde_json::json!({"browserContextId": context_id}),
                None,
            )
            .await;
            assert!(disposed.get("result").is_some());

            let detached = ws_call(
                &mut stream,
                15,
                "Target.detachFromTarget",
                serde_json::json!({"sessionId": session_id}),
                None,
            )
            .await;
            assert!(detached.get("result").is_some());
            let activated = ws_call(
                &mut stream,
                16,
                "Target.activateTarget",
                serde_json::json!({"targetId": target_id}),
                None,
            )
            .await;
            assert!(activated.get("result").is_some());

            drop(server);
        }));
    }

    #[test]
    fn server_options_default_and_custom() {
        let options = ServerOptions::default();
        assert_eq!(options.max_connections, 64);
        assert!(!options.allow_private_network);
        assert!(options.block_types.is_empty());
        let mut options = options;
        options.max_connections = 1;
        options.allow_private_network = true;
        options.advertise_port = Some(1234);
        options.initial_url = Some("data:text/html,<html></html>".to_string());
        options.command_timeout = Duration::from_millis(1);
        let server = CdpServer::start_with_options("<html></html>", 0, false, None, options)
            .expect("server");
        assert!(server.port() > 0);
    }

    #[tokio::test]
    async fn http_json_endpoints_return_expected_payloads() {
        let server = CdpServer::start_ephemeral("<html></html>").unwrap();
        let port = server.port();
        let request = |path: &str| {
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n")
        };
        for (path, needle) in [
            ("/hello", "Hello"),
            ("/json/version", "webSocketDebuggerUrl"),
            ("/devtools/browser", "webSocketDebuggerUrl"),
            ("/json", "target-1"),
            ("/json/list", "target-1"),
            ("/json/new", "target-1"),
            ("/json/close/target-1", "closing"),
            ("/devtools/page/target-1", "target-1"),
        ] {
            let response = raw_response(port, &request(path)).await;
            assert!(response.starts_with("HTTP/1.1 200"), "{path}: {response}");
            assert!(response.contains(needle), "{path}: {response}");
        }
        let response = raw_response(port, &request("/missing")).await;
        assert!(response.starts_with("HTTP/1.1 404"), "{response}");
    }

    #[tokio::test]
    async fn websocket_upgrade_requires_version_and_key() {
        let server = CdpServer::start_ephemeral("<html></html>").unwrap();
        let port = server.port();
        let base = format!(
            "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
        );
        for suffix in [
            "Sec-WebSocket-Version: 12\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
            "Sec-WebSocket-Version: 13\r\n\r\n",
        ] {
            let response = raw_response(port, &format!("{base}{suffix}")).await;
            assert!(
                response.starts_with("HTTP/1.1 400") || response.starts_with("HTTP/1.1 426"),
                "{response}"
            );
        }
    }
}
