mod exchange;

use super::*;
use exchange::{exchange, Jobs};
use grapt_tools::codemode::{self, GuestResult};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::JoinSet;

#[derive(Debug, Clone)]
struct Process {
    child: Arc<tokio::sync::Mutex<Child>>,
    jobs: Jobs,
    /// The OS container the worker runs in; the last clone dropped ends it and
    /// anything it started.
    group: Arc<processkit::ProcessGroup>,
}

impl Process {
    /// End whatever the worker left running and wait, until `deadline`, to see
    /// its tree empty: the worker itself exiting says nothing about what it
    /// started, and a kill is not proof that its targets are gone.
    async fn settle_tree(&self, deadline: tokio::time::Instant) -> Result<(), TreeError> {
        let report = self
            .group
            .stop(Duration::ZERO, true)
            .await
            .map_err(TreeError::Stop)?;
        confirm_empty(report.members_after(), deadline, || {
            self.group.members().map(|members| Some(members.len()))
        })
        .await
    }
}

/// How often an unconfirmed tree's membership is read again.
const MEMBERSHIP_POLL: Duration = Duration::from_millis(10);

/// Succeed only once the tree is observed empty by `deadline`: `first` and
/// then each `probe` is a member count, `None` when membership could not be
/// read. Survivors or an unreadable membership at `deadline`, or an empty
/// tree first seen after it, fail, so the caller keeps custody of a worker it
/// cannot prove gone in time.
async fn confirm_empty(
    first: Option<usize>,
    deadline: tokio::time::Instant,
    mut probe: impl FnMut() -> Result<Option<usize>, processkit::Error>,
) -> Result<(), TreeError> {
    let mut observed = Ok(first);
    loop {
        let now = tokio::time::Instant::now();
        if now <= deadline && matches!(&observed, Ok(Some(0))) {
            return Ok(());
        }
        if now >= deadline {
            return Err(undrained(observed));
        }
        // Half the time left, so a probe still lands before the deadline when
        // the timer wakes late; a sleep of all of it would wake past it.
        let remaining = deadline - now;
        let step = (remaining / 2).max(Duration::from_millis(1));
        tokio::time::sleep(remaining.min(MEMBERSHIP_POLL).min(step)).await;
        if tokio::time::Instant::now() > deadline {
            continue;
        }
        observed = probe();
    }
}

/// Why a tree was not confirmed empty by its deadline.
fn undrained(observed: Result<Option<usize>, processkit::Error>) -> TreeError {
    match observed {
        Ok(Some(0)) => TreeError::ObservedEmptyTooLate,
        Ok(Some(count)) => TreeError::Survivors(count),
        Ok(None) => TreeError::NoInventory,
        Err(error) => TreeError::UnreadableInventory(error),
    }
}

#[derive(Debug, Default)]
pub(crate) struct WorkerRegistry {
    children: Mutex<std::collections::BTreeMap<(SessionId, ToolCallId), Process>>,
}

impl WorkerRegistry {
    /// Stop retained workers after the session's execution has drained.
    pub(crate) async fn stop_session(&self, session: &SessionId) -> Result<(), WorkerStopErrors> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        let mut affected = self
            .with_children_until(deadline, |children| {
                children
                    .iter()
                    .filter(|((owner, _), _)| owner == session)
                    .map(|(key, process)| (key.clone(), process.clone(), false))
                    .collect::<Vec<_>>()
            })
            .await
            .map_err(|error| WorkerStopErrors(vec![error]))?;
        let mut failures = Vec::new();
        // Signal every snapshotted child before draining any nested jobs.
        for ((_, call), process, terminating) in &mut affected {
            *terminating = signal_stop(call, process, deadline, &mut failures).await;
        }
        let mut confirmed = Vec::new();
        for (key, process, terminating) in &affected {
            let before = failures.len();
            drain_stopped(key.1.as_str(), process, deadline, &mut failures).await;
            if *terminating && failures.len() == before {
                confirmed.push((key, process));
            }
        }
        match self
            .with_children_until(deadline, |children| {
                for (key, process) in confirmed {
                    if children.get(key).is_some_and(|current| {
                        Arc::ptr_eq(&current.child, &process.child)
                            && Arc::ptr_eq(&current.jobs, &process.jobs)
                    }) {
                        children.remove(key);
                    }
                }
                children.keys().any(|(owner, _)| owner == session)
            })
            .await
        {
            Ok(false) => {}
            Ok(true) => failures.push(WorkerStopError::StillRegistered),
            Err(error) => failures.push(error),
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(WorkerStopErrors(failures))
        }
    }

    async fn with_children_until<T>(
        &self,
        deadline: tokio::time::Instant,
        access: impl FnOnce(&mut std::collections::BTreeMap<(SessionId, ToolCallId), Process>) -> T,
    ) -> Result<T, WorkerStopError> {
        // A blocking registry lock would escape the overall stop deadline.
        tokio::time::timeout_at(deadline, async {
            loop {
                match self.children.try_lock() {
                    Ok(mut children) => return access(&mut children),
                    Err(std::sync::TryLockError::Poisoned(error)) => {
                        return access(&mut error.into_inner());
                    }
                    Err(std::sync::TryLockError::WouldBlock) => {}
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .map_err(WorkerStopError::RegistryTimeout)
    }
}

/// Signal one snapshotted worker to stop; true once it is terminating or
/// already reaped. Failures are recorded against the worker's call.
async fn signal_stop(
    call: &ToolCallId,
    process: &Process,
    deadline: tokio::time::Instant,
    failures: &mut Vec<WorkerStopError>,
) -> bool {
    match tokio::time::timeout_at(deadline, process.child.lock()).await {
        Ok(mut child) => match child.start_kill() {
            Ok(()) => true,
            Err(error) => match child.try_wait() {
                // A concurrent reap may have collected this child
                // after the registry snapshot, before we took its lock.
                Ok(Some(_)) => true,
                status => {
                    failures.push(WorkerStopError::Child {
                        call: call.as_str().to_owned(),
                        source: StopChildError::Signal(error),
                    });
                    if let Err(error) = status {
                        failures.push(WorkerStopError::Child {
                            call: call.as_str().to_owned(),
                            source: StopChildError::Observe(error),
                        });
                    }
                    false
                }
            },
        },
        Err(error) => {
            failures.push(WorkerStopError::Child {
                call: call.as_str().to_owned(),
                source: StopChildError::SignalTimeout(error),
            });
            false
        }
    }
}

/// Wait for one signalled worker to exit, drain its nested jobs and its
/// process tree, recording every failure before `deadline`.
async fn drain_stopped(
    call: &str,
    process: &Process,
    deadline: tokio::time::Instant,
    failures: &mut Vec<WorkerStopError>,
) {
    let (waited, drained) = tokio::join!(
        tokio::time::timeout_at(deadline, async {
            let mut child = process.child.lock().await;
            child.wait().await
        }),
        tokio::time::timeout_at(deadline, async {
            let mut jobs = process.jobs.lock().await;
            jobs.abort_all();
            while let Some(result) = jobs.join_next().await {
                match result {
                    Err(error) if !error.is_cancelled() => {
                        failures.push(WorkerStopError::Child {
                            call: call.to_owned(),
                            source: StopChildError::Nested(error),
                        });
                    }
                    _ => {}
                }
            }
        }),
    );
    match waited {
        Ok(Ok(_)) => match tokio::time::timeout_at(deadline, process.settle_tree(deadline)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => failures.push(WorkerStopError::Child {
                call: call.to_owned(),
                source: StopChildError::Tree(error),
            }),
            Err(error) => failures.push(WorkerStopError::Child {
                call: call.to_owned(),
                source: StopChildError::TreeTimeout(error),
            }),
        },
        Ok(Err(error)) => {
            failures.push(WorkerStopError::Child {
                call: call.to_owned(),
                source: StopChildError::Wait(error),
            });
        }
        Err(error) => failures.push(WorkerStopError::Child {
            call: call.to_owned(),
            source: StopChildError::WaitTimeout(error),
        }),
    }
    if let Err(error) = drained {
        failures.push(WorkerStopError::Child {
            call: call.to_owned(),
            source: StopChildError::NestedTimeout(error),
        });
    }
}

#[derive(Debug)]
pub(in crate::tools) struct Workers {
    registry: Arc<WorkerRegistry>,
    session: SessionId,
    owned: Mutex<std::collections::BTreeSet<ToolCallId>>,
}

impl Workers {
    pub(in crate::tools) fn new(registry: Arc<WorkerRegistry>, session: SessionId) -> Self {
        Self {
            registry,
            session,
            owned: Mutex::new(std::collections::BTreeSet::new()),
        }
    }
    fn spawn(
        &self,
        call: &ToolCallId,
    ) -> Result<(ChildStdin, ChildStdout, Jobs), ToolFailureReason> {
        let key = (self.session.clone(), call.clone());
        let mut children = lock(&self.registry.children);
        if children.len() >= 3 || children.contains_key(&key) {
            return Err(ToolFailureReason::InfrastructureFailed);
        }
        let executable =
            std::env::current_exe().map_err(|_| ToolFailureReason::InfrastructureFailed)?;
        let mut command = Command::new(executable);
        command
            .arg(codemode::WORKER_ARGUMENT)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            if let Some(root) = std::env::var_os("SystemRoot") {
                command.env("SystemRoot", root);
            }
            command.creation_flags(0x0800_0000);
        }
        let group =
            processkit::ProcessGroup::new().map_err(|_| ToolFailureReason::InfrastructureFailed)?;
        // On Windows the group's own spawn resets the creation flags to
        // CREATE_SUSPENDED alone, dropping CREATE_NO_WINDOW. The worker starts
        // nothing until it reads its first request, written only after this
        // returns, so joining the job once spawned leaves nothing outside it.
        #[cfg(windows)]
        let mut child = {
            let child = command
                .spawn()
                .map_err(|_| ToolFailureReason::InfrastructureFailed)?;
            group
                .adopt(&child)
                .map_err(|_| ToolFailureReason::InfrastructureFailed)?;
            child
        };
        #[cfg(not(windows))]
        let mut child = group
            .spawn(command)
            .map_err(|_| ToolFailureReason::InfrastructureFailed)?;
        let pipes = child.stdin.take().zip(child.stdout.take());
        let jobs = Arc::new(tokio::sync::Mutex::new(JoinSet::new()));
        children.insert(
            key,
            Process {
                child: Arc::new(tokio::sync::Mutex::new(child)),
                jobs: Arc::clone(&jobs),
                group: Arc::new(group),
            },
        );
        lock(&self.owned).insert(call.clone());
        pipes
            .map(|(input, output)| (input, output, jobs))
            .ok_or(ToolFailureReason::EffectUnknown)
    }

    async fn reap(&self, call: &ToolCallId, kill: bool) -> Option<bool> {
        let key = (self.session.clone(), call.clone());
        let process = lock(&self.registry.children).get(&key).cloned();
        let Some(process) = process else {
            return Some(true);
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let result = tokio::time::timeout_at(deadline, async {
            let mut jobs = process.jobs.lock().await;
            jobs.abort_all();
            while jobs.join_next().await.is_some() {}
            drop(jobs);
            let mut child = process.child.lock().await;
            if kill {
                let _kill = child.start_kill();
            }
            let status = child.wait().await.map_err(StopChildError::Wait)?;
            drop(child);
            process
                .settle_tree(deadline)
                .await
                .map_err(StopChildError::Tree)?;
            Ok::<_, StopChildError>(status)
        })
        .await;
        if let Ok(Ok(status)) = result {
            lock(&self.registry.children).remove(&key);
            lock(&self.owned).remove(call);
            Some(status.success())
        } else {
            None
        }
    }

    pub(in crate::tools) async fn settle(&self) -> bool {
        let calls: Vec<_> = lock(&self.owned).iter().cloned().collect();
        let mut complete = true;
        for call in calls {
            complete &= self.reap(&call, true).await.is_some();
        }
        complete
    }
}

pub(in crate::tools) async fn run(
    request: ExecuteRequest,
    nested: grapt_runtime::NestedTools,
    call: ToolCallId,
    workers: Arc<Workers>,
    ids: Arc<OsRandomIds>,
    store: Arc<FilesystemArtifactStore>,
) -> Result<Vec<u8>, mcp_call::EffectFailure> {
    let (mut input, mut output, jobs) = match workers.spawn(&call) {
        Ok(pipes) => pipes,
        Err(reason) => return Err(failure(reason, "CodeMode worker could not start")),
    };
    let result = async {
        let startup = grapt_extensions::mcp::nested_startup::NestedStartups::default();
        let clock = grapt_mcp::client::HumanWait::default();
        let deadline = clock.deadline(Duration::from_secs(30))?;
        let running = deadline.timeout(exchange(
            &request,
            &nested,
            &ids,
            &store,
            &jobs,
            &startup,
            (&mut input, &mut output),
        ));
        tokio::pin!(running);
        let mut human_pause = None;
        loop {
            tokio::select! {
                result = &mut running => break result,
                () = tokio::time::sleep(Duration::from_millis(50)) => {
                    // Ordinary host work and tool-form waits retain the guest's
                    // execution cap. Only startup owned/joined by this VM's
                    // active nested MCP calls excludes bounded human time.
                    let waiting = startup.is_waiting()?;
                    if waiting && human_pause.is_none() {
                        human_pause = Some(clock.enter()?);
                    } else if !waiting {
                        human_pause = None;
                    }
                    if clock.paused_elapsed() >= Duration::from_secs(600) {
                        break Err(grapt_mcp::client::HttpError::TimedOut);
                    }
                }
            }
        }
    }
    .await;
    drop(input);
    drop(output);
    let kill = !matches!(result, Ok(Ok(_)));
    match workers.reap(&call, kill).await {
        None => {
            return Err(failure(
                ToolFailureReason::EffectUnknown,
                "CodeMode worker settlement is unknown",
            ))
        }
        Some(false) if !kill => {
            return Err(failure(
                ToolFailureReason::EffectFailed,
                "CodeMode worker exited unsuccessfully",
            ))
        }
        Some(_) => {}
    }
    match result {
        Ok(Ok(GuestResult::Completed { value })) => {
            let encoded = match value {
                None => Ok(b"undefined".to_vec()),
                Some(serde_json::Value::String(text))
                    if text.len() <= codemode::OUTPUT_BYTES =>
                {
                    Ok(text.into_bytes())
                }
                Some(value) => codemode::bounded_json(&value, codemode::OUTPUT_BYTES),
            };
            encoded.map_err(|_| {
                failure(
                    ToolFailureReason::CaptureFailed,
                    "CodeMode result exceeded its output bound",
                )
            })
        }
        Ok(Err(reason)) => Err(failure(reason, "CodeMode host exchange failed")),
        Ok(Ok(GuestResult::Failed { reason: codemode::GuestFailure::ApprovalUnavailable, .. })) => Err(failure(
            ToolFailureReason::ApprovalUnavailable,
            "approval unavailable (headless): no matching approver is attached; no effect ran for the refused call",
        )),
        Ok(Ok(GuestResult::Failed { reason, detail, nested_failure })) => Err(failure(
            ToolFailureReason::EffectFailed,
            crate::tools::codemode_failure::capture(reason, nested_failure, detail.as_deref()),
        )),
        Err(_) => Err(failure(
            ToolFailureReason::EffectUnknown,
            "CodeMode execution timed out",
        )),
    }
}

fn failure(reason: ToolFailureReason, detail: impl Into<String>) -> mcp_call::EffectFailure {
    mcp_call::EffectFailure::new(reason, detail.into())
}

#[cfg(test)]
mod settle_tests {
    use super::*;

    fn soon() -> tokio::time::Instant {
        tokio::time::Instant::now() + Duration::from_millis(60)
    }

    #[tokio::test]
    async fn a_tree_not_observed_empty_is_never_reported_settled() {
        let survivors = confirm_empty(Some(1), soon(), || Ok(Some(1))).await;
        assert!(
            survivors.is_err_and(|reason| reason.to_string().contains("1 process tree members"))
        );
        let unreadable = confirm_empty(None, soon(), || Ok(None)).await;
        assert!(unreadable.is_err_and(|reason| reason.to_string().contains("unreadable")));
    }

    #[tokio::test]
    async fn a_tree_that_empties_before_the_deadline_settles() {
        let mut reads = [Some(2), None, Some(0)].into_iter();
        let drained = confirm_empty(Some(3), soon(), || Ok(reads.next().flatten())).await;
        assert!(drained.is_ok());
    }

    /// The waits shrink toward the deadline, so a tree that empties inside
    /// the final poll interval still settles.
    #[tokio::test(start_paused = true)]
    async fn emptying_inside_the_last_interval_settles() {
        let start = tokio::time::Instant::now();
        let deadline = start + Duration::from_millis(17);
        let empty_at = start + Duration::from_millis(13);
        let drained = confirm_empty(Some(1), deadline, || {
            Ok(Some(usize::from(tokio::time::Instant::now() < empty_at)))
        })
        .await;
        assert!(drained.is_ok());
    }

    /// A wake that lands past the deadline never confirms, even if the tree
    /// would by then read empty.
    #[tokio::test(start_paused = true)]
    async fn a_wake_past_the_deadline_never_confirms() {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(17);
        // The poll's wake is delayed past the deadline by a stalled runtime.
        let late = confirm_empty(Some(1), deadline, || Ok(Some(0)));
        let stall = tokio::time::advance(Duration::from_millis(30));
        let (late, ()) = tokio::join!(late, stall);
        assert!(
            late.is_err(),
            "a late wake confirmed an empty tree: {late:?}"
        );
    }
}

#[derive(Debug, thiserror::Error)]
enum TreeError {
    #[error("process tree did not drain: {0}")]
    Stop(#[source] processkit::Error),
    #[error("process tree was seen empty only after its deadline")]
    ObservedEmptyTooLate,
    #[error("{0} process tree members survived the stop")]
    Survivors(usize),
    #[error("process tree membership is unreadable; it may not have drained")]
    NoInventory,
    #[error("process tree membership is unreadable; it may not have drained")]
    UnreadableInventory(#[source] processkit::Error),
}

#[derive(Debug, thiserror::Error)]
enum StopChildError {
    #[error("start_kill failed: {0}")]
    Signal(#[source] std::io::Error),
    #[error("try_wait failed: {0}")]
    Observe(#[source] std::io::Error),
    #[error("wait failed: {0}")]
    Wait(#[source] std::io::Error),
    #[error("nested job failed: {0}")]
    Nested(#[source] tokio::task::JoinError),
    #[error("{0}")]
    Tree(#[source] TreeError),
    #[error("timed out acquiring child for termination")]
    SignalTimeout(#[source] tokio::time::error::Elapsed),
    #[error("timed out draining its process tree")]
    TreeTimeout(#[source] tokio::time::error::Elapsed),
    #[error("timed out acquiring child or waiting for exit")]
    WaitTimeout(#[source] tokio::time::error::Elapsed),
    #[error("timed out acquiring or draining nested jobs")]
    NestedTimeout(#[source] tokio::time::error::Elapsed),
}

#[derive(Debug, thiserror::Error)]
enum WorkerStopError {
    #[error("CodeMode registry lock timed out; workers remain retained for a session stop retry")]
    RegistryTimeout(#[source] tokio::time::error::Elapsed),
    #[error("CodeMode workers remain registered for this session; retry session stop")]
    StillRegistered,
    #[error("CodeMode worker {call}: {source}")]
    Child {
        call: String,
        #[source]
        source: StopChildError,
    },
}

#[derive(Debug)]
pub(crate) struct WorkerStopErrors(Vec<WorkerStopError>);

impl std::fmt::Display for WorkerStopErrors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (index, failure) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str("; ")?;
            }
            write!(f, "{failure}")?;
        }
        Ok(())
    }
}

impl std::error::Error for WorkerStopErrors {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.first().map(|failure| failure as _)
    }
}
