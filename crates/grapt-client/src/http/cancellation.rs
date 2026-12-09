//! Cancels a dedicated blocking event reader, waking it on every platform.
use super::*;
use std::sync::{Condvar, Mutex, PoisonError};

/// The cancelled state of one installed stream, and a wait that ends on it.
///
/// Each installed stream gets a fresh signal, so cancelling a retired stream
/// never ends its successor.
#[derive(Debug, Default)]
pub(super) struct CancelSignal(Arc<(Mutex<bool>, Condvar)>);

impl CancelSignal {
    fn share(&self) -> Self {
        Self(Arc::clone(&self.0))
    }

    pub(super) fn cancel(&self) {
        let (cancelled, woken) = &*self.0;
        *cancelled.lock().unwrap_or_else(PoisonError::into_inner) = true;
        woken.notify_all();
    }

    pub(super) fn is_cancelled(&self) -> bool {
        *self.0 .0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait up to `interval`, returning at once when the stream is cancelled.
    pub(super) fn wait(&self, interval: Duration) {
        let (cancelled, woken) = &*self.0;
        let guard = cancelled.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = woken
            .wait_timeout_while(guard, interval, |cancelled| !*cancelled)
            .unwrap_or_else(PoisonError::into_inner);
    }
}

/// Ends the subscription it was taken from when dropped.
///
/// The signal is raised before the shutdown, so a reader the shutdown cannot
/// wake still observes the cancellation without waiting out its idle interval.
#[derive(Debug)]
pub struct StreamCancellation(TcpStream, CancelSignal);

impl Drop for StreamCancellation {
    fn drop(&mut self) {
        self.1.cancel();
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }
}

impl HttpConnection {
    /// Dropping this handle interrupts `wait_frame`, including during teardown.
    /// The caller must keep it alive for the lifetime of the subscription.
    pub fn stream_cancellation(&self) -> Result<Option<StreamCancellation>, TransportError> {
        self.stream
            .as_ref()
            .map(|stream| {
                stream
                    .try_clone()
                    .map(|clone| StreamCancellation(clone, self.stream_cancelled.share()))
                    .map_err(|error| TransportError::from_io("clone subscription", error))
            })
            .transpose()
    }
}
