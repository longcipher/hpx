use std::{future::Future, hash::Hash, sync::Arc};

use scc::HashMap as SccHashMap;
use tokio::sync::Mutex;

use super::{KeyedConnectionManager, ProtocolHandler, WsClient};
use crate::transport::error::{TransportError, TransportResult};

/// Shared keyed WebSocket lifecycle operations for exchange managers.
///
/// Exchange crates keep ownership of key-to-config resolution, authentication,
/// token refresh, and protocol handler construction. This supervisor only owns
/// the repeated lifecycle flow around a keyed [`WsClient`] store.
pub struct KeyedWebSocketSupervisor<K, H>
where
    K: Eq + Hash,
    H: ProtocolHandler + Clone,
{
    connections: KeyedConnectionManager<K, H>,
    /// Per-key connect mutexes: same-key `ensure_connected` races serialize
    /// here while different keys connect in parallel (no global lock).
    connect_locks: SccHashMap<K, Arc<Mutex<()>>>,
}

impl<K, H> KeyedWebSocketSupervisor<K, H>
where
    K: Eq + Hash,
    H: ProtocolHandler + Clone,
{
    /// Create an empty keyed supervisor.
    #[must_use]
    pub fn new() -> Self {
        Self {
            connections: KeyedConnectionManager::new(),
            connect_locks: SccHashMap::new(),
        }
    }

    /// Connect a key with an exchange-provided async connector and store the client.
    ///
    /// The connector future is boxed at this boundary on purpose: venue
    /// connector futures nest the full WS/REST client stack (tower layers,
    /// TLS, supervisor generics) and proving `Send` for the concrete type at
    /// every outer await site overflows the trait solver. Boxing once here
    /// keeps one proof obligation instead of N nested copies.
    pub async fn connect<E, C, F>(&self, key: K, connector: C) -> Result<WsClient<H>, E>
    where
        K: Clone,
        C: FnOnce(K) -> F,
        F: Future<Output = Result<WsClient<H>, E>> + Send,
    {
        let client = Box::pin(connector(key.clone())).await?;
        self.connections.insert(key, client.clone()).await;
        Ok(client)
    }

    /// Return the existing live client or create one through the connector.
    ///
    /// Double-checked on [`WsClient::is_connected`] (actor alive), deliberately
    /// NOT `is_ready` (handshake complete): a client that is still handshaking
    /// is reusable — subscriptions issued before readiness are deferred and
    /// flushed on connect by the driver. Gating dedup on readiness would dial
    /// a second connection for every in-flight handshake (and lose the
    /// concurrent-dedup guarantee). Callers that need traffic readiness must
    /// check `is_ready()` themselves. The per-key shard is held across the
    /// connect future: same-key races dedup to one dial, different keys never
    /// block each other.
    pub async fn ensure_connected<E, C, F>(&self, key: K, connector: C) -> Result<WsClient<H>, E>
    where
        K: Clone,
        C: FnOnce(K) -> F,
        F: Future<Output = Result<WsClient<H>, E>> + Send,
    {
        if let Some(client) = self.get(&key)
            && client.is_connected()
        {
            return Ok(client);
        }

        let shard = self.shard_for(&key);
        let _guard = shard.lock().await;

        if let Some(client) = self.get(&key)
            && client.is_connected()
        {
            return Ok(client);
        }

        self.connect(key, connector).await
    }

    /// Return the connect mutex for a key, creating it on first use.
    fn shard_for(&self, key: &K) -> Arc<Mutex<()>>
    where
        K: Clone,
    {
        Arc::clone(
            &self
                .connect_locks
                .entry_sync(key.clone())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    /// Get a cloned client for a key.
    pub fn get(&self, key: &K) -> Option<WsClient<H>> {
        self.connections.get(key)
    }

    /// Disconnect a specific keyed client.
    ///
    /// Also drops the per-key connect mutex so `connect_locks` does not grow
    /// with every key ever dialed. A concurrent `ensure_connected` that
    /// already holds the removed mutex keeps it alive via its `Arc` clone and
    /// finishes its dial; the worst case is one redundant connect during
    /// disconnect, which `insert` resolves by closing the replaced client.
    pub async fn disconnect(&self, key: &K) -> TransportResult<()> {
        self.connect_locks.remove_sync(key);
        if let Some(client) = self.connections.remove(key) {
            client.close().await?;
        }

        Ok(())
    }

    /// Disconnect all keyed clients and collect any close failures.
    pub async fn disconnect_all(&self) -> Vec<(K, TransportError)>
    where
        K: Clone,
    {
        let mut errors = Vec::new();

        for key in self.connections.keys() {
            if let Err(error) = self.disconnect(&key).await {
                errors.push((key, error));
            }
        }
        // Remove any connect-mutex entries left behind by failed dials
        // (a lock can exist without a stored client).
        self.connect_locks.clear_sync();

        errors
    }

    /// Check whether a key has a live connection.
    #[must_use]
    pub fn is_connected(&self, key: &K) -> bool {
        self.connections.is_connected(key)
    }

    /// Number of tracked connections.
    #[must_use]
    pub fn len(&self) -> usize {
        self.connections.len()
    }

    /// Whether the supervisor is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.connections.is_empty()
    }
}

impl<K, H> Default for KeyedWebSocketSupervisor<K, H>
where
    K: Eq + Hash,
    H: ProtocolHandler + Clone,
{
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use bytes::Bytes;
    use futures_util::{SinkExt, StreamExt};
    use hpx_yawc::{
        Options, WebSocket,
        frame::{Frame, OpCode},
    };
    use http_body_util::Empty;
    use hyper::{Request, Response, body::Incoming, server::conn::http1, service::service_fn};
    use hyper_util::rt::TokioIo;
    use tokio::{net::TcpListener, sync::Mutex};

    use super::*;
    use crate::transport::ws::{MessageKind, RequestId, Topic, WsConfig, WsMessage};

    #[derive(Clone)]
    struct TestHandler;

    impl ProtocolHandler for TestHandler {
        fn classify_message(&self, _message: &str) -> MessageKind {
            MessageKind::Unknown
        }

        fn extract_request_id(&self, _message: &str) -> Option<RequestId> {
            None
        }

        fn extract_topic(&self, _message: &str) -> Option<Topic> {
            None
        }

        fn build_subscribe(&self, _topics: &[Topic], _request_id: RequestId) -> WsMessage {
            WsMessage::text("{}")
        }

        fn build_unsubscribe(&self, _topics: &[Topic], _request_id: RequestId) -> WsMessage {
            WsMessage::text("{}")
        }
    }

    #[derive(Default)]
    struct TestServerState {
        connections_by_path: Mutex<BTreeMap<String, usize>>,
    }

    async fn start_test_server(state: Arc<TestServerState>) -> TransportResult<String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| TransportError::internal(e.to_string()))?;
        let addr = listener
            .local_addr()
            .map_err(|e| TransportError::internal(e.to_string()))?;

        tokio::spawn(async move {
            loop {
                let (stream, _) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(_) => return,
                };

                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let connection = http1::Builder::new()
                        .serve_connection(
                            io,
                            service_fn(move |req| test_server_upgrade(req, Arc::clone(&state))),
                        )
                        .with_upgrades();

                    let _ = connection.await;
                });
            }
        });

        Ok(format!("ws://{addr}"))
    }

    async fn test_server_upgrade(
        mut req: Request<Incoming>,
        state: Arc<TestServerState>,
    ) -> hpx_yawc::Result<Response<Empty<Bytes>>> {
        let path = req.uri().path().to_string();
        let (response, fut) = WebSocket::upgrade_with_options(&mut req, Options::default())?;

        tokio::spawn(async move {
            if let Ok(mut ws) = fut.await {
                {
                    let mut connections = state.connections_by_path.lock().await;
                    *connections.entry(path.clone()).or_default() += 1;
                }

                while let Some(frame) = ws.next().await {
                    if frame.opcode() == OpCode::Close {
                        break;
                    }

                    if frame.opcode() == OpCode::Ping {
                        let _ = ws.send(Frame::pong(frame.payload().clone())).await;
                    }
                }
            }
        });

        Ok(response)
    }

    async fn connect_test_client(
        base_url: &str,
        path: String,
        attempts: Arc<AtomicUsize>,
    ) -> TransportResult<WsClient<TestHandler>> {
        attempts.fetch_add(1, Ordering::Relaxed);

        let mut config = WsConfig::new(format!("{base_url}{path}"));
        config.ping_interval = Duration::from_secs(60);
        config.request_timeout = Duration::from_secs(1);

        WsClient::connect(config, TestHandler).await
    }

    #[tokio::test]
    async fn supervisor_starts_empty() {
        let supervisor = KeyedWebSocketSupervisor::<String, TestHandler>::new();

        assert!(supervisor.is_empty());
        assert_eq!(supervisor.len(), 0);
        assert!(supervisor.get(&"spot".to_string()).is_none());
        assert!(!supervisor.is_connected(&"spot".to_string()));
    }

    #[tokio::test]
    async fn connect_stores_client_and_reports_connected() -> TransportResult<()> {
        let state = Arc::new(TestServerState::default());
        let base_url = start_test_server(Arc::clone(&state)).await?;
        let attempts = Arc::new(AtomicUsize::new(0));
        let supervisor = KeyedWebSocketSupervisor::<String, TestHandler>::new();
        let key = "spot".to_string();

        let client = supervisor
            .connect(key.clone(), |path| {
                connect_test_client(&base_url, format!("/{path}"), Arc::clone(&attempts))
            })
            .await?;

        assert!(client.is_connected());
        assert!(supervisor.is_connected(&key));
        assert!(supervisor.get(&key).is_some());
        assert_eq!(supervisor.len(), 1);
        assert_eq!(attempts.load(Ordering::Relaxed), 1);

        supervisor.disconnect(&key).await?;
        Ok(())
    }

    #[tokio::test]
    async fn ensure_connected_reuses_existing_live_client() -> TransportResult<()> {
        let state = Arc::new(TestServerState::default());
        let base_url = start_test_server(Arc::clone(&state)).await?;
        let attempts = Arc::new(AtomicUsize::new(0));
        let supervisor = KeyedWebSocketSupervisor::<String, TestHandler>::new();
        let key = "spot".to_string();

        let first = supervisor
            .ensure_connected(key.clone(), |path| {
                connect_test_client(&base_url, format!("/{path}"), Arc::clone(&attempts))
            })
            .await?;

        let second = supervisor
            .ensure_connected(key.clone(), |path| {
                connect_test_client(&base_url, format!("/{path}"), Arc::clone(&attempts))
            })
            .await?;

        assert!(first.is_connected());
        assert!(second.is_connected());
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
        assert_eq!(supervisor.len(), 1);

        supervisor.disconnect(&key).await?;
        Ok(())
    }

    #[tokio::test]
    async fn disconnect_removes_client() -> TransportResult<()> {
        let state = Arc::new(TestServerState::default());
        let base_url = start_test_server(Arc::clone(&state)).await?;
        let attempts = Arc::new(AtomicUsize::new(0));
        let supervisor = KeyedWebSocketSupervisor::<String, TestHandler>::new();
        let key = "spot".to_string();

        supervisor
            .connect(key.clone(), |path| {
                connect_test_client(&base_url, format!("/{path}"), Arc::clone(&attempts))
            })
            .await?;
        assert!(supervisor.is_connected(&key));

        supervisor.disconnect(&key).await?;

        assert!(supervisor.get(&key).is_none());
        assert!(!supervisor.is_connected(&key));
        assert!(supervisor.is_empty());

        Ok(())
    }

    #[tokio::test]
    async fn ensure_connected_deduplicates_concurrent_connect_attempts() -> TransportResult<()> {
        let state = Arc::new(TestServerState::default());
        let base_url = start_test_server(Arc::clone(&state)).await?;
        let supervisor = Arc::new(KeyedWebSocketSupervisor::<String, TestHandler>::new());
        let connect_calls = Arc::new(AtomicUsize::new(0));

        let task_one = {
            let supervisor = Arc::clone(&supervisor);
            let base_url = base_url.clone();
            let connect_calls = Arc::clone(&connect_calls);
            tokio::spawn(async move {
                supervisor
                    .ensure_connected("btc".to_string(), move |key| {
                        let base_url = base_url.clone();
                        let connect_calls = Arc::clone(&connect_calls);
                        async move {
                            connect_calls.fetch_add(1, Ordering::Relaxed);
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            let config = WsConfig::new(format!("{base_url}/{key}"));
                            WsClient::connect(config, TestHandler).await
                        }
                    })
                    .await
            })
        };

        let task_two = {
            let supervisor = Arc::clone(&supervisor);
            let base_url = base_url.clone();
            let connect_calls = Arc::clone(&connect_calls);
            tokio::spawn(async move {
                supervisor
                    .ensure_connected("btc".to_string(), move |key| {
                        let base_url = base_url.clone();
                        let connect_calls = Arc::clone(&connect_calls);
                        async move {
                            connect_calls.fetch_add(1, Ordering::Relaxed);
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            let config = WsConfig::new(format!("{base_url}/{key}"));
                            WsClient::connect(config, TestHandler).await
                        }
                    })
                    .await
            })
        };

        let first = task_one.await.expect("task one should join")?;
        let second = task_two.await.expect("task two should join")?;

        assert_eq!(connect_calls.load(Ordering::Relaxed), 1);
        assert!(first.is_connected());
        assert!(second.is_connected());
        assert_eq!(supervisor.len(), 1);

        // Wait for the server accept counter instead of relying on a fixed
        // sleep: under a loaded scheduler the accept task can lag the client.
        for _ in 0..50 {
            if state.connections_by_path.lock().await.get("/btc") == Some(&1) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let connections = state.connections_by_path.lock().await;
        assert_eq!(connections.get("/btc"), Some(&1));

        Ok(())
    }

    #[tokio::test]
    async fn disconnect_all_removes_all_clients() -> TransportResult<()> {
        let state = Arc::new(TestServerState::default());
        let base_url = start_test_server(Arc::clone(&state)).await?;
        let attempts = Arc::new(AtomicUsize::new(0));
        let supervisor = KeyedWebSocketSupervisor::<String, TestHandler>::new();

        for key in ["spot", "futures"] {
            supervisor
                .connect(key.to_string(), |path| {
                    connect_test_client(&base_url, format!("/{path}"), Arc::clone(&attempts))
                })
                .await?;
        }

        let errors = supervisor.disconnect_all().await;

        assert!(errors.is_empty());
        assert!(supervisor.is_empty());
        assert!(!supervisor.is_connected(&"spot".to_string()));
        assert!(!supervisor.is_connected(&"futures".to_string()));

        Ok(())
    }
}

impl<K, H> std::fmt::Debug for KeyedWebSocketSupervisor<K, H>
where
    K: Eq + std::hash::Hash,
    H: ProtocolHandler + Clone,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyedWebSocketSupervisor")
            .field("connections", &self.connections)
            .finish_non_exhaustive()
    }
}
