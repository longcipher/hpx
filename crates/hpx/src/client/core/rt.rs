//! Runtime components
//!
//! The traits and types within this module are used to allow plugging in
//! runtime types. These include:
//!
//! - Executors
//! - Timers
//! - IO transports

pub(crate) mod bounds;
mod timer;
mod tokio;

pub(crate) use self::{
    timer::{ArcTimer, Sleep, Time, Timer},
    tokio::{TokioExecutor, TokioTimer, run_on},
};

/// An executor of futures.
///
/// This trait allows abstract over async runtimes. Implement this trait for your own type.
pub trait Executor<Fut> {
    /// Place the future into the executor to be run.
    fn execute(&self, fut: Fut);

    /// Runtime handle this executor is bound to, when it has one.
    ///
    /// Connection establishment uses this handle so a connection's I/O driver
    /// and its connection tasks live on the same runtime.
    fn handle(&self) -> Option<::tokio::runtime::Handle> {
        None
    }
}
