//! Run a whole durable projection on one private snapshot off async workers.
use super::{
    application_read::ApplicationRead, read_refusal::ReadRefusal, Inbox, ServerApplication,
};
use grapt_api::wire::ApplicationFuture;
use std::cell::RefCell;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

// Bounds blocking dispatch and reader checkout. Once acquired, a snapshot's
// bounded rows and bytes may take longer to hydrate and encode.
const READ_WAIT_DEADLINE: Duration = Duration::from_millis(500);

#[derive(Debug, thiserror::Error)]
pub(crate) enum ReadProjectionError {
    #[error("{}", ReadRefusal::Busy.detail())]
    CancelledOrExpired,
    #[error("read cancellation mutex is poisoned")]
    Poisoned,
    #[error("{0}")]
    Snapshot(#[source] grapt_store::read_pool::ReadPoolError),
    #[error("{}", ReadRefusal::from(.0).detail())]
    AsyncCheckout(#[source] grapt_store::read_pool::ReadPoolError),
    #[error("{}", writer_detail(.0))]
    Writer(#[source] grapt_store::gateway::GatewayError),
    #[error("history read task failed: {0}")]
    Task(#[source] tokio::task::JoinError),
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum InboxDispatchError {
    #[error("inbox writer task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
    #[error("{0}")]
    Gateway(#[from] grapt_store::gateway::GatewayError),
}

// Older callers still report their operation through a String boundary.
impl From<InboxDispatchError> for String {
    fn from(error: InboxDispatchError) -> Self {
        error.to_string()
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum WriterSessionRecordError {
    #[error("{0}")]
    Gateway(#[source] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    Record(#[source] grapt_runtime::SessionPortError),
}

#[derive(Default)]
struct Cancellation {
    cancelled: bool,
    reading: bool,
    interrupt: Option<rusqlite::InterruptHandle>,
}

struct CancelOnDrop {
    state: Arc<Mutex<Cancellation>>,
    task: tokio::task::AbortHandle,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        // Aborting removes work that has not started. Active work gets an
        // SQLite interrupt and checks cancellation at the lease boundaries.
        self.task.abort();
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.cancelled = true;
        if let Some(interrupt) = &state.interrupt {
            interrupt.interrupt();
        }
    }
}

struct ActiveRead(Arc<Mutex<Cancellation>>);

impl Drop for ActiveRead {
    fn drop(&mut self) {
        // Detach before recycling: a late caller cancellation must never
        // interrupt the next owner of this connection.
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .interrupt = None;
    }
}

fn check_active(state: &Mutex<Cancellation>, deadline: Instant) -> Result<(), ReadProjectionError> {
    let state = state.lock().map_err(|_| ReadProjectionError::Poisoned)?;
    if state.cancelled || (!state.reading && Instant::now() >= deadline) {
        Err(ReadProjectionError::CancelledOrExpired)
    } else {
        Ok(())
    }
}

fn begin_read(state: &Mutex<Cancellation>, deadline: Instant) -> Result<(), ReadProjectionError> {
    let mut state = state.lock().map_err(|_| ReadProjectionError::Poisoned)?;
    if state.cancelled || Instant::now() >= deadline {
        return Err(ReadProjectionError::CancelledOrExpired);
    }
    // Share the transition with the waiting caller: once this wins the race,
    // the deadline cannot interrupt the acquired snapshot's projection.
    state.reading = true;
    Ok(())
}

/// Start a read the writer popped from its queue. The writer thread has no
/// runtime of its own, so it reads the caller's runtime clock: a read past its
/// deadline never starts, even before the caller's timeout has been polled.
fn begin_queued_read(
    state: &Mutex<Cancellation>,
    deadline: Instant,
    runtime: &tokio::runtime::Handle,
) -> Result<(), ReadProjectionError> {
    let _clock = runtime.enter();
    begin_read(state, deadline)
}

pub(crate) fn blocking<T>(work: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(work)
        }
        _ => work(),
    }
}

/// Run a synchronous route on the blocking pool, so its writer waits never
/// park an async worker before the route's future is even returned.
pub(crate) fn off_worker<T: Send + 'static, E: Send + 'static>(
    application: &ServerApplication,
    route: impl FnOnce(&ServerApplication) -> Result<T, E> + Send + 'static,
    failed: fn(String) -> E,
) -> ApplicationFuture<T, E> {
    let application = application.clone();
    Box::pin(async move {
        tokio::task::spawn_blocking(move || route(&application))
            .await
            .map_err(|error| failed(format!("route task failed: {error}")))?
    })
}

/// Run bounded writer work off the runtime, including with the transitional
/// shared inbox. Settlement must not queue behind WAL readers.
pub(in crate::dogfood) async fn on_inbox_writer<
    T: Send + 'static,
    E: From<InboxDispatchError> + Send + 'static,
>(
    gateway: &grapt_session::inbox::InboxGateway,
    work: impl FnOnce(&mut grapt_session::inbox::LentInbox<'_>) -> Result<T, E> + Send + 'static,
) -> Result<T, E> {
    let gateway = gateway.clone();
    tokio::task::spawn_blocking(move || gateway.exclusive_blocking(work))
        .await
        .map_err(InboxDispatchError::from)?
        .map_err(InboxDispatchError::from)?
}

/// A full writer queue is the same retryable wait as a busy reader.
fn writer_detail(error: &grapt_store::gateway::GatewayError) -> String {
    use grapt_store::gateway::GatewayError;
    match error {
        GatewayError::Busy | GatewayError::StorageStalled => ReadRefusal::Busy.detail().to_owned(),
        GatewayError::Closed
        | GatewayError::WriterReentry
        | GatewayError::Panicked
        | GatewayError::ExclusivePanicked
        | GatewayError::LeftOpen
        | GatewayError::OutcomeUnknown
        | GatewayError::Storage(_)
        | GatewayError::SqliteStorage(_)
        | GatewayError::WriterStopped(_)
        | GatewayError::Close(_)
        | GatewayError::Read(_)
        | GatewayError::Start(_) => error.to_string(),
    }
}

impl From<&grapt_store::read_pool::ReadPoolError> for ReadRefusal {
    fn from(error: &grapt_store::read_pool::ReadPoolError) -> Self {
        use grapt_store::read_pool::ReadPoolError;
        match error {
            ReadPoolError::Busy => ReadRefusal::Busy,
            ReadPoolError::Closed
            | ReadPoolError::Poisoned
            | ReadPoolError::Identity(_)
            | ReadPoolError::Replaced
            | ReadPoolError::JournalMode(_)
            | ReadPoolError::Store(_)
            | ReadPoolError::Sqlite(_) => ReadRefusal::Failed,
        }
    }
}

fn finish_snapshot(inbox: Inbox, completed: bool) -> Result<(), ReadProjectionError> {
    if completed {
        inbox.finish_read().map_err(ReadProjectionError::Snapshot)
    } else {
        // A failed projection cannot prove that its reader is safe to reuse.
        inbox.discard_read();
        Ok(())
    }
}

impl ServerApplication {
    /// Run a synchronous read on one private pooled snapshot. Without a pool
    /// (a memory store) it runs on the writer, which lends its store.
    ///
    /// It waits for a reader in place, so it is for synchronous callers off the
    /// async runtime; an async route uses [`Self::read_projection`] instead.
    /// Keep each call to one bounded page: the lease holds a read transaction.
    pub(crate) fn read_blocking<T: Send + 'static, E: Send + 'static>(
        &self,
        project: impl FnOnce(&ApplicationRead<'_, '_>) -> Result<T, E> + Send + 'static,
        failed: fn(String) -> E,
    ) -> Result<T, E> {
        let failed = |error: ReadProjectionError| failed(error.to_string());
        let Some(pool) = &self.readers else {
            return blocking(|| self.read_on_writer(project, failed));
        };
        blocking(|| {
            let read = pool
                .checkout()
                .map_err(|error| failed(ReadProjectionError::Snapshot(error)))?;
            let inbox = RefCell::new(Inbox::from_read(read));
            let result = project(&ApplicationRead::pinned(self, &inbox));
            finish_snapshot(inbox.into_inner(), result.is_ok()).map_err(failed)?;
            result
        })
    }

    /// Run a projection on the writer's own store, for a read that answers a
    /// committed write and must not wait on reader capacity.
    pub(crate) fn read_on_writer_blocking<T: Send + 'static, E: Send + 'static>(
        &self,
        project: impl FnOnce(&ApplicationRead<'_, '_>) -> Result<T, E> + Send + 'static,
        failed: impl FnOnce(ReadProjectionError) -> E,
    ) -> Result<T, E> {
        blocking(|| self.read_on_writer(project, failed))
    }

    /// A memory store has no independent reader: the projection runs as one
    /// exclusive job on the writer's own store.
    fn read_on_writer<T: Send + 'static, E: Send + 'static>(
        &self,
        project: impl FnOnce(&ApplicationRead<'_, '_>) -> Result<T, E> + Send + 'static,
        failed: impl FnOnce(ReadProjectionError) -> E,
    ) -> Result<T, E> {
        let application = self.clone();
        self.gateway
            .exclusive_blocking(move |inbox| {
                let inbox = RefCell::new(inbox);
                project(&ApplicationRead::lent(&application, &inbox))
            })
            .map_err(|error| failed(ReadProjectionError::Writer(error)))?
    }

    pub(crate) fn read_projection<T: Send + 'static, E: Send + 'static>(
        &self,
        project: impl FnOnce(&ApplicationRead<'_, '_>) -> Result<T, E> + Send + 'static,
        failed: fn(String) -> E,
    ) -> ApplicationFuture<T, E> {
        let failed = move |error: ReadProjectionError| failed(error.to_string());
        let application = self.clone();
        let deadline = Instant::now() + READ_WAIT_DEADLINE;
        Box::pin(async move {
            let state = Arc::new(Mutex::new(Cancellation::default()));
            let worker = Arc::clone(&state);
            let mut task = tokio::task::spawn_blocking(move || {
                check_active(&worker, deadline).map_err(failed)?;
                let Some(pool) = &application.readers else {
                    // The read starts when the writer runs it, not when it is
                    // queued: a caller that gave up first never runs its callback.
                    let (started, runtime) =
                        (Arc::clone(&worker), tokio::runtime::Handle::current());
                    return application.read_on_writer(
                        move |read| {
                            begin_queued_read(&started, deadline, &runtime).map_err(failed)?;
                            project(read)
                        },
                        failed,
                    );
                };
                let read = pool
                    .checkout_within(|| deadline.saturating_duration_since(Instant::now()))
                    .map_err(|error| failed(ReadProjectionError::AsyncCheckout(error)))?;
                let interrupt = read.store().connection().get_interrupt_handle();
                let inbox = RefCell::new(Inbox::from_read(read));
                worker
                    .lock()
                    .map_err(|_| failed(ReadProjectionError::Poisoned))?
                    .interrupt = Some(interrupt);
                let active = ActiveRead(Arc::clone(&worker));
                begin_read(&worker, deadline).map_err(failed)?;
                let result = project(&ApplicationRead::pinned(&application, &inbox));
                let completed = check_active(&worker, deadline);
                drop(active);
                finish_snapshot(inbox.into_inner(), result.is_ok()).map_err(failed)?;
                completed.map_err(failed)?;
                result
            });
            let _cancel = CancelOnDrop {
                state: Arc::clone(&state),
                task: task.abort_handle(),
            };
            let completed = match tokio::time::timeout_at(deadline, &mut task).await {
                Ok(completed) => completed,
                Err(_) => {
                    let reading = {
                        let mut state = state
                            .lock()
                            .map_err(|_| failed(ReadProjectionError::Poisoned))?;
                        if !state.reading {
                            state.cancelled = true;
                        }
                        state.reading
                    };
                    if !reading {
                        return Err(failed(ReadProjectionError::CancelledOrExpired));
                    }
                    task.await
                }
            };
            completed.map_err(|error| failed(ReadProjectionError::Task(error)))?
        })
    }
}

impl ServerApplication {
    pub(super) fn session_record_on_writer(
        &self,
        session: &grapt_types::SessionId,
    ) -> Result<grapt_session::SessionRecord, WriterSessionRecordError> {
        let owner = session.clone();
        let record = blocking(|| {
            self.gateway.exclusive_blocking(move |inbox| {
                grapt_session::SessionStore::over(inbox.store()).record(&owner)
            })
        })
        .map_err(WriterSessionRecordError::Gateway)?
        .map_err(|source| {
            WriterSessionRecordError::Record(grapt_runtime::SessionPortError::Read { source })
        })?;
        self.remember_launch(&record);
        Ok(record)
    }

    pub(crate) fn read_session(
        &self,
        session: grapt_types::SessionId,
    ) -> ApplicationFuture<
        grapt_api::wire::SessionResponseDto,
        grapt_api::wire::SessionLookupApplicationError,
    > {
        use grapt_api::wire::SessionLookupApplicationError;
        self.read_projection(
            move |application| super::session_info::lookup(application, &session),
            |_| SessionLookupApplicationError::Unavailable,
        )
    }
}
