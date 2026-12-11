//! Tokio IO integration for core.
use std::{
    future::Future,
    pin::Pin,
    sync::OnceLock,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use pin_project_lite::pin_project;

use super::{Executor, Sleep, Timer};

// The executor captures one runtime `Handle` when the client is built. Every
// connection task and every connection-establishment future is bound to that
// same handle, so a client created on runtime A and reused from runtime B
// keeps all of its I/O drivers driven by the process-wide fallback runtime.
//
// The default `TokioExecutor` uses that shared runtime for every client, which
// is what makes one connection pool reusable across caller runtimes. Callers
// that want the client tied to their own runtime lifecycle inject a handle
// with `ClientBuilder::runtime_handle`.
static FALLBACK_RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

#[expect(
    clippy::expect_used,
    reason = "tokio runtime build failure is unrecoverable"
)]
fn fallback_runtime() -> tokio::runtime::Handle {
    FALLBACK_RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_name("hpx-fallback")
                .worker_threads(4)
                .build()
                .expect("failed to build the hpx fallback runtime")
        })
        .handle()
        .clone()
}

/// Runs `fut` on `handle`, or awaits it directly when already running there.
///
/// A spawned task is aborted when this future is dropped, so an outer
/// `tokio::time::timeout` cancels the connection attempt instead of leaving a
/// detached task behind.
pub(crate) async fn run_on<F, T>(
    handle: tokio::runtime::Handle,
    fut: F,
) -> Result<T, tokio::task::JoinError>
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    match tokio::runtime::Handle::try_current() {
        Ok(current) if current.id() == handle.id() => Ok(fut.await),
        _ => AbortOnDrop(handle.spawn(fut)).await,
    }
}

/// Aborts the wrapped task when the future is dropped.
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Future for AbortOnDrop<T> {
    type Output = Result<T, tokio::task::JoinError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0).poll(cx)
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Future executor that utilises the runtime captured at construction.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub(crate) struct TokioExecutor {
    handle: tokio::runtime::Handle,
}

/// A Timer that uses the tokio runtime.
#[non_exhaustive]
#[derive(Default, Clone, Debug)]
pub(crate) struct TokioTimer;

// Use TokioSleep to get tokio::time::Sleep to implement Unpin.
// see https://docs.rs/tokio/latest/tokio/time/struct.Sleep.html
pin_project! {
    #[derive(Debug)]
    struct TokioSleep {
        #[pin]
        inner: tokio::time::Sleep,
    }
}

// ===== impl TokioExecutor =====

impl<Fut> Executor<Fut> for TokioExecutor
where
    Fut: Future + Send + 'static,
    Fut::Output: Send + 'static,
{
    fn execute(&self, fut: Fut) {
        self.handle.spawn(fut);
    }

    fn handle(&self) -> Option<tokio::runtime::Handle> {
        Some(self.handle.clone())
    }
}

impl TokioExecutor {
    /// Create an executor bound to the shared process-wide runtime.
    ///
    /// Use [`Self::from_handle`] (or `ClientBuilder::runtime_handle`) to bind
    /// the client to an explicit runtime instead.
    pub(crate) fn new() -> Self {
        Self::from_handle(fallback_runtime())
    }

    /// Create an executor bound to an explicit runtime handle.
    pub(crate) fn from_handle(handle: tokio::runtime::Handle) -> Self {
        Self { handle }
    }

    #[cfg(test)]
    pub(crate) fn handle(&self) -> Option<tokio::runtime::Handle> {
        Some(self.handle.clone())
    }
}

impl Default for TokioExecutor {
    fn default() -> Self {
        Self::new()
    }
}

// ==== impl TokioTimer =====

impl Timer for TokioTimer {
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Sleep>> {
        Box::pin(TokioSleep {
            inner: tokio::time::sleep(duration),
        })
    }

    fn sleep_until(&self, deadline: Instant) -> Pin<Box<dyn Sleep>> {
        Box::pin(TokioSleep {
            inner: tokio::time::sleep_until(deadline.into()),
        })
    }

    fn now(&self) -> Instant {
        tokio::time::Instant::now().into()
    }

    fn reset(&self, sleep: &mut Pin<Box<dyn Sleep>>, new_deadline: Instant) {
        if let Some(sleep) = sleep.as_mut().downcast_mut_pin::<TokioSleep>() {
            sleep.reset(new_deadline);
        }
    }
}

impl TokioTimer {
    /// Create a new TokioTimer
    pub(crate) const fn new() -> Self {
        Self {}
    }
}

impl Future for TokioSleep {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.project().inner.poll(cx)
    }
}

impl Sleep for TokioSleep {}

impl TokioSleep {
    fn reset(self: Pin<&mut Self>, deadline: Instant) {
        self.project().inner.as_mut().reset(deadline.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn new_uses_the_shared_runtime() {
        let executor = TokioExecutor::new();
        let handle = executor.handle().expect("tokio executor has a handle");
        assert_ne!(
            handle.id(),
            tokio::runtime::Handle::current().id(),
            "the default executor must not bind to the caller's runtime"
        );
    }

    #[tokio::test]
    async fn explicit_handle_is_preserved() {
        let handle = tokio::runtime::Handle::current();
        let executor = TokioExecutor::from_handle(handle.clone());
        assert_eq!(
            executor.handle().expect("handle").id(),
            handle.id(),
            "explicit runtime handle must not be replaced"
        );
    }
}
