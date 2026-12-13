//! Lock-free pending request management using `scc::HashMap`.
//!
//! This store tracks outgoing requests awaiting responses, with automatic
//! timeout cleanup and capacity management.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::sync::oneshot;

use super::{config::WsConfig, types::RequestId};
use crate::transport::error::{TransportError, TransportResult};

/// Alias for pending response sender extracted during cleanup.
type ResponseSender = oneshot::Sender<TransportResult<String>>;

/// A pending request awaiting a response.
#[derive(Debug)]
pub(crate) struct PendingRequest {
    /// Channel to send the response.
    pub(crate) response_tx: oneshot::Sender<TransportResult<String>>,
    /// When this request was created.
    pub(crate) created_at: Instant,
    /// Timeout for this specific request (overrides default).
    pub(crate) timeout: Duration,
}

/// Lock-free store for pending requests.
///
/// Uses `scc::HashMap` for wait-free reads and lock-free writes,
/// providing excellent performance under high concurrency.
#[derive(Debug)]
pub struct PendingRequestStore {
    requests: scc::HashMap<RequestId, PendingRequest>,
    config: Arc<WsConfig>,
    count: AtomicUsize,
}

impl PendingRequestStore {
    /// Create a new pending request store.
    pub fn new(config: Arc<WsConfig>) -> Self {
        Self {
            requests: scc::HashMap::new(),
            config,
            count: AtomicUsize::new(0),
        }
    }

    /// Add a new pending request.
    ///
    /// Returns a receiver that will receive the response when it arrives.
    /// Returns `None` if capacity is exceeded.
    pub fn add(
        &self,
        id: RequestId,
        timeout: Option<Duration>,
    ) -> Option<oneshot::Receiver<TransportResult<String>>> {
        if !self.reserve_slot() {
            return None;
        }

        let (tx, rx) = oneshot::channel();
        let timeout = timeout.unwrap_or(self.config.request_timeout);

        let pending = PendingRequest {
            response_tx: tx,
            created_at: Instant::now(),
            timeout,
        };

        // Insert returns Err if key already exists
        if self.requests.insert_sync(id, pending).is_err() {
            self.count.fetch_sub(1, Ordering::AcqRel);
            return None;
        }

        Some(rx)
    }

    /// Resolve a pending request with a response.
    ///
    /// Returns `true` if the request was found and resolved, `false` otherwise.
    pub fn resolve(&self, id: &RequestId, response: TransportResult<String>) -> bool {
        if let Some((_, pending)) = self.requests.remove_sync(id) {
            self.count.fetch_sub(1, Ordering::AcqRel);
            // WS request→response round-trip probe: distinguishes WS latency
            // from REST latency when diagnosing venue-side delay.
            let latency_ms = pending.created_at.elapsed().as_millis() as u64;
            tracing::debug!(
                target: "ws_latency",
                id = %id,
                latency_ms,
                "WS_LATENCY | {id} | round-trip: {latency_ms}ms"
            );
            // Send the response; ignore error (receiver may have dropped)
            let _ = pending.response_tx.send(response);
            return true;
        }
        false
    }

    /// Remove a pending request without notifying the receiver.
    ///
    /// Returns `true` if the request was present, `false` otherwise.
    pub fn remove(&self, id: &RequestId) -> bool {
        if self.requests.remove_sync(id).is_some() {
            self.count.fetch_sub(1, Ordering::AcqRel);
            return true;
        }
        false
    }

    /// Clean up stale (timed out) requests without notification.
    ///
    /// Use this for periodic cleanup during normal operation.
    pub fn cleanup_stale(&self) {
        let now = Instant::now();
        let removed = AtomicUsize::new(0);
        self.requests.retain_sync(|_, pending| {
            let keep = now.duration_since(pending.created_at) < pending.timeout;
            if !keep {
                removed.fetch_add(1, Ordering::Relaxed);
            }
            keep
        });
        let removed = removed.load(Ordering::Relaxed);
        if removed > 0 {
            self.count.fetch_sub(removed, Ordering::AcqRel);
        }
    }

    /// Clean up stale requests and notify them of timeout.
    ///
    /// This sends timeout errors to all expired requests using a single pass
    /// through the map, removing expired entries and collecting their senders.
    pub fn cleanup_stale_with_notify(&self) {
        let now = Instant::now();
        let mut expired_senders: Vec<(ResponseSender, Duration, RequestId)> = Vec::new();

        self.requests.retain_sync(|id, pending| {
            if now.duration_since(pending.created_at) >= pending.timeout {
                let tx = std::mem::replace(&mut pending.response_tx, oneshot::channel().0);
                expired_senders.push((tx, pending.timeout, id.clone()));
                false // remove this entry
            } else {
                true // keep
            }
        });

        let removed = expired_senders.len();
        if removed > 0 {
            self.count.fetch_sub(removed, Ordering::AcqRel);
        }

        // Send timeout errors outside the lock (senders collected above).
        for (tx, timeout_dur, id) in expired_senders {
            let _ = tx.send(Err(TransportError::request_timeout(
                timeout_dur,
                id.to_string(),
            )));
        }
    }

    /// Check if there's capacity for more requests.
    pub fn has_capacity(&self) -> bool {
        self.count.load(Ordering::Acquire) < self.config.max_pending_requests
    }

    /// Get the current number of pending requests.
    pub fn len(&self) -> usize {
        self.count.load(Ordering::Acquire)
    }

    /// Check if the store is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Clear all pending requests.
    ///
    /// This should be called on connection close to notify all waiters.
    pub fn clear_with_error(&self, error_message: &str) {
        let mut senders: Vec<ResponseSender> = Vec::new();

        self.requests.retain_sync(|_, pending| {
            let tx = std::mem::replace(&mut pending.response_tx, oneshot::channel().0);
            senders.push(tx);
            false // remove all entries
        });

        let removed = senders.len();
        if removed > 0 {
            self.count.fetch_sub(removed, Ordering::AcqRel);
        }

        let error_message = error_message.to_string();
        for tx in senders {
            let _ = tx.send(Err(TransportError::connection_closed(Some(
                error_message.clone(),
            ))));
        }
    }

    /// Clear all pending requests without notification.
    pub fn clear(&self) {
        let mut removed = 0usize;
        self.requests.retain_sync(|_, _| {
            removed += 1;
            false
        });
        if removed > 0 {
            self.count.fetch_sub(removed, Ordering::AcqRel);
        }
    }

    fn reserve_slot(&self) -> bool {
        let max = self.config.max_pending_requests;
        self.count
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                if current >= max {
                    None
                } else {
                    Some(current + 1)
                }
            })
            .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> Arc<WsConfig> {
        Arc::new(WsConfig::new("wss://test.com").max_pending_requests(10))
    }

    #[test]
    fn test_add_and_resolve() {
        let store = PendingRequestStore::new(test_config());
        let id = RequestId::new();

        let rx = store.add(id.clone(), None);
        assert!(rx.is_some());
        assert_eq!(store.len(), 1);

        let resolved = store.resolve(&id, Ok("response".to_string()));
        assert!(resolved);
        assert_eq!(store.len(), 0);
    }

    #[test]
    fn test_capacity_limit() {
        let store = PendingRequestStore::new(test_config());

        // Fill to capacity
        for _ in 0..10 {
            let rx = store.add(RequestId::new(), None);
            assert!(rx.is_some());
        }

        // Should fail at capacity
        let rx = store.add(RequestId::new(), None);
        assert!(rx.is_none());
        assert!(!store.has_capacity());
    }

    #[test]
    fn test_resolve_nonexistent() {
        let store = PendingRequestStore::new(test_config());
        let id = RequestId::new();

        let resolved = store.resolve(&id, Ok("response".to_string()));
        assert!(!resolved);
    }

    #[test]
    fn test_cleanup_stale() {
        let config =
            Arc::new(WsConfig::new("wss://test.com").request_timeout(Duration::from_millis(1)));
        let store = PendingRequestStore::new(config);

        let _rx = store.add(RequestId::new(), None);
        assert_eq!(store.len(), 1);

        // Wait for timeout
        std::thread::sleep(Duration::from_millis(10));
        store.cleanup_stale();

        assert_eq!(store.len(), 0);
    }
}
