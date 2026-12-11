use std::{future::Future, pin::Pin, sync::Arc};

use crate::client::core::rt::Executor;

pub(crate) type BoxSendFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

// Either the user provides an executor for background tasks, or we use `tokio::spawn`.
#[derive(Clone)]
pub(super) struct Exec(Arc<dyn Executor<BoxSendFuture> + Send + Sync>);

// ===== impl Exec =====

impl Exec {
    pub(crate) fn new<E>(inner: E) -> Self
    where
        E: Executor<BoxSendFuture> + Send + Sync + 'static,
    {
        Self(Arc::new(inner))
    }

    pub(super) fn handle(&self) -> Option<tokio::runtime::Handle> {
        self.0.handle()
    }
}

impl<F> Executor<F> for Exec
where
    F: Future<Output = ()> + Send + 'static,
{
    fn execute(&self, fut: F) {
        self.0.execute(Box::pin(fut));
    }

    fn handle(&self) -> Option<tokio::runtime::Handle> {
        self.0.handle()
    }
}
