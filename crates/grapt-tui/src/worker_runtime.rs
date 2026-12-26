//! Tokio access for the synchronous interface's dedicated worker threads.
//! Keep the render and protocol threads outside Tokio: local connections
//! deliberately refuse blocking exchanges inside a runtime.

use std::future::Future;
use tokio::runtime::{Builder, Handle, Runtime};

pub(crate) enum WorkerRuntime {
    Shared(Handle),
    Standalone(Runtime),
}

impl WorkerRuntime {
    /// Called only inside the worker thread. A current-thread handle cannot
    /// drive I/O by itself, so standalone workers keep their original driver.
    pub(crate) fn new(shared: Option<Handle>) -> std::io::Result<Self> {
        match shared {
            Some(handle) => Ok(Self::Shared(handle)),
            None => Builder::new_current_thread()
                .enable_all()
                .build()
                .map(Self::Standalone),
        }
    }

    pub(crate) fn block_on<F: Future>(&self, work: F) -> F::Output {
        match self {
            Self::Shared(handle) => handle.block_on(work),
            Self::Standalone(runtime) => runtime.block_on(work),
        }
    }
}

/// A synchronous owner for a cancellable worker. Drop on the UI or
/// protocol thread, after releasing anything the worker might be sending to.
#[derive(Debug)]
pub(crate) struct Worker {
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Worker {
    pub(crate) fn spawn(
        name: &str,
        work: impl FnOnce(tokio::sync::oneshot::Receiver<()>) + Send + 'static,
    ) -> std::io::Result<Self> {
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let thread = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || work(stopped))?;
        Ok(Self {
            stop: Some(stop),
            thread: Some(thread),
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
