use std::{future::Future, hash::Hash, sync::Arc};

use tokio::sync::{broadcast, oneshot};

use super::{
    KeyedWebSocketSupervisor, ProtocolHandler, Topic, WsClient, WsMessage,
    connection::SubscriptionGuard,
};
use crate::transport::error::TransportError;

const DEFAULT_TYPED_CHANNEL_CAPACITY: usize = 256;
type TypedDecoder<T> = dyn Fn(&WsMessage) -> Option<T> + Send + Sync;

trait TypedSubscriptionRelease: Send + Sync {
    fn release(&self);
}

struct FnTypedSubscriptionRelease<F>
where
    F: Fn() + Send + Sync,
{
    release: F,
}

impl<F> TypedSubscriptionRelease for FnTypedSubscriptionRelease<F>
where
    F: Fn() + Send + Sync,
{
    fn release(&self) {
        (self.release)();
    }
}

struct ChainedTypedSubscriptionRelease {
    releases: Vec<Arc<dyn TypedSubscriptionRelease>>,
}

impl TypedSubscriptionRelease for ChainedTypedSubscriptionRelease {
    fn release(&self) {
        for release in &self.releases {
            release.release();
        }
    }
}

/// Typed subscription guard that receives decoded updates.
///
/// This wraps a broadcast receiver for typed payloads and automatically
/// releases the underlying typed subscription when dropped.
pub struct TypedSubscriptionGuard<T> {
    rx: Option<broadcast::Receiver<T>>,
    release: Option<Arc<dyn TypedSubscriptionRelease>>,
}

impl<T> TypedSubscriptionGuard<T> {
    /// Create a guard from an existing typed broadcast receiver.
    pub fn from_receiver(rx: broadcast::Receiver<T>) -> Self {
        Self {
            rx: Some(rx),
            release: None,
        }
    }

    fn with_release(
        rx: broadcast::Receiver<T>,
        release: Arc<dyn TypedSubscriptionRelease>,
    ) -> Self {
        Self {
            rx: Some(rx),
            release: Some(release),
        }
    }

    /// Attach an additional release hook that runs when the guard is dropped.
    #[must_use]
    pub fn with_release_hook(mut self, release: impl Fn() + Send + Sync + 'static) -> Self {
        let extra_release: Arc<dyn TypedSubscriptionRelease> =
            Arc::new(FnTypedSubscriptionRelease { release });

        self.release = Some(match self.release.take() {
            Some(existing_release) => Arc::new(ChainedTypedSubscriptionRelease {
                releases: vec![existing_release, extra_release],
            }),
            None => extra_release,
        });

        self
    }
}

impl<T> Drop for TypedSubscriptionGuard<T> {
    fn drop(&mut self) {
        if let Some(release) = &self.release {
            release.release();
        }
    }
}

impl<T: Clone> TypedSubscriptionGuard<T> {
    /// Receive the next typed message from this subscription with broadcast status.
    pub async fn recv_result(&mut self) -> Result<T, broadcast::error::RecvError> {
        let Some(rx) = self.rx.as_mut() else {
            return Err(broadcast::error::RecvError::Closed);
        };

        rx.recv().await
    }

    /// Receive the next typed message from this subscription.
    pub async fn recv(&mut self) -> Option<T> {
        loop {
            match self.recv_result().await {
                Ok(message) => return Some(message),
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }

    /// Try to receive a typed message without blocking, preserving lagged state.
    pub fn try_recv_result(&mut self) -> Result<T, broadcast::error::TryRecvError> {
        let Some(rx) = self.rx.as_mut() else {
            return Err(broadcast::error::TryRecvError::Closed);
        };

        rx.try_recv()
    }

    /// Try to receive a typed message without blocking.
    pub fn try_recv(&mut self) -> Option<T> {
        loop {
            match self.try_recv_result() {
                Ok(message) => return Some(message),
                Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                Err(
                    broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed,
                ) => return None,
            }
        }
    }
}

/// Spec for a typed websocket subscription.
///
/// The `topic_key` deduplicates subscriptions while `raw_topic` is the actual
/// transport topic subscribed through the underlying [`WsClient`].
#[derive(Clone)]
pub struct TypedSubscriptionSpec<TopicKey, T> {
    topic_key: TopicKey,
    raw_topic: Topic,
    decoder: Arc<TypedDecoder<T>>,
}

impl<TopicKey, T> TypedSubscriptionSpec<TopicKey, T> {
    /// Create a new typed subscription spec.
    pub fn new(
        topic_key: TopicKey,
        raw_topic: impl Into<Topic>,
        decoder: impl Fn(&WsMessage) -> Option<T> + Send + Sync + 'static,
    ) -> Self {
        Self {
            topic_key,
            raw_topic: raw_topic.into(),
            decoder: Arc::new(decoder),
        }
    }

    /// Get the typed topic key used to deduplicate the raw subscription.
    pub fn topic_key(&self) -> &TopicKey {
        &self.topic_key
    }

    /// Get the raw websocket topic.
    pub fn raw_topic(&self) -> &Topic {
        &self.raw_topic
    }

    /// Decode a websocket message into the typed payload.
    pub fn decode(&self, message: &WsMessage) -> Option<T> {
        (self.decoder)(message)
    }
}

#[derive(Debug)]
struct TypedSubscriptionEntry<T> {
    sender: broadcast::Sender<T>,
    ref_count: usize,
    shutdown: Option<oneshot::Sender<()>>,
}

struct TypedSubscriptionStore<K, TopicKey, T>
where
    K: Eq + Hash,
    TopicKey: Eq + Hash,
{
    subscriptions: scc::HashMap<(K, TopicKey), TypedSubscriptionEntry<T>>,
}

impl<K, TopicKey, T> TypedSubscriptionStore<K, TopicKey, T>
where
    K: Eq + Hash,
    TopicKey: Eq + Hash,
{
    fn new() -> Self {
        Self {
            subscriptions: scc::HashMap::new(),
        }
    }

    /// Insert an entry only if the key is vacant.
    ///
    /// Returns `Err(entry)` with the caller's own entry when another task won
    /// the insertion race; the existing entry is kept untouched so a single
    /// bridge task owns the raw subscription for the key.
    fn insert_if_absent(
        &self,
        key: K,
        topic_key: TopicKey,
        entry: TypedSubscriptionEntry<T>,
    ) -> Result<(), TypedSubscriptionEntry<T>> {
        self.subscriptions
            .insert_sync((key, topic_key), entry)
            .map_err(|(_, entry)| entry)
    }

    fn try_acquire(&self, key: &K, topic_key: &TopicKey) -> Option<broadcast::Receiver<T>>
    where
        K: Clone,
        TopicKey: Clone,
    {
        self.subscriptions
            .update_sync(&(key.clone(), topic_key.clone()), |_, entry| {
                entry.ref_count += 1;
                entry.sender.subscribe()
            })
    }

    fn release(&self, key: &K, topic_key: &TopicKey)
    where
        K: Clone,
        TopicKey: Clone,
    {
        let map_key = (key.clone(), topic_key.clone());
        let mut shutdown: Option<oneshot::Sender<()>> = None;
        let removed = self
            .subscriptions
            .remove_if_sync(&map_key, |entry| {
                entry.ref_count = entry.ref_count.saturating_sub(1);
                if entry.ref_count == 0 {
                    shutdown = entry.shutdown.take();
                    true
                } else {
                    false
                }
            })
            .is_some();
        // `remove_if_sync` only runs the closure when the key exists; if the
        // key was missing there is nothing to shut down.
        let _ = removed;
        if let Some(tx) = shutdown {
            let _ = tx.send(());
        }
    }

    fn remove(&self, key: &K, topic_key: &TopicKey)
    where
        K: Clone,
        TopicKey: Clone,
    {
        if let Some((_, mut entry)) = self
            .subscriptions
            .remove_sync(&(key.clone(), topic_key.clone()))
            && let Some(tx) = entry.shutdown.take()
        {
            let _ = tx.send(());
        }
    }

    fn remove_connection(&self, key: &K) -> Vec<TopicKey>
    where
        K: Clone,
        TopicKey: Clone,
    {
        let mut topic_keys = Vec::new();
        self.subscriptions.iter_sync(|(entry_key, topic_key), _| {
            if entry_key == key {
                topic_keys.push(topic_key.clone());
            }
            true
        });
        let mut topics = Vec::with_capacity(topic_keys.len());
        for topic_key in topic_keys {
            if let Some((_, mut entry)) = self
                .subscriptions
                .remove_sync(&(key.clone(), topic_key.clone()))
            {
                if let Some(tx) = entry.shutdown.take() {
                    let _ = tx.send(());
                }
                topics.push(topic_key);
            }
        }
        topics
    }

    fn clear(&self) -> usize {
        let len = self.subscriptions.len();
        self.subscriptions.clear_sync();
        len
    }

    fn contains(&self, key: &K, topic_key: &TopicKey) -> bool
    where
        K: Clone,
        TopicKey: Clone,
    {
        self.subscriptions
            .contains_sync(&(key.clone(), topic_key.clone()))
    }

    fn keys(&self) -> Vec<K>
    where
        K: Clone,
    {
        let mut keys = Vec::new();
        self.subscriptions.iter_sync(|(key, _), _| {
            if !keys.iter().any(|existing| existing == key) {
                keys.push(key.clone());
            }
            true
        });
        keys
    }

    fn topics_for_key(&self, key: &K) -> Vec<TopicKey>
    where
        K: Clone,
        TopicKey: Clone,
    {
        let mut topics = Vec::new();
        self.subscriptions.iter_sync(|(entry_key, topic_key), _| {
            if entry_key == key {
                topics.push(topic_key.clone());
            }
            true
        });
        topics
    }

    fn len(&self) -> usize {
        self.subscriptions.len()
    }

    fn is_empty(&self) -> bool {
        self.subscriptions.is_empty()
    }
}

struct TypedSubscriptionReleaseHandle<K, TopicKey, T>
where
    K: Eq + Hash,
    TopicKey: Eq + Hash,
{
    store: Arc<TypedSubscriptionStore<K, TopicKey, T>>,
    key: K,
    topic_key: TopicKey,
}

impl<K, TopicKey, T> TypedSubscriptionRelease for TypedSubscriptionReleaseHandle<K, TopicKey, T>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    TopicKey: Eq + Hash + Clone + Send + Sync + 'static,
    T: Clone + Send + 'static,
{
    fn release(&self) {
        self.store.release(&self.key, &self.topic_key);
    }
}

struct TypedBridgeCleanupHandle<K, TopicKey, T>
where
    K: Eq + Hash + Clone,
    TopicKey: Eq + Hash + Clone,
{
    store: Arc<TypedSubscriptionStore<K, TopicKey, T>>,
    key: K,
    topic_key: TopicKey,
}

impl<K, TopicKey, T> Drop for TypedBridgeCleanupHandle<K, TopicKey, T>
where
    K: Eq + Hash + Clone,
    TopicKey: Eq + Hash + Clone,
{
    fn drop(&mut self) {
        self.store.remove(&self.key, &self.topic_key);
    }
}

async fn run_typed_bridge<T>(
    mut raw_guard: SubscriptionGuard,
    typed_tx: broadcast::Sender<T>,
    decoder: Arc<TypedDecoder<T>>,
    mut shutdown_rx: oneshot::Receiver<()>,
) where
    T: Clone + Send + 'static,
{
    loop {
        tokio::select! {
            _ = &mut shutdown_rx => break,
            message = raw_guard.recv_result() => {
                match message {
                    Ok(message) => {
                        if let Some(decoded) = decoder(&message) {
                            let _ = typed_tx.send(decoded);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

/// Typed websocket supervisor keyed by connection key and typed topic key.
///
/// A single raw subscription is maintained for each `(connection key,
/// typed topic)` pair. Incoming websocket messages are decoded once and then
/// fanned out through a typed broadcast channel.
pub struct KeyedTypedWebSocketSupervisor<K, H, TopicKey, T>
where
    K: Eq + Hash,
    H: ProtocolHandler + Clone,
    TopicKey: Eq + Hash,
{
    raw: KeyedWebSocketSupervisor<K, H>,
    subscriptions: Arc<TypedSubscriptionStore<K, TopicKey, T>>,
}

impl<K, H, TopicKey, T> KeyedTypedWebSocketSupervisor<K, H, TopicKey, T>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    H: ProtocolHandler + Clone,
    TopicKey: Eq + Hash + Clone + Send + Sync + 'static,
    T: Clone + Send + 'static,
{
    /// Create an empty typed websocket supervisor.
    #[must_use]
    pub fn new() -> Self {
        Self {
            raw: KeyedWebSocketSupervisor::new(),
            subscriptions: Arc::new(TypedSubscriptionStore::new()),
        }
    }

    /// Connect and store a raw keyed websocket client.
    pub async fn connect<E, C, F>(&self, key: K, connector: C) -> Result<WsClient<H>, E>
    where
        C: FnOnce(K) -> F,
        F: Future<Output = Result<WsClient<H>, E>> + Send,
    {
        self.raw.connect(key, connector).await
    }

    /// Return the existing connected client or create one through the connector.
    pub async fn ensure_connected<E, C, F>(&self, key: K, connector: C) -> Result<WsClient<H>, E>
    where
        C: FnOnce(K) -> F,
        F: Future<Output = Result<WsClient<H>, E>> + Send,
    {
        self.raw.ensure_connected(key, connector).await
    }

    /// Get a cloned raw client for a key.
    pub fn get(&self, key: &K) -> Option<WsClient<H>> {
        self.raw.get(key)
    }

    /// Check whether a keyed client is connected.
    #[must_use]
    pub fn is_connected(&self, key: &K) -> bool {
        self.raw.is_connected(key)
    }

    /// Subscribe to a typed topic.
    ///
    /// Creation is lock-free: network IO runs with no mutual exclusion and
    /// `TypedSubscriptionStore::insert_if_absent` elects a single bridge per
    /// `(connection key, topic key)`. Two concurrent creators may briefly both
    /// open the same raw subscription; the loser drops its `raw_guard` (its
    /// extra subscriber reference is decremented, the shared raw subscription
    /// stays up for the winner) and joins the winner's typed stream. This
    /// avoids a single global creation lock serializing every topic across
    /// `ensure_connected`/`subscribe` awaits.
    pub async fn subscribe<E, C, F>(
        &self,
        connection_key: K,
        spec: TypedSubscriptionSpec<TopicKey, T>,
        connector: C,
    ) -> Result<TypedSubscriptionGuard<T>, E>
    where
        C: FnOnce(K) -> F,
        F: Future<Output = Result<WsClient<H>, E>> + Send,
        E: From<TransportError>,
    {
        let topic_key = spec.topic_key().clone();
        let raw_topic = spec.raw_topic().clone();
        let decoder = Arc::clone(&spec.decoder);

        // Fast path: join an existing shared stream without creating anything.
        if let Some(rx) = self.subscriptions.try_acquire(&connection_key, &topic_key) {
            return Ok(TypedSubscriptionGuard::with_release(
                rx,
                Arc::new(TypedSubscriptionReleaseHandle {
                    store: Arc::clone(&self.subscriptions),
                    key: connection_key,
                    topic_key,
                }),
            ));
        }

        let client = self
            .ensure_connected(connection_key.clone(), connector)
            .await?;

        loop {
            // Re-check after any lost insertion race before subscribing again.
            if let Some(rx) = self.subscriptions.try_acquire(&connection_key, &topic_key) {
                return Ok(TypedSubscriptionGuard::with_release(
                    rx,
                    Arc::new(TypedSubscriptionReleaseHandle {
                        store: Arc::clone(&self.subscriptions),
                        key: connection_key,
                        topic_key,
                    }),
                ));
            }

            let raw_guard = client.subscribe(raw_topic.clone()).await?;
            let (typed_tx, typed_rx) = broadcast::channel(DEFAULT_TYPED_CHANNEL_CAPACITY);
            let (shutdown_tx, shutdown_rx) = oneshot::channel();

            match self.subscriptions.insert_if_absent(
                connection_key.clone(),
                topic_key.clone(),
                TypedSubscriptionEntry {
                    sender: typed_tx.clone(),
                    ref_count: 1,
                    shutdown: Some(shutdown_tx),
                },
            ) {
                Ok(()) => {}
                Err(_loser_entry) => {
                    // Lost the race: keep the winner's bridge. Dropping
                    // `raw_guard` decrements our extra subscriber reference
                    // (the shared raw subscription stays up for the winner),
                    // and `_loser_entry` (with its unused `shutdown_tx`) is
                    // dropped here without signaling anyone.
                    drop(raw_guard);
                    continue;
                }
            }

            let cleanup = TypedBridgeCleanupHandle {
                store: Arc::clone(&self.subscriptions),
                key: connection_key.clone(),
                topic_key: topic_key.clone(),
            };

            tokio::spawn({
                let decoder = Arc::clone(&decoder);
                async move {
                    let _cleanup = cleanup;
                    run_typed_bridge(raw_guard, typed_tx, decoder, shutdown_rx).await;
                }
            });

            return Ok(TypedSubscriptionGuard::with_release(
                typed_rx,
                Arc::new(TypedSubscriptionReleaseHandle {
                    store: Arc::clone(&self.subscriptions),
                    key: connection_key,
                    topic_key,
                }),
            ));
        }
    }

    /// Force-unsubscribe a typed topic for a connection key.
    pub async fn unsubscribe(&self, connection_key: &K, topic_key: &TopicKey)
    where
        K: Clone,
        TopicKey: Clone,
    {
        self.subscriptions.remove(connection_key, topic_key);
    }

    /// Disconnect a connection key and clear its typed subscriptions.
    pub async fn disconnect(&self, connection_key: &K) -> Result<(), TransportError>
    where
        K: Clone,
        TopicKey: Clone,
    {
        self.subscriptions.remove_connection(connection_key);
        self.raw.disconnect(connection_key).await
    }

    /// Disconnect all connections and clear all typed subscriptions.
    pub async fn disconnect_all(&self) -> Vec<(K, TransportError)>
    where
        K: Clone,
        TopicKey: Clone,
    {
        self.subscriptions.clear();
        self.raw.disconnect_all().await
    }

    /// Check whether a typed subscription exists.
    #[must_use]
    pub fn contains(&self, connection_key: &K, topic_key: &TopicKey) -> bool
    where
        K: Clone,
        TopicKey: Clone,
    {
        self.subscriptions.contains(connection_key, topic_key)
    }

    /// Return the connection keys that currently have typed subscriptions.
    #[must_use]
    pub fn keys(&self) -> Vec<K>
    where
        K: Clone,
    {
        self.subscriptions.keys()
    }

    /// Return the typed topic keys registered for a connection key.
    #[must_use]
    pub fn topics_for_key(&self, connection_key: &K) -> Vec<TopicKey>
    where
        K: Clone,
        TopicKey: Clone,
    {
        self.subscriptions.topics_for_key(connection_key)
    }

    /// Number of active typed subscriptions.
    #[must_use]
    pub fn len(&self) -> usize {
        self.subscriptions.len()
    }

    /// Whether there are any active typed subscriptions.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.subscriptions.is_empty()
    }
}

impl<K, H, TopicKey, T> Default for KeyedTypedWebSocketSupervisor<K, H, TopicKey, T>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    H: ProtocolHandler + Clone,
    TopicKey: Eq + Hash + Clone + Send + Sync + 'static,
    T: Clone + Send + 'static,
{
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use super::*;

    #[tokio::test]
    async fn typed_guard_wraps_receiver() {
        let (tx, rx) = broadcast::channel(4);
        let mut guard = TypedSubscriptionGuard::from_receiver(rx);

        tx.send(7_u64).expect("send should succeed");

        assert_eq!(guard.try_recv(), Some(7));
        drop(tx);
        assert_eq!(guard.recv().await, None);
    }

    #[tokio::test]
    async fn typed_guard_recv_result_preserves_lagged_state() {
        let (tx, rx) = broadcast::channel::<u64>(1);
        let mut guard = TypedSubscriptionGuard::from_receiver(rx);

        tx.send(1).expect("first send should succeed");
        tx.send(2).expect("second send should succeed");

        assert!(matches!(
            guard.recv_result().await,
            Err(broadcast::error::RecvError::Lagged(1))
        ));
        assert_eq!(guard.recv_result().await, Ok(2));
    }

    #[tokio::test]
    async fn typed_guard_recv_skips_lagged_messages() {
        let (tx, rx) = broadcast::channel::<u64>(1);
        let mut guard = TypedSubscriptionGuard::from_receiver(rx);

        tx.send(1).expect("first send should succeed");
        tx.send(2).expect("second send should succeed");

        assert_eq!(guard.recv().await, Some(2));
    }

    struct CountingRelease {
        counter: Arc<AtomicUsize>,
    }

    impl TypedSubscriptionRelease for CountingRelease {
        fn release(&self) {
            self.counter.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn typed_guard_release_hook_chains_existing_release() {
        let (_tx, rx) = broadcast::channel::<u64>(4);
        let base_release_count = Arc::new(AtomicUsize::new(0));
        let extra_release_count = Arc::new(AtomicUsize::new(0));

        let guard = TypedSubscriptionGuard::with_release(
            rx,
            Arc::new(CountingRelease {
                counter: Arc::clone(&base_release_count),
            }),
        )
        .with_release_hook({
            let extra_release_count = Arc::clone(&extra_release_count);
            move || {
                extra_release_count.fetch_add(1, Ordering::Relaxed);
            }
        });

        drop(guard);

        assert_eq!(base_release_count.load(Ordering::Relaxed), 1);
        assert_eq!(extra_release_count.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn typed_store_reacquires_existing_entry() {
        let store: TypedSubscriptionStore<String, String, u64> = TypedSubscriptionStore::new();
        let (sender, _receiver) = broadcast::channel(4);

        store
            .insert_if_absent(
                "spot".to_string(),
                "book".to_string(),
                TypedSubscriptionEntry {
                    sender,
                    ref_count: 1,
                    shutdown: None,
                },
            )
            .expect("first insert should win");

        let receiver = store.try_acquire(&"spot".to_string(), &"book".to_string());
        assert!(receiver.is_some());
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn typed_store_insert_if_absent_keeps_winner() {
        let store: TypedSubscriptionStore<String, String, u64> = TypedSubscriptionStore::new();
        let (winner_tx, _winner_rx) = broadcast::channel(4);
        let (loser_tx, _loser_rx) = broadcast::channel(4);

        store
            .insert_if_absent(
                "spot".to_string(),
                "book".to_string(),
                TypedSubscriptionEntry {
                    sender: winner_tx,
                    ref_count: 1,
                    shutdown: None,
                },
            )
            .expect("first insert should win");

        let err = store
            .insert_if_absent(
                "spot".to_string(),
                "book".to_string(),
                TypedSubscriptionEntry {
                    sender: loser_tx,
                    ref_count: 1,
                    shutdown: None,
                },
            )
            .expect_err("second insert should lose the race");
        drop(err);

        // The winner's entry is untouched: exactly one entry remains and it
        // still serves new receivers.
        assert_eq!(store.len(), 1);
        assert!(
            store
                .try_acquire(&"spot".to_string(), &"book".to_string())
                .is_some()
        );
    }

    #[tokio::test]
    async fn typed_store_release_removes_last_entry_and_signals_shutdown() {
        let store: TypedSubscriptionStore<String, String, u64> = TypedSubscriptionStore::new();
        let (sender, _receiver) = broadcast::channel(4);
        let (shutdown_tx, shutdown_rx) = oneshot::channel();

        store
            .insert_if_absent(
                "spot".to_string(),
                "book".to_string(),
                TypedSubscriptionEntry {
                    sender,
                    ref_count: 1,
                    shutdown: Some(shutdown_tx),
                },
            )
            .expect("insert should win");

        store.release(&"spot".to_string(), &"book".to_string());

        assert!(store.is_empty());
        shutdown_rx.await.expect("shutdown signal");
    }

    #[test]
    fn typed_spec_decodes_messages() {
        let spec =
            TypedSubscriptionSpec::new("book".to_string(), "book.BTC", |message: &WsMessage| {
                message.as_text().and_then(|text| text.parse::<u64>().ok())
            });

        assert_eq!(spec.topic_key(), &"book".to_string());
        assert_eq!(spec.raw_topic().as_str(), "book.BTC");
        assert_eq!(spec.decode(&WsMessage::text("7")), Some(7));
    }

    #[derive(Clone)]
    struct TestProtocol;

    impl ProtocolHandler for TestProtocol {
        fn classify_message(&self, _message: &str) -> super::super::types::MessageKind {
            super::super::types::MessageKind::Unknown
        }

        fn extract_request_id(&self, _message: &str) -> Option<super::super::types::RequestId> {
            None
        }

        fn extract_topic(&self, _message: &str) -> Option<super::super::types::Topic> {
            None
        }

        fn build_subscribe(
            &self,
            _topics: &[super::super::types::Topic],
            _request_id: super::super::types::RequestId,
        ) -> super::WsMessage {
            super::WsMessage::text("{}")
        }

        fn build_unsubscribe(
            &self,
            _topics: &[super::super::types::Topic],
            _request_id: super::super::types::RequestId,
        ) -> super::WsMessage {
            super::WsMessage::text("{}")
        }
    }

    #[tokio::test]
    async fn typed_supervisor_disconnect_helpers_are_safe_on_empty_state() {
        let supervisor: KeyedTypedWebSocketSupervisor<String, TestProtocol, String, u64> =
            KeyedTypedWebSocketSupervisor::new();

        assert_eq!(supervisor.keys(), Vec::<String>::new());
        assert_eq!(
            supervisor.topics_for_key(&"spot".to_string()),
            Vec::<String>::new()
        );
        assert!(!supervisor.contains(&"spot".to_string(), &"book".to_string()));
        assert!(supervisor.disconnect(&"spot".to_string()).await.is_ok());
        let errors = supervisor.disconnect_all().await;
        assert!(errors.is_empty());
        assert!(supervisor.is_empty());
    }
}

impl<T> std::fmt::Debug for TypedSubscriptionGuard<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TypedSubscriptionGuard")
            .field("active", &self.rx.is_some())
            .finish_non_exhaustive()
    }
}

impl<TopicKey, T> std::fmt::Debug for TypedSubscriptionSpec<TopicKey, T>
where
    TopicKey: std::fmt::Debug,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TypedSubscriptionSpec")
            .field("topic_key", &self.topic_key)
            .field("raw_topic", &self.raw_topic)
            .finish_non_exhaustive()
    }
}

impl<K, H, TopicKey, T> std::fmt::Debug for KeyedTypedWebSocketSupervisor<K, H, TopicKey, T>
where
    K: Eq + std::hash::Hash,
    H: ProtocolHandler + Clone,
    TopicKey: Eq + std::hash::Hash,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyedTypedWebSocketSupervisor")
            .field("raw", &self.raw)
            .finish_non_exhaustive()
    }
}
