use std::sync::{Arc, Mutex};

use tokio::sync::oneshot;

use crate::backend_result::ExecutionFailure;

/// Why a scheduled execution failed to accept start custody.
#[derive(Debug, thiserror::Error)]
pub(crate) enum StartRefusal {
    #[error("{0}")]
    Execution(#[from] ExecutionFailure),
    #[error("owned prompt task did not settle normally")]
    TaskNotSettled,
}

impl From<StartRefusal> for String {
    fn from(error: StartRefusal) -> Self {
        error.to_string()
    }
}

/// One startup acknowledgement: the admitted input has an execution owner.
/// Every synchronously refusable custody dependency is resolved first, but
/// MCP startup and chain planning come after it, before provider I/O; their
/// failures are recorded as the execution's own.
#[derive(Debug, Clone)]
pub(crate) struct Started(Arc<Mutex<Option<StartSender>>>);
/// The acknowledgement: `Ok(None)` an owned execution, `Ok(Some(reason))` an
/// admitted prompt whose turn was blocked and stays queued, `Err` a refusal.
type StartSender = oneshot::Sender<Result<Option<String>, StartRefusal>>;

impl Started {
    pub(crate) fn channel() -> (
        Self,
        oneshot::Receiver<Result<Option<String>, StartRefusal>>,
    ) {
        let (sender, receiver) = oneshot::channel();
        (Self(Arc::new(Mutex::new(Some(sender)))), receiver)
    }
    pub(crate) fn settle(&self, result: Result<(), StartRefusal>) {
        self.send(result.map(|()| None));
    }
    /// Accept the prompt as queued: its turn was blocked before it began.
    pub(crate) fn settle_queued(&self, reason: String) {
        self.send(Ok(Some(reason)));
    }
    fn send(&self, result: Result<Option<String>, StartRefusal>) {
        let sender = match self.0.lock() {
            Ok(mut held) => held.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        };
        if let Some(sender) = sender {
            let _dropped_http_receiver = sender.send(result);
        }
    }
}
