//! This module represents the shared state of the h3 connection

use std::{
    borrow::Cow,
    sync::{Mutex, OnceLock, atomic::AtomicBool},
    task::Waker,
};

use futures_util::task::AtomicWaker;
use tokio::sync::watch;

use crate::{config::Settings, error::internal_error::ErrorOrigin, qpack};

/// This struct represents the shared state of the h3 connection and the stream structs
pub struct SharedState {
    /// The settings, sent by the peer
    settings: OnceLock<Settings>,
    /// The connection error
    connection_error: OnceLock<ErrorOrigin>,
    /// The connection is closing
    closing: AtomicBool,
    /// Waker for the connection
    waker: AtomicWaker,
    /// Stateful QPACK decoder shared by every response stream.
    pub(crate) qpack_decoder: Mutex<qpack::Decoder>,
    /// Stateful QPACK encoder shared by every request stream.
    pub(crate) qpack_encoder: Mutex<qpack::Encoder>,
    /// QPACK encoder-stream instructions waiting to be written.
    pub(crate) qpack_encoder_out: Mutex<Vec<u8>>,
    /// Monotonic version bumped when the decoder learns new entries.
    qpack_epoch: watch::Sender<u64>,
    /// Receivers wait for a newer QPACK epoch instead of polling.
    pub(crate) qpack_epoch_rx: watch::Receiver<u64>,
    /// Decoder instructions (HeaderAck / InsertCountIncrement) waiting to be
    /// written to the QPACK decoder stream.
    pub(crate) qpack_acks: Mutex<Vec<u8>>,
    /// Poll-based streams waiting for missing QPACK references.
    qpack_wakers: Mutex<Vec<Waker>>,
}

impl std::fmt::Debug for SharedState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedState")
            .field("settings", &self.settings)
            .field("connection_error", &self.connection_error)
            .field("closing", &self.closing)
            .finish_non_exhaustive()
    }
}

impl Default for SharedState {
    fn default() -> Self {
        let (qpack_epoch, qpack_epoch_rx) = watch::channel(0);
        Self {
            settings: OnceLock::new(),
            connection_error: OnceLock::new(),
            closing: AtomicBool::new(false),
            waker: AtomicWaker::new(),
            qpack_decoder: Mutex::new(qpack::Decoder::default()),
            qpack_encoder: Mutex::new(qpack::Encoder::default()),
            qpack_encoder_out: Mutex::new(Vec::new()),
            qpack_epoch,
            qpack_epoch_rx,
            qpack_acks: Mutex::new(Vec::new()),
            qpack_wakers: Mutex::new(Vec::new()),
        }
    }
}

impl SharedState {
    /// Wake every stream blocked on missing QPACK references.
    pub(crate) fn notify_qpack_updated(&self) {
        self.qpack_epoch
            .send_modify(|epoch| *epoch = epoch.wrapping_add(1));
        let mut wakers = self
            .qpack_wakers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for waker in wakers.drain(..) {
            waker.wake();
        }
    }

    /// Register a poll-based stream waiting for QPACK encoder instructions.
    pub(crate) fn register_qpack_waker(&self, waker: &Waker) {
        let mut wakers = self
            .qpack_wakers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !wakers.iter().any(|registered| registered.will_wake(waker)) {
            wakers.push(waker.clone());
        }
    }

    /// Queue decoder instructions (acks / insert-count increments).
    pub(crate) fn push_qpack_acks(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.qpack_acks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .extend_from_slice(bytes);
        self.waker.wake();
    }

    /// Queue encoder instructions (inserts / table-size updates).
    pub(crate) fn push_qpack_encoder_out(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.qpack_encoder_out
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .extend_from_slice(bytes);
        self.waker.wake();
    }
}

impl ConnectionState for SharedState {
    fn shared_state(&self) -> &SharedState {
        self
    }
}

/// This trait can be implemented for all types which have a shared state
pub trait ConnectionState {
    /// Get the shared state
    fn shared_state(&self) -> &SharedState;
    /// Get the connection error if the connection is in error state because of another task
    ///
    /// Return the error as an Err variant if it is set in order to allow using ? in the calling function
    fn get_conn_error(&self) -> Option<ErrorOrigin> {
        self.shared_state().connection_error.get().cloned()
    }

    /// tries to set the connection error
    fn set_conn_error(&self, error: ErrorOrigin) -> ErrorOrigin {
        let err = self
            .shared_state()
            .connection_error
            .get_or_init(move || error);
        err.clone()
    }

    /// set the connection error and wake the connection
    fn set_conn_error_and_wake<T: Into<ErrorOrigin>>(&self, error: T) -> ErrorOrigin {
        let err = self.set_conn_error(error.into());
        self.waker().wake();
        // Release streams parked on missing QPACK references: they retry the
        // decode, observe the stored connection error, and fail instead of
        // waiting for an encoder update that can never arrive.
        self.shared_state().notify_qpack_updated();
        err
    }

    /// Get the settings
    fn settings(&self) -> Cow<'_, Settings> {
        //= https://www.rfc-editor.org/rfc/rfc9114#section-7.2.4.2
        //# Each endpoint SHOULD use
        //# these initial values to send messages before the peer's SETTINGS
        //# frame has arrived, as packets carrying the settings can be lost or
        //# delayed.
        self.shared_state()
            .settings
            .get()
            .map(Cow::Borrowed)
            .unwrap_or_default()
    }
    /// Set the connection to closing
    fn set_closing(&self) {
        self.shared_state()
            .closing
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
    /// Check if the connection is closing
    fn is_closing(&self) -> bool {
        self.shared_state()
            .closing
            .load(std::sync::atomic::Ordering::Relaxed)
    }
    /// Set the settings
    fn set_settings(&self, settings: Settings) {
        // The peer's SETTINGS advertise how much dynamic-table capacity our
        // request encoder may use.
        {
            let state = self.shared_state();
            let mut encoder = state
                .qpack_encoder
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = encoder.set_max_size(
                usize::try_from(settings.qpack_max_table_capacity).unwrap_or(usize::MAX),
            );
            let _ = encoder.set_max_blocked(
                usize::try_from(settings.qpack_blocked_streams).unwrap_or(usize::MAX),
            );
        }
        let _ = self.shared_state().settings.set(settings);
    }

    /// Returns the waker for the connection
    fn waker(&self) -> &AtomicWaker {
        &self.shared_state().waker
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        task::Waker,
    };

    use super::*;
    use crate::error::{Code, internal_error::InternalConnectionError};

    #[derive(Default)]
    struct WakeFlag(AtomicBool);

    impl std::task::Wake for WakeFlag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn connection_error() -> InternalConnectionError {
        InternalConnectionError::new(Code::H3_INTERNAL_ERROR, "boom".to_string())
    }

    #[tokio::test]
    async fn connection_error_wakes_qpack_waiters() {
        let state = Arc::new(SharedState::default());
        let flag = Arc::new(WakeFlag::default());
        state.register_qpack_waker(&Waker::from(Arc::clone(&flag)));
        let mut epoch = state.qpack_epoch_rx.clone();

        state.set_conn_error_and_wake(connection_error());

        assert!(state.get_conn_error().is_some());
        assert!(
            flag.0.load(Ordering::SeqCst),
            "registered poll waiter must be woken"
        );
        epoch
            .changed()
            .await
            .expect("epoch waiter must wake, and the sender must stay open");
    }

    #[tokio::test]
    async fn connection_error_releases_an_awaited_epoch_loop() {
        let state = Arc::new(SharedState::default());
        let mut epoch = state.qpack_epoch_rx.clone();
        let waiter = {
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                loop {
                    if state.get_conn_error().is_some() {
                        return true;
                    }
                    if epoch.changed().await.is_err() {
                        return false;
                    }
                }
            })
        };
        tokio::task::yield_now().await;
        state.set_conn_error_and_wake(connection_error());
        assert!(waiter.await.expect("waiter task"));
    }
}
