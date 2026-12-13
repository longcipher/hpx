use std::hash::Hash;

use scc::HashMap as SccHashMap;

use super::{ProtocolHandler, WsClient};

/// Reusable keyed connection store for multi-endpoint WebSocket managers.
///
/// Exchange-specific managers keep their own token/auth/bootstrap logic and use
/// this type to own the shared `key -> WsClient` lifecycle operations.
pub struct KeyedConnectionManager<K, H>
where
    K: Eq + Hash,
    H: ProtocolHandler + Clone,
{
    connections: SccHashMap<K, WsClient<H>>,
}

impl<K, H> KeyedConnectionManager<K, H>
where
    K: Eq + Hash,
    H: ProtocolHandler + Clone,
{
    /// Create an empty keyed connection manager.
    #[must_use]
    pub fn new() -> Self {
        Self {
            connections: SccHashMap::new(),
        }
    }

    /// Insert or replace a keyed client.
    ///
    /// If a client already exists for `key`, the previous client is closed
    /// after being replaced: `WsClient` keeps an infinite-retry connection
    /// driver alive after `drop()` (see [`WsClient::close`]), so a silent
    /// `insert_sync` replacement would leak that task and its socket.
    pub async fn insert(&self, key: K, client: WsClient<H>) {
        if let Some(old) = self.connections.upsert_sync(key, client) {
            // Best-effort teardown of the replaced client: it is already
            // unreachable through this store, and a failed close must not
            // affect the new one.
            if let Err(error) = old.close().await {
                tracing::warn!(%error, "failed to close replaced websocket client");
            }
        }
    }

    /// Remove a keyed client.
    pub fn remove(&self, key: &K) -> Option<WsClient<H>> {
        self.connections.remove_sync(key).map(|(_, client)| client)
    }

    /// Check whether a key exists in the store.
    #[must_use]
    pub fn contains(&self, key: &K) -> bool {
        self.connections.contains_sync(key)
    }

    /// Get a cloned client for a key.
    pub fn get(&self, key: &K) -> Option<WsClient<H>> {
        let mut result = None;
        self.connections.read_sync(key, |_, client| {
            result = Some(WsClient::clone(client));
        });
        result
    }

    /// Check whether a keyed client exists and is alive.
    #[must_use]
    pub fn is_connected(&self, key: &K) -> bool {
        self.connections
            .read_sync(key, |_, client| client.is_connected())
            .unwrap_or(false)
    }

    /// Collect all active keys.
    #[must_use]
    pub fn keys(&self) -> Vec<K>
    where
        K: Clone,
    {
        let mut keys = Vec::new();
        self.connections.iter_sync(|key, _| {
            keys.push(key.clone());
            true
        });
        keys
    }

    /// Number of tracked connections.
    #[must_use]
    pub fn len(&self) -> usize {
        self.connections.len()
    }

    /// Whether the store is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<K, H> Default for KeyedConnectionManager<K, H>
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
    use super::*;
    use crate::transport::ws::{MessageKind, RequestId, Topic, WsMessage};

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

    #[test]
    fn keyed_connection_manager_starts_empty() {
        let manager = KeyedConnectionManager::<String, TestHandler>::new();
        assert!(manager.is_empty());
        assert_eq!(manager.len(), 0);
        assert!(!manager.contains(&"spot".to_string()));
    }
}

impl<K, H> std::fmt::Debug for KeyedConnectionManager<K, H>
where
    K: Eq + std::hash::Hash,
    H: ProtocolHandler + Clone,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyedConnectionManager")
            .field("connections", &self.connections.len())
            .finish_non_exhaustive()
    }
}
