//! Bounded background execution and deterministic shutdown reaping for `async: true` hooks.
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use grapt_runtime::ToolCancellation;
use grapt_types::{InterruptionSource, SessionId};
use tokio::sync::{watch, Semaphore};
use tokio::task::JoinHandle;

use crate::process_control::{ShellOwners, ShellRunError};
use crate::shell_environment::Environment;

use super::{
    bounded_notice, command, conforms, record_with_context, HookAttemptError, NoticeContext,
};
use grapt_extensions::hooks::config::{Event, HookCommand};

pub(super) const MAX_CONCURRENT_ASYNC_HOOKS: usize = crate::process_control::BACKGROUND_RESOURCES;
/// A cancelled hook finishes its helper's bounded cleanup, then records its
/// notice; shutdown waits that long before it gives up on a task.
const ASYNC_SHUTDOWN_GRACE: Duration =
    super::helper::STOP_BOUND.saturating_add(Duration::from_secs(4));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SpawnSkip {
    Saturated,
    ShuttingDown,
    LockPoisoned,
}

pub(super) struct AsyncHookJob {
    pub event: Event,
    pub session: SessionId,
    pub hook: HookCommand,
    pub environment: Environment,
    pub input: Vec<u8>,
    pub notices: Option<NoticeContext>,
    pub process_owner: Option<Arc<ShellOwners>>,
}

/// One running hook: its Session, the signal that stops it, and its task.
struct Running {
    session: SessionId,
    cancel: watch::Sender<Option<InterruptionSource>>,
    task: JoinHandle<()>,
}

impl Running {
    fn cancel(&self, source: InterruptionSource) {
        self.cancel.send_if_modified(|current| {
            let unset = current.is_none();
            if unset {
                *current = Some(source);
            }
            unset
        });
    }
}

struct AsyncHookState {
    permits: Arc<Semaphore>,
    tasks: Mutex<BTreeMap<u64, Running>>,
    next_id: AtomicU64,
    closed: AtomicBool,
}

impl AsyncHookState {
    /// Stop accepting hooks and signal every running one.
    fn close(&self) -> Vec<Running> {
        self.closed.store(true, Ordering::Release);
        let Ok(mut tasks) = self.tasks.lock() else {
            crate::diagnostics::report(
                "async hook task registry lock poisoned during shutdown".to_owned(),
            );
            return Vec::new();
        };
        let running: Vec<Running> = std::mem::take(&mut *tasks).into_values().collect();
        for hook in &running {
            hook.cancel(InterruptionSource::ManagedShutdown);
        }
        running
    }
}

/// Owner handle for bounded background async hooks.
///
/// Spawned background tasks hold only a `Weak` reference to `AsyncHookState`
/// and the receiver of their own cancellation, so dropping the last
/// `AsyncHookHandle` immediately signals every in-flight child process group
/// without creating a reference cycle.
pub(crate) struct AsyncHookHandle {
    state: Arc<AsyncHookState>,
}

impl std::fmt::Debug for AsyncHookHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let active = self.state.tasks.lock().map_or(0, |tasks| tasks.len());
        f.debug_struct("AsyncHookHandle")
            .field("active", &active)
            .field("available_permits", &self.state.permits.available_permits())
            .field("closed", &self.state.closed.load(Ordering::Acquire))
            .finish()
    }
}

impl Default for AsyncHookHandle {
    fn default() -> Self {
        Self {
            state: Arc::new(AsyncHookState {
                permits: Arc::new(Semaphore::new(MAX_CONCURRENT_ASYNC_HOOKS)),
                tasks: Mutex::new(BTreeMap::new()),
                next_id: AtomicU64::new(1),
                closed: AtomicBool::new(false),
            }),
        }
    }
}

impl Drop for AsyncHookHandle {
    fn drop(&mut self) {
        // Each task keeps the signal it was sent after its sender is gone.
        drop(self.state.close());
    }
}

impl AsyncHookHandle {
    pub(super) fn spawn(&self, job: AsyncHookJob) -> Result<(), SpawnSkip> {
        if self.state.closed.load(Ordering::Acquire) {
            return Err(SpawnSkip::ShuttingDown);
        }
        let permit = Arc::clone(&self.state.permits)
            .try_acquire_owned()
            .map_err(|_| SpawnSkip::Saturated)?;
        let Ok(mut tasks) = self.state.tasks.lock() else {
            return Err(SpawnSkip::LockPoisoned);
        };
        if self.state.closed.load(Ordering::Acquire) {
            return Err(SpawnSkip::ShuttingDown);
        }
        let id = self.state.next_id.fetch_add(1, Ordering::Relaxed);
        let weak = Arc::downgrade(&self.state);
        let (cancel, cancellation) = ToolCancellation::channel();
        let session = job.session.clone();
        let task = tokio::spawn(async move {
            let _permit = permit;
            run_async_job(job, cancellation).await;
            if let Some(state) = weak.upgrade() {
                if let Ok(mut tasks) = state.tasks.lock() {
                    tasks.remove(&id);
                }
            }
        });
        let running = Running {
            session,
            cancel,
            task,
        };
        tasks.insert(id, running);
        Ok(())
    }

    /// Stop `session`'s running hooks after an interrupt or deletion. Each
    /// still reaps its helper and records why it stopped.
    ///
    /// Only hooks registered when the lock is taken are stopped: one the
    /// interrupted turn fires after that (while it settles) is not, and runs
    /// to its own completion or timeout like any other async hook.
    pub(crate) fn cancel_session(&self, session: &SessionId, by: InterruptionSource) {
        let Ok(tasks) = self.state.tasks.lock() else {
            crate::diagnostics::report(format!(
                "session {session}: async hook task registry lock poisoned during cancellation"
            ));
            return;
        };
        for hook in tasks.values().filter(|hook| &hook.session == session) {
            hook.cancel(by);
        }
    }

    pub(crate) async fn shutdown(&self) {
        let handles: Vec<JoinHandle<()>> = self
            .state
            .close()
            .into_iter()
            .map(|hook| hook.task)
            .collect();
        if handles.is_empty() {
            return;
        }
        let deadline = tokio::time::Instant::now() + ASYNC_SHUTDOWN_GRACE;
        for mut handle in handles {
            match tokio::time::timeout_at(deadline, &mut handle).await {
                Ok(Ok(())) => {}
                Ok(Err(join_error)) => {
                    if join_error.is_panic() {
                        crate::diagnostics::report(format!(
                            "async hook background task panicked during shutdown: {join_error}"
                        ));
                    }
                }
                Err(_) => {
                    handle.abort();
                    match handle.await {
                        Ok(()) => {}
                        Err(join_error) if join_error.is_panic() => {
                            crate::diagnostics::report(format!(
                                "async hook background task panicked while aborting at shutdown: {join_error}"
                            ));
                        }
                        Err(_) => {
                            crate::diagnostics::report(
                                "async hook background task exceeded shutdown grace and was aborted".to_owned(),
                            );
                        }
                    }
                }
            }
        }
    }
}

async fn run_async_job(job: AsyncHookJob, cancellation: ToolCancellation) {
    let outcome = execute_async_job(&job, &cancellation).await;
    let text = if let Some(source) = cancellation.cancelled_by() {
        let cause = match source {
            InterruptionSource::User => "by an interrupt or Session deletion",
            InterruptionSource::ManagedShutdown => "at shutdown",
            InterruptionSource::TimeLimit => "at a time limit",
        };
        let notice = format!(
            "{} async hook {} cancelled {cause}",
            job.event.as_str(),
            job.hook.name.as_str()
        );
        if job.notices.is_none() {
            crate::diagnostics::report(format!("session {}: {notice}", job.session));
            return;
        }
        notice
    } else {
        if job.notices.is_none() {
            return;
        }
        match outcome {
            Ok(output) => match serde_json::to_string(&serde_json::json!({
                "async": true,
                "hook": job.hook.name.as_str(),
                "decision": output.permission.as_str(),
                "modifiedInput": false,
                "notes": output.notes,
            })) {
                Ok(encoded) => encoded,
                Err(error) => format!(
                    "{} async hook {} output encoding failed: {error}",
                    job.event.as_str(),
                    job.hook.name.as_str()
                ),
            },
            Err(error) => format!(
                "{} async hook {}: {error}",
                job.event.as_str(),
                job.hook.name.as_str()
            ),
        }
    };
    let Some(notices) = &job.notices else {
        return;
    };
    if let Err(error) =
        record_with_context(notices, &job.session, job.event, bounded_notice(&text)).await
    {
        crate::diagnostics::report(format!(
            "session {}: {} async hook {} notice record failed ({text}): {error}",
            job.session,
            job.event.as_str(),
            job.hook.name.as_str()
        ));
    }
}

async fn execute_async_job(
    job: &AsyncHookJob,
    cancellation: &ToolCancellation,
) -> Result<super::HookResult, HookAttemptError> {
    let output = if let Some(shells) = &job.process_owner {
        let hook = job.hook.clone();
        let environment = job.environment.clone();
        let input = job.input.clone();
        let inner_cancel = cancellation.clone();
        shells
            .run_background(
                job.session.clone(),
                cancellation.clone(),
                move |control| async move {
                    Ok::<_, Infallible>(
                        command::run_cancellable(
                            &hook,
                            &environment,
                            &input,
                            Some(&control),
                            Some(&inner_cancel),
                        )
                        .await,
                    )
                },
            )
            .await
            .map_err(|error: ShellRunError<Infallible>| HookAttemptError::Owner(Box::new(error)))?
    } else {
        command::run_cancellable(
            &job.hook,
            &job.environment,
            &job.input,
            None,
            Some(cancellation),
        )
        .await
    }?;
    Ok(conforms(job.event, &job.hook, output)?)
}
