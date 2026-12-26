//! Bounded session ownership for one-shot shell and configured-command cleanup.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use grapt_runtime::ToolCancellation;
use grapt_types::{InterruptionSource, SessionId, ToolCallId};
use tokio::sync::{oneshot, watch};

use super::control::{lock, CleanupResult, ShellCleanup, ShellCleanupError, ShellControl};
use tokio::task::JoinHandle;

pub(crate) const GLOBAL_RESOURCES: usize = 64;
pub(crate) const SESSION_RESOURCES: usize = 8;
/// Background helpers (async hooks) share their own budget, so a Session's
/// slow hooks can never take the slots its foreground commands need.
pub(crate) const BACKGROUND_RESOURCES: usize = 16;
/// Commands running in the background, out of the budgets above, so they
/// always leave room for the foreground ones. Once these are used up, no more
/// start there and a foreground command that reaches its limit is stopped.
pub(crate) const SESSION_DETACHED: usize = 4;
pub(crate) const GLOBAL_DETACHED: usize = 32;

// Reap/census (4s), sandbox settlement (4s), output drain (2s), scheduling slack.
const SHELL_STOP_BOUND: Duration = Duration::from_secs(12);
type Key = (SessionId, OwnerId);

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct HelperOwnerId(u64);

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum OwnerId {
    Tool(ToolCallId),
    Helper(HelperOwnerId),
    /// A command whose call has returned without it. The call's own id is
    /// free again: a provider may give it to a later call.
    Detached(HelperOwnerId),
    Background(HelperOwnerId),
}

impl OwnerId {
    fn is_background(&self) -> bool {
        match self {
            Self::Background(_) => true,
            Self::Tool(_) | Self::Helper(_) | Self::Detached(_) => false,
        }
    }

    fn is_detached(&self) -> bool {
        match self {
            Self::Detached(_) => true,
            Self::Tool(_) | Self::Helper(_) | Self::Background(_) => false,
        }
    }
}

/// Which budget an owner draws from.
enum Slot {
    Foreground(Option<ToolCallId>),
    /// A command its caller never waits for, out of the foreground budget.
    Detached,
    Background,
}

#[derive(Default)]
struct Registered {
    entries: BTreeMap<Key, Arc<Owner>>,
    next_helper: u64,
}

impl Registered {
    /// Whether `slot`'s budget is spent: foreground owners count per Session
    /// and globally; background owners count only against each other.
    fn full(&self, session: &SessionId, slot: &Slot) -> bool {
        let foreground = || {
            let counted = |id: &OwnerId| !id.is_background();
            self.spent(session, counted, SESSION_RESOURCES, GLOBAL_RESOURCES)
        };
        match slot {
            Slot::Background => self.spent(
                session,
                OwnerId::is_background,
                BACKGROUND_RESOURCES,
                BACKGROUND_RESOURCES,
            ),
            Slot::Foreground(_) => foreground(),
            Slot::Detached => foreground() || self.detached_full(session),
        }
    }

    fn detached_full(&self, session: &SessionId) -> bool {
        self.spent(
            session,
            OwnerId::is_detached,
            SESSION_DETACHED,
            GLOBAL_DETACHED,
        )
    }

    /// Whether the owners `counted` picks fill `own` for `session`, or `all`.
    fn spent(
        &self,
        session: &SessionId,
        counted: impl Fn(&OwnerId) -> bool,
        own: usize,
        all: usize,
    ) -> bool {
        let held = || self.entries.keys().filter(|(_, id)| counted(id));
        held().filter(|(holder, _)| holder == session).count() >= own || held().count() >= all
    }

    fn next_helper<E>(&mut self) -> Result<HelperOwnerId, ShellRunError<E>> {
        let next = self
            .next_helper
            .checked_add(1)
            .ok_or(ShellRunError::HelperIdentityExhausted)?;
        self.next_helper = next;
        Ok(HelperOwnerId(next))
    }
}

#[derive(Default)]
pub(crate) struct ShellOwners {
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
pub(crate) enum ShellRunError<E> {
    #[error(
        "command resource limit reached; stop an existing command before retrying, or end your turn: a background command wakes you when it ends; no command ran"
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
pub(crate) enum OwnerFailure {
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
pub(crate) struct ShellStopError {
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
    fn running(&self) -> bool {
        self.completion.borrow().is_none()
    }

    fn cancel(&self, source: InterruptionSource) {
        self.cancel.send_if_modified(|current| {
            // A caller may already have gone away while its pipes still drain.
            if current.is_some() && source != InterruptionSource::ManagedShutdown {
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

/// A command whose caller stopped waiting for it. Its owner keeps its slot
/// until its cleanup settles; dropping this stops the command.
pub(crate) struct Detached<T, E> {
    result: Reply<T, E>,
    _caller: Caller,
}

impl<T, E> Detached<T, E> {
    /// The command's own end, whatever ended it.
    pub(crate) async fn ended(mut self) -> Result<T, ShellRunError<E>> {
        (&mut self.result).await.map_err(ShellRunError::NoResult)?
    }
}

/// What a caller that may leave its command running gets back.
pub(crate) enum Attended<T, E> {
    Ended(T),
    Detached(Detached<T, E>),
}

/// How long a caller waits before it leaves its command running.
pub(crate) enum Patience {
    /// Until the wait it brings is over.
    Foreground,
    /// Only until the command has started.
    None,
}

impl ShellOwners {
    pub(crate) fn cancel_session(&self, session: &SessionId) {
        for ((owner_session, _), owner) in &lock(&self.registered).entries {
            if owner_session == session {
                owner.cancel(InterruptionSource::ManagedShutdown);
            }
        }
    }

    /// Whether a one-shot command the model started for `session` is alive, in
    /// the foreground or not. Helpers and hooks do not count.
    pub(crate) fn command_running(&self, session: &SessionId) -> bool {
        lock(&self.registered)
            .entries
            .iter()
            .any(|((holder, id), owner)| {
                let command = matches!(id, OwnerId::Tool(_) | OwnerId::Detached(_));
                holder == session && command && owner.running()
            })
    }

    pub(crate) async fn stop(&self, session: &SessionId) -> Result<(), ShellStopError> {
        self.stop_where(|holder, _| holder == session).await
    }

    /// Stop the commands running in the background, of `session` or of every
    /// Session, and wait for their process trees to be gone.
    pub(crate) async fn stop_detached(
        &self,
        session: Option<&SessionId>,
    ) -> Result<(), ShellStopError> {
        self.stop_where(|holder, id| {
            id.is_detached() && session.is_none_or(|session| session == holder)
        })
        .await
    }

    async fn stop_where(
        &self,
        chosen: impl Fn(&SessionId, &OwnerId) -> bool,
    ) -> Result<(), ShellStopError> {
        let owners: Vec<_> = lock(&self.registered)
            .entries
            .iter()
            .filter(|((holder, id), _)| chosen(holder, id))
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

    pub(crate) async fn run_helper_owned<T, E, F, Fut>(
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

    pub(crate) async fn run_background<T, E, F, Fut>(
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
        self.run_in(session, Slot::Background, None, Some(cancellation), work)
            .await
    }

    pub(crate) async fn run<T, E, F, Fut>(
        &self,
        session: SessionId,
        call: Option<ToolCallId>,
        observed_ms: Option<u64>,
        cancellation: Option<ToolCancellation>,
        work: F,
    ) -> Result<T, ShellRunError<E>>
    where
        T: Send + 'static,
        F: FnOnce(ShellControl) -> Fut + Send + 'static,
        E: std::error::Error + Send + 'static,
        Fut: std::future::Future<Output = Result<T, E>> + Send + 'static,
    {
        self.run_in(
            session,
            Slot::Foreground(call),
            observed_ms,
            cancellation,
            work,
        )
        .await
    }

    /// [`Self::run`], but the caller stops waiting once `over` resolves and
    /// the command goes on without it. A cancellation until then stops it.
    /// With no place left in the background it may not go on: `no_place` is
    /// told, which is to end it, and its end is waited for.
    pub(crate) async fn run_detachable<T, E, F, Fut>(
        &self,
        (session, call, observed_ms): (SessionId, ToolCallId, Option<u64>),
        cancellation: ToolCancellation,
        patience: Patience,
        (over, no_place): (impl std::future::Future<Output = ()>, impl FnOnce()),
        work: F,
    ) -> Result<Attended<T, E>, ShellRunError<E>>
    where
        T: Send + 'static,
        F: FnOnce(ShellControl) -> Fut + Send + 'static,
        E: std::error::Error + Send + 'static,
        Fut: std::future::Future<Output = Result<T, E>> + Send + 'static,
    {
        let slot = match patience {
            Patience::Foreground => Slot::Foreground(Some(call)),
            Patience::None => Slot::Detached,
        };
        let mut cancellation = Some(cancellation);
        let (mut result, caller) =
            self.start(session, slot, observed_ms, cancellation.as_ref(), work)?;
        let ended = tokio::select! {
            biased;
            ended = &mut result => Some(ended),
            source = cancelled(&mut cancellation) => {
                // A command that is being stopped is only waited for: it is
                // never left running, however long its end takes.
                caller.0.cancel(source);
                Some((&mut result).await)
            }
            () = over => None,
        };
        let ended = match ended {
            Some(ended) => ended
                .map_err(ShellRunError::NoResult)
                .and_then(|ended| ended),
            None if self.detach(&caller)? => {
                return Ok(Attended::Detached(Detached {
                    result,
                    _caller: caller,
                }));
            }
            None => {
                no_place();
                attend(&mut result, &caller, &mut cancellation).await
            }
        };
        drop(caller);
        self.evict();
        ended.map(Attended::Ended)
    }

    async fn run_in<T, E, F, Fut>(
        &self,
        session: SessionId,
        slot: Slot,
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
        let (mut result, caller) =
            self.start(session, slot, observed_ms, cancellation.as_ref(), work)?;
        let ended = attend(&mut result, &caller, &mut cancellation).await;
        drop(caller);
        self.evict();
        ended
    }

    /// Register an owner for `work` and start it.
    fn start<T, E, F, Fut>(
        &self,
        session: SessionId,
        slot: Slot,
        observed_ms: Option<u64>,
        cancellation: Option<&ToolCancellation>,
        work: F,
    ) -> Result<(Reply<T, E>, Caller), ShellRunError<E>>
    where
        T: Send + 'static,
        F: FnOnce(ShellControl) -> Fut + Send + 'static,
        E: std::error::Error + Send + 'static,
        Fut: std::future::Future<Output = Result<T, E>> + Send + 'static,
    {
        let (reply, result) = oneshot::channel();
        let (cancel, mut owner_cancellation) = ToolCancellation::channel();
        if let Some(source) = cancellation.and_then(ToolCancellation::cancelled_by) {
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
            if registered.full(&session, &slot) {
                return Err(ShellRunError::ResourceLimit);
            }
            let identity = match slot {
                Slot::Foreground(Some(call)) => OwnerId::Tool(call),
                Slot::Detached => OwnerId::Detached(registered.next_helper()?),
                Slot::Foreground(None) => OwnerId::Helper(registered.next_helper()?),
                Slot::Background => OwnerId::Background(registered.next_helper()?),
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
                        cancellation: owner_cancellation.clone(),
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
                drop(reply.send(result));
                // The original task and slot own both pipes. Dropping the caller
                // does not stop this drain, but stopping the Session must.
                let settled = if let Some(drain) = cleanup.take_drain() {
                    let shutdown = async {
                        while owner_cancellation.cancelled_by()
                            != Some(InterruptionSource::ManagedShutdown)
                        {
                            if owner_cancellation.changed().await.is_none() {
                                break;
                            }
                        }
                    };
                    let result = tokio::select! {
                        result = drain => result,
                        () = shutdown => Err(Arc::new(ShellCleanupError::OutputDrainTimeout)),
                    };
                    cleanup.settled(result.clone());
                    result
                } else {
                    settled
                };
                let _previous = completed.send_replace(Some(settled));
            });
            *lock(&owner.task) = Some(task);
        }
        Ok((result, Caller(owner)))
    }

    /// Move `caller`'s command out from under its call id. `false`, with
    /// nothing moved, when no place in the background is left for it.
    fn detach<E>(&self, caller: &Caller) -> Result<bool, ShellRunError<E>> {
        let mut registered = lock(&self.registered);
        registered.entries.retain(|_, owner| !owner.evictable());
        let mut entries = registered.entries.iter();
        let held = entries.find(|(_, owner)| Arc::ptr_eq(owner, &caller.0));
        // One started in the background has its place already.
        let Some(((session, OwnerId::Tool(call)), _)) = held else {
            return Ok(true);
        };
        let session = session.clone();
        if registered.detached_full(&session) {
            return Ok(false);
        }
        let key = (session, OwnerId::Tool(call.clone()));
        let id = OwnerId::Detached(registered.next_helper()?);
        if let Some(owner) = registered.entries.remove(&key) {
            registered.entries.insert((key.0, id), owner);
        }
        Ok(true)
    }

    /// Failed cleanup retains its capacity and witness until session stop.
    fn evict(&self) {
        lock(&self.registered)
            .entries
            .retain(|_, owner| !owner.evictable());
    }
}

type Reply<T, E> = oneshot::Receiver<Result<T, ShellRunError<E>>>;

/// Wait for the owner's result, passing a cancellation of the call on to it.
async fn attend<T, E>(
    result: &mut Reply<T, E>,
    caller: &Caller,
    cancellation: &mut Option<ToolCancellation>,
) -> Result<T, ShellRunError<E>> {
    tokio::select! {
        result = &mut *result => result,
        source = cancelled(cancellation) => {
            caller.0.cancel(source);
            result.await
        }
    }
    .map_err(ShellRunError::NoResult)?
}

/// Resolves once the call is cancelled, or its owner is gone.
async fn cancelled(cancellation: &mut Option<ToolCancellation>) -> InterruptionSource {
    match cancellation {
        Some(cancellation) => {
            let source = cancellation.changed().await;
            source.unwrap_or(InterruptionSource::ManagedShutdown)
        }
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests;
