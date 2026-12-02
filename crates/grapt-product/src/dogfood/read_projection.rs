//! Run a whole durable projection on one private snapshot off async workers.
use super::{
    application_read::ApplicationRead, read_refusal::ReadRefusal, Inbox, ServerApplication,
};
use grapt_api::u3a::ApplicationFuture;
use std::cell::RefCell;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

// Bounds blocking dispatch and reader checkout. Once acquired, a snapshot's
// bounded rows and bytes may take longer to hydrate and encode.
const READ_WAIT_DEADLINE: Duration = Duration::from_millis(500);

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

fn check_active(state: &Mutex<Cancellation>, deadline: Instant) -> Result<(), String> {
    let state = state
        .lock()
        .map_err(|_| "read cancellation mutex is poisoned")?;
    if state.cancelled || (!state.reading && Instant::now() >= deadline) {
        Err(ReadRefusal::Busy.detail().to_owned())
    } else {
        Ok(())
    }
}

fn begin_read(state: &Mutex<Cancellation>, deadline: Instant) -> Result<(), String> {
    let mut state = state
        .lock()
        .map_err(|_| "read cancellation mutex is poisoned")?;
    if state.cancelled || Instant::now() >= deadline {
        return Err(ReadRefusal::Busy.detail().to_owned());
    }
    // Share the transition with the waiting caller: once this wins the race,
    // the deadline cannot interrupt the acquired snapshot's projection.
    state.reading = true;
    Ok(())
}

pub(crate) fn blocking<T>(work: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(work)
        }
        _ => work(),
    }
}

/// Run bounded writer work off the runtime, including with the transitional
/// shared inbox. Settlement must not queue behind WAL readers.
pub(in crate::dogfood) async fn on_inbox_writer<T: Send + 'static>(
    gateway: &grapt_inbox::InboxGateway,
    work: impl FnOnce(&mut grapt_inbox::LentInbox<'_>) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let gateway = gateway.clone();
    tokio::task::spawn_blocking(move || gateway.exclusive_blocking(work))
        .await
        .map_err(|error| format!("inbox writer task failed: {error}"))?
        .map_err(|error| error.to_string())?
}

impl From<grapt_store::read_pool::ReadPoolError> for ReadRefusal {
    fn from(error: grapt_store::read_pool::ReadPoolError) -> Self {
        match error {
            grapt_store::read_pool::ReadPoolError::Busy => ReadRefusal::Busy,
            _ => ReadRefusal::Failed,
        }
    }
}

fn finish_snapshot(inbox: Inbox, completed: bool) -> Result<(), String> {
    if completed {
        inbox.finish_read().map_err(|error| error.to_string())
    } else {
        // A failed projection cannot prove that its reader is safe to reuse.
        inbox.discard_read();
        Ok(())
    }
}

impl ServerApplication {
    /// Run a synchronous read on one private pooled snapshot, off the shared
    /// inbox. Without a pool it reads the live inbox.
    ///
    /// It waits for a reader in place, so it is for synchronous callers off the
    /// async runtime; an async route uses [`Self::read_projection`] instead.
    /// Keep each call to one bounded page: the lease holds a read transaction.
    pub(crate) fn read_blocking<T, E>(
        &self,
        project: impl FnOnce(&ApplicationRead<'_>) -> Result<T, E>,
        failed: fn(String) -> E,
    ) -> Result<T, E> {
        let Some(pool) = &self.readers else {
            return project(&ApplicationRead::live(self));
        };
        blocking(|| {
            let read = pool.checkout().map_err(|error| failed(error.to_string()))?;
            let inbox = RefCell::new(Inbox::from_read(read));
            let result = project(&ApplicationRead::pinned(self, &inbox));
            finish_snapshot(inbox.into_inner(), result.is_ok()).map_err(failed)?;
            result
        })
    }

    pub(crate) fn read_projection<T: Send + 'static, E: Send + 'static>(
        &self,
        project: impl FnOnce(&ApplicationRead<'_>) -> Result<T, E> + Send + 'static,
        failed: fn(String) -> E,
    ) -> ApplicationFuture<T, E> {
        let application = self.clone();
        let deadline = Instant::now() + READ_WAIT_DEADLINE;
        Box::pin(async move {
            let state = Arc::new(Mutex::new(Cancellation::default()));
            let worker = Arc::clone(&state);
            let mut task = tokio::task::spawn_blocking(move || {
                check_active(&worker, deadline).map_err(failed)?;
                let Some(pool) = &application.readers else {
                    begin_read(&worker, deadline).map_err(failed)?;
                    return project(&ApplicationRead::live(&application));
                };
                let read = pool
                    .checkout_within(|| deadline.saturating_duration_since(Instant::now()))
                    .map_err(|error| failed(ReadRefusal::from(error).detail().to_owned()))?;
                let interrupt = read.store().connection().get_interrupt_handle();
                let inbox = RefCell::new(Inbox::from_read(read));
                worker
                    .lock()
                    .map_err(|_| failed("read cancellation mutex is poisoned".into()))?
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
                            .map_err(|_| failed("read cancellation mutex is poisoned".into()))?;
                        if !state.reading {
                            state.cancelled = true;
                        }
                        state.reading
                    };
                    if !reading {
                        return Err(failed(ReadRefusal::Busy.detail().to_owned()));
                    }
                    task.await
                }
            };
            completed.map_err(|error| failed(format!("history read task failed: {error}")))?
        })
    }
}

impl ServerApplication {
    pub(crate) fn read_session(
        &self,
        session: grapt_types::SessionId,
    ) -> ApplicationFuture<
        grapt_api::u3a::SessionResponseDto,
        grapt_api::u3a::SessionLookupApplicationError,
    > {
        use grapt_api::u3a::SessionLookupApplicationError;
        self.read_projection(
            move |application| super::session_info::lookup(application, &session),
            |_| SessionLookupApplicationError::Unavailable,
        )
    }
}
