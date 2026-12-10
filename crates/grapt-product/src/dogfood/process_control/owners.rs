//! Bounded session ownership for one-shot shell and configured-command cleanup.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use grapt_runtime::ToolCancellation;
use grapt_types::{InterruptionSource, SessionId, ToolCallId};
use tokio::sync::{oneshot, watch};

use super::control::{lock, CleanupResult, ShellCleanup, ShellCleanupError, ShellControl};
use tokio::task::JoinHandle;

pub(in crate::dogfood) const GLOBAL_RESOURCES: usize = 64;
pub(in crate::dogfood) const SESSION_RESOURCES: usize = 8;

// Reap/census (4s), sandbox settlement (4s), output drain (2s), scheduling slack.
const SHELL_STOP_BOUND: Duration = Duration::from_secs(12);
type Key = (SessionId, OwnerId);

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct HelperOwnerId(u64);

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum OwnerId {
    Tool(ToolCallId),
    Helper(HelperOwnerId),
}

#[derive(Default)]
struct Registered {
    entries: BTreeMap<Key, Arc<Owner>>,
    next_helper: u64,
}

#[derive(Default)]
pub(in crate::dogfood) struct ShellOwners {
    registered: Mutex<Registered>,
}

impl std::fmt::Debug for ShellOwners {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShellOwners")
            .field("registered", &lock(&self.registered).entries.len())
            .finish()
    }
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum ShellRunError<E> {
    #[error(
        "command resource limit reached; stop an existing command before retrying; no command ran"
    )]
    ResourceLimit,
    #[error("command helper identity space exhausted; no command ran")]
    HelperIdentityExhausted,
    #[error("command call already has an execution owner; no command ran")]
    DuplicateOwner,
    #[error("command cancelled before launch; no command ran")]
    CancelledBeforeLaunch,
    #[error("command owner ended without a result; cleanup is unconfirmed")]
    NoResult(#[source] oneshot::error::RecvError),
    #[error("{0}")]
    Work(#[source] E),
    #[error("command cleanup unconfirmed: {0}")]
    Cleanup(#[source] Arc<ShellCleanupError>),
    #[error("{work}; command cleanup unconfirmed: {cleanup}")]
    WorkAndCleanup {
        work: E,
        #[source]
        cleanup: Arc<ShellCleanupError>,
    },
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum OwnerFailure {
    #[error("command owner ended without a cleanup receipt; cleanup is unconfirmed")]
    NoReceipt(#[source] watch::error::RecvError),
    #[error("command cleanup did not settle within the stop bound")]
    SettlementTimeout(#[source] tokio::time::error::Elapsed),
    #[error("command cleanup owner did not finish within the stop bound")]
    JoinTimeout(#[source] tokio::time::error::Elapsed),
    #[error("command cleanup owner failed: {0}")]
    Join(#[source] tokio::task::JoinError),
    #[error("{0}")]
    Cleanup(#[source] Arc<ShellCleanupError>),
}

#[derive(Debug, thiserror::Error)]
#[error("one-shot command cleanup incomplete: {first}{}", additional_failures(.rest))]
pub(in crate::dogfood) struct ShellStopError {
    #[source]
    first: OwnerFailure,
    rest: Vec<OwnerFailure>,
}

fn additional_failures(rest: &[OwnerFailure]) -> String {
    use std::fmt::Write;
    let mut message = String::new();
    for failure in rest {
        let _ = write!(message, "; {failure}");
    }
    message
}

struct Owner {
    cancel: watch::Sender<Option<InterruptionSource>>,
    completion: watch::Receiver<Option<CleanupResult>>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl Owner {
    fn cancel(&self, source: InterruptionSource) {
        self.cancel.send_if_modified(|current| {
            if current.is_some() {
                return false;
            }
            *current = Some(source);
            true
        });
    }

    fn evictable(&self) -> bool {
        matches!(&*self.completion.borrow(), Some(Ok(())))
            && lock(&self.task)
                .as_ref()
                .is_some_and(JoinHandle::is_finished)
    }

    async fn join(&self, deadline: tokio::time::Instant) -> Result<(), OwnerFailure> {
        let mut completion = self.completion.clone();
        let cleanup = tokio::time::timeout_at(deadline, async {
            loop {
                if let Some(result) = completion.borrow().clone() {
                    return result.map_err(OwnerFailure::Cleanup);
                }
                completion
                    .changed()
                    .await
                    .map_err(OwnerFailure::NoReceipt)?;
            }
        })
        .await
        .map_err(OwnerFailure::SettlementTimeout)?;
        // Retain the handle across cancellable awaits, including concurrent stops.
        let task = loop {
            {
                let mut task = lock(&self.task);
                if task.as_ref().is_none_or(JoinHandle::is_finished) {
                    break task.take();
                }
            }
            tokio::time::timeout_at(deadline, tokio::time::sleep(Duration::from_millis(10)))
                .await
                .map_err(OwnerFailure::JoinTimeout)?;
        };
        if let Some(task) = task {
            task.await.map_err(OwnerFailure::Join)?;
        }
        cleanup
    }
}

/// Dropping only the caller cancels; the registered owner is never aborted.
struct Caller(Arc<Owner>);

impl Drop for Caller {
    fn drop(&mut self) {
        self.0.cancel(InterruptionSource::User);
    }
}

impl ShellOwners {
    pub(in crate::dogfood) fn cancel_session(&self, session: &SessionId) {
        for ((owner_session, _), owner) in &lock(&self.registered).entries {
            if owner_session == session {
                owner.cancel(InterruptionSource::ManagedShutdown);
            }
        }
    }

    pub(in crate::dogfood) async fn stop(&self, session: &SessionId) -> Result<(), ShellStopError> {
        let owners: Vec<_> = lock(&self.registered)
            .entries
            .iter()
            .filter(|((owner_session, _), _)| owner_session == session)
            .map(|(_, owner)| Arc::clone(owner))
            .collect();
        for owner in &owners {
            owner.cancel(InterruptionSource::ManagedShutdown);
        }
        let deadline = tokio::time::Instant::now() + SHELL_STOP_BOUND;
        let mut failures = Vec::new();
        for owner in owners {
            match owner.join(deadline).await {
                Ok(()) => {
                    lock(&self.registered)
                        .entries
                        .retain(|_, current| !Arc::ptr_eq(current, &owner));
                }
                Err(reason) => failures.push(reason),
            }
        }
        let mut failures = failures.into_iter();
        if let Some(first) = failures.next() {
            return Err(ShellStopError {
                first,
                rest: failures.collect(),
            });
        }
        Ok(())
    }

    pub(in crate::dogfood) async fn run_helper_owned<T, E, F, Fut>(
        &self,
        session: SessionId,
        work: F,
    ) -> Result<T, ShellRunError<E>>
    where
        T: Send + 'static,
        F: FnOnce(ShellControl) -> Fut + Send + 'static,
        E: std::error::Error + Send + 'static,
        Fut: std::future::Future<Output = Result<T, E>> + Send + 'static,
    {
        self.run(session, None, None, None, work).await
    }

    pub(in crate::dogfood) async fn run_helper_cancellable<T, E, F, Fut>(
        &self,
        session: SessionId,
        cancellation: ToolCancellation,
        work: F,
    ) -> Result<T, ShellRunError<E>>
    where
        T: Send + 'static,
        F: FnOnce(ShellControl) -> Fut + Send + 'static,
        E: std::error::Error + Send + 'static,
        Fut: std::future::Future<Output = Result<T, E>> + Send + 'static,
    {
        self.run(session, None, None, Some(cancellation), work)
            .await
    }

    pub(in crate::dogfood) async fn run<T, E, F, Fut>(
        &self,
        session: SessionId,
        call: Option<ToolCallId>,
        observed_ms: Option<u64>,
        mut cancellation: Option<ToolCancellation>,
        work: F,
    ) -> Result<T, ShellRunError<E>>
    where
        T: Send + 'static,
        F: FnOnce(ShellControl) -> Fut + Send + 'static,
        E: std::error::Error + Send + 'static,
        Fut: std::future::Future<Output = Result<T, E>> + Send + 'static,
    {
        let (reply, mut result) = oneshot::channel();
        let (cancel, owner_cancellation) = ToolCancellation::channel();
        if let Some(source) = cancellation
            .as_ref()
            .and_then(ToolCancellation::cancelled_by)
        {
            let _previous = cancel.send_replace(Some(source));
        }
        let (completed, completion) = watch::channel(None);
        let owner = Arc::new(Owner {
            cancel,
            completion,
            task: Mutex::new(None),
        });
        {
            let mut registered = lock(&self.registered);
            registered.entries.retain(|_, owner| !owner.evictable());
            if registered.entries.len() >= GLOBAL_RESOURCES
                || registered
                    .entries
                    .keys()
                    .filter(|(owner_session, _)| owner_session == &session)
                    .count()
                    >= SESSION_RESOURCES
            {
                return Err(ShellRunError::ResourceLimit);
            }
            let identity = match call {
                Some(call) => OwnerId::Tool(call),
                None => {
                    let next = registered
                        .next_helper
                        .checked_add(1)
                        .ok_or(ShellRunError::HelperIdentityExhausted)?;
                    registered.next_helper = next;
                    OwnerId::Helper(HelperOwnerId(next))
                }
            };
            let key = (session, identity);
            if registered.entries.contains_key(&key) {
                return Err(ShellRunError::DuplicateOwner);
            }
            registered.entries.insert(key, Arc::clone(&owner));
            let task = tokio::spawn(async move {
                let cleanup = ShellCleanup::default();
                let (result, settled) = if owner_cancellation.cancelled_by().is_some() {
                    (Err(ShellRunError::CancelledBeforeLaunch), cleanup.result())
                } else {
                    let result = work(ShellControl {
                        observed_ms,
                        cancellation: owner_cancellation,
                        cleanup: cleanup.clone(),
                    })
                    .await;
                    let settled = cleanup.result();
                    let result = match (result, &settled) {
                        (Ok(value), Ok(())) => Ok(value),
                        (Ok(_), Err(cleanup)) => Err(ShellRunError::Cleanup(Arc::clone(cleanup))),
                        (Err(work), Ok(())) => Err(ShellRunError::Work(work)),
                        (Err(work), Err(cleanup)) => Err(ShellRunError::WorkAndCleanup {
                            work,
                            cleanup: Arc::clone(cleanup),
                        }),
                    };
                    (result, settled)
                };
                // Publish completion only after all owner work and output delivery.
                drop(reply.send(result));
                let _previous = completed.send_replace(Some(settled));
            });
            *lock(&owner.task) = Some(task);
        }
        let caller = Caller(owner);
        let external_cancel = async {
            match &mut cancellation {
                Some(cancellation) => cancellation.changed().await,
                None => std::future::pending().await,
            }
        };
        let result = tokio::select! {
            result = &mut result => result,
            source = external_cancel => {
                caller.0.cancel(source.unwrap_or(InterruptionSource::ManagedShutdown));
                result.await
            }
        }
        .map_err(ShellRunError::NoResult)?;
        drop(caller);
        // Failed cleanup retains its capacity and witness until session stop.
        lock(&self.registered)
            .entries
            .retain(|_, owner| !owner.evictable());
        result
    }
}
