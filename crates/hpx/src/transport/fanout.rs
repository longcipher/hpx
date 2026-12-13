//! Bounded fan-out channel for WebSocket message bridges.
//!
//! Venue WebSocket adapters bridge raw subscription guards into per-call
//! receiver channels. Feeding those bridges through an unbounded
//! `tokio::sync::mpsc` lets a slow consumer grow memory without bound, so
//! this module provides a shared bounded alternative.
//!
//! # Overflow policy
//!
//! - [`FanoutTx::send`] applies backpressure and never silently drops an item. Use it for
//!   control/system frames (auth, subscribe/unsubscribe acks, connection events) that must not be
//!   lost. It only fails when the receiver is gone.
//! - [`FanoutTx::try_send`] drops the **newest** item when the queue is full and increments the
//!   shared drop counter ([`FanoutRx::dropped`]). Use it for market-data frames where freshness
//!   matters more than completeness and the consumer can detect gaps through the counter and
//!   resync.
//!
//! Market-data-only bridges should document that frames may be dropped and
//! treat a nonzero [`FanoutRx::dropped`] as a resync trigger. Never route
//! control/system frames through [`FanoutTx::try_send`] when losing them
//! would corrupt protocol state.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use tokio::sync::mpsc;

/// Default capacity for venue market-data fan-out bridges.
pub const DEFAULT_FANOUT_CAPACITY: usize = 1024;

/// Shared drop counter for a [`bounded_fanout`] pair.
type DropCount = Arc<AtomicU64>;

/// Producer half of a bounded fan-out channel.
pub struct FanoutTx<T> {
    tx: mpsc::Sender<T>,
    dropped: DropCount,
}

impl<T> Clone for FanoutTx<T> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            dropped: Arc::clone(&self.dropped),
        }
    }
}

impl<T> FanoutTx<T> {
    /// Send an item, waiting for capacity.
    ///
    /// Backpressure path: the item is never silently dropped.
    ///
    /// # Errors
    ///
    /// Returns the item when the receiver has been dropped.
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    pub async fn send(&self, item: T) -> Result<(), T> {
        self.tx
            .send(item)
            .await
            .map_err(|mpsc::error::SendError(item)| item)
    }

    /// Send an item without waiting for capacity.
    ///
    /// When the queue is full the item is dropped and counted (see
    /// [`FanoutRx::dropped`]). Consumers MUST treat a nonzero
    /// [`FanoutRx::dropped`] as a resync trigger: the dropped item leaves a
    /// gap in a stateful stream (order book, positions) that only a fresh
    /// snapshot can repair. Overflow is warned about only on the 1st,
    /// 2nd, 4th, 8th, ... drop so sustained overload cannot flood the logs.
    ///
    /// # Errors
    ///
    /// [`mpsc::error::TrySendError::Full`] means the item was dropped on
    /// overflow (already counted and warned). [`mpsc::error::TrySendError::Closed`]
    /// means the receiver is gone and the bridge should shut down.
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    pub fn try_send(&self, item: T) -> Result<(), mpsc::error::TrySendError<T>> {
        match self.tx.try_send(item) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(item)) => {
                let dropped = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                if dropped == 1 || dropped.is_power_of_two() {
                    tracing::warn!(dropped, "fan-out queue full, dropping market-data frames");
                }
                Err(mpsc::error::TrySendError::Full(item))
            }
            Err(mpsc::error::TrySendError::Closed(item)) => {
                Err(mpsc::error::TrySendError::Closed(item))
            }
        }
    }

    /// Whether the receiver has been dropped.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

/// Consumer half of a bounded fan-out channel.
///
/// [`recv`](Self::recv) mirrors `tokio::sync::mpsc::Receiver::recv`, so it
/// is a drop-in replacement for the unbounded receivers venue adapters used
/// to return.
pub struct FanoutRx<T> {
    rx: mpsc::Receiver<T>,
    dropped: DropCount,
}

impl<T> std::fmt::Debug for FanoutRx<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FanoutRx")
            .field("dropped", &self.dropped())
            .finish_non_exhaustive()
    }
}

impl<T> FanoutRx<T> {
    /// Receive the next item, or `None` once every sender has been dropped.
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    pub async fn recv(&mut self) -> Option<T> {
        self.rx.recv().await
    }

    /// Try to receive an item without blocking, or `None` when the queue is
    /// empty or closed.
    #[must_use]
    pub fn try_recv(&mut self) -> Option<T> {
        self.rx.try_recv().ok()
    }

    /// Number of items dropped by [`FanoutTx::try_send`] on overflow so far.
    ///
    /// Consumers of stateful streams (order books, position mirrors) MUST
    /// treat a nonzero value as a gap and resync their snapshot: every counted
    /// drop is a frame the consumer never saw. Poll this after each batch or
    /// on a timer; do not assume a quiet counter means a complete stream.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Whether every sender has been dropped.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.rx.is_closed()
    }
}

/// Create a bounded fan-out channel with the given capacity.
///
/// `capacity` is clamped to at least 1.
#[must_use]
pub fn bounded_fanout<T: Send + 'static>(capacity: usize) -> (FanoutTx<T>, FanoutRx<T>) {
    let (tx, rx) = mpsc::channel(capacity.max(1));
    let dropped = Arc::new(AtomicU64::new(0));
    (
        FanoutTx {
            tx,
            dropped: Arc::clone(&dropped),
        },
        FanoutRx { rx, dropped },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fanout_send_recv_roundtrip() {
        let (tx, mut rx) = bounded_fanout(4);
        tx.send(7_u64).await.expect("send should succeed");
        assert_eq!(rx.recv().await, Some(7));
    }

    #[tokio::test]
    async fn fanout_try_send_drops_on_full_and_counts() {
        let (tx, mut rx) = bounded_fanout(1);
        tx.try_send(1_u64).expect("first item fits");
        assert!(matches!(
            tx.try_send(2_u64),
            Err(mpsc::error::TrySendError::Full(2))
        ));
        assert_eq!(rx.dropped(), 1);
        assert_eq!(rx.recv().await, Some(1));
    }

    #[tokio::test]
    async fn fanout_send_fails_when_receiver_dropped() {
        let (tx, rx) = bounded_fanout::<u64>(1);
        drop(rx);
        assert_eq!(tx.send(1).await, Err(1));
        assert!(tx.is_closed());
    }

    #[tokio::test]
    async fn fanout_recv_none_after_senders_dropped() {
        let (tx, mut rx) = bounded_fanout::<u64>(1);
        drop(tx);
        assert_eq!(rx.recv().await, None);
        assert!(rx.is_closed());
    }

    #[test]
    fn fanout_try_recv_empty_returns_none() {
        let (_tx, mut rx) = bounded_fanout::<u64>(1);
        assert_eq!(rx.try_recv(), None);
        assert_eq!(rx.dropped(), 0);
    }
}

impl<T> std::fmt::Debug for FanoutTx<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FanoutTx")
            .field("closed", &self.tx.is_closed())
            .finish_non_exhaustive()
    }
}
