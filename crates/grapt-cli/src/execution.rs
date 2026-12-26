//! The synchronous part of command dispatch must not depend on Tokio.
//! Only asynchronous work is boxed, and only the process entrypoint needs
//! to distinguish it from an immediately available result.

use std::future::Future;
use std::pin::Pin;

/// Command dispatch can finish entirely on the calling thread. Keep this
/// distinction through host cleanup so a synchronous exit needs no runtime.
pub(crate) enum Execution<'a, T> {
    Ready(T),
    Async(Pin<Box<dyn Future<Output = T> + Send + 'a>>),
}

impl<'a, T: Send + 'a> Execution<'a, T> {
    pub(crate) fn deferred(work: impl Future<Output = T> + Send + 'a) -> Self {
        Self::Async(Box::pin(work))
    }

    pub(crate) async fn resolve(self) -> T {
        match self {
            Self::Ready(value) => value,
            Self::Async(work) => work.await,
        }
    }

    pub(crate) fn then<U: Send + 'a>(
        self,
        next: impl FnOnce(T) -> Execution<'a, U> + Send + 'a,
    ) -> Execution<'a, U> {
        match self {
            Self::Ready(value) => next(value),
            Self::Async(work) => {
                Execution::deferred(async move { next(work.await).resolve().await })
            }
        }
    }
}
