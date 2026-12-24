//! Cancellation and the cleanup receipt for a single process.
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use grapt_runtime::ToolCancellation;
use grapt_tools::local::terminal::STOP_SETTLE_BOUND;

pub(crate) struct ShellControl {
    pub(crate) observed_ms: Option<u64>,
    pub(crate) cancellation: ToolCancellation,
    pub(crate) cleanup: ShellCleanup,
}

#[cfg(target_os = "linux")]
pub(crate) use grapt_sandbox::posix::SandboxSettleError;

#[cfg(target_os = "linux")]
#[derive(Debug, thiserror::Error)]
pub(crate) enum LinuxCensusError {
    #[error("terminal process-group census capacity deadline exceeded")]
    CapacityDeadline(#[source] tokio::time::error::Elapsed),
    #[error("terminal process-group census capacity is unavailable")]
    CapacityUnavailable(#[source] tokio::sync::AcquireError),
    #[error("terminal process-group census capacity is unavailable")]
    CapacityClosed(#[source] tokio::sync::TryAcquireError),
    #[error("terminal process-group cleanup exceeded its observation deadline")]
    ObservationTimeout(#[source] tokio::time::error::Elapsed),
    #[error("terminal process-group census worker did not return a result")]
    WorkerLost(#[source] tokio::sync::oneshot::error::RecvError),
    #[error("terminal process-group census worker did not return a result")]
    WorkerClosed(#[source] tokio::sync::oneshot::error::TryRecvError),
    #[error("terminal process group exceeds platform identity bounds")]
    GroupBounds(#[source] std::num::TryFromIntError),
    #[error("terminal group observation requires a private positive group")]
    NonPrivateGroup,
    #[error("terminal process-group census omitted the reserved leader")]
    MissingLeader,
    #[error("terminal process-group leader no longer owns its reserved group")]
    LeaderGroupChanged,
    #[error("terminal process-group census unavailable: {0}")]
    CensusUnavailable(#[source] std::io::Error),
    #[error("terminal process-group census exceeds 65536 entries")]
    TooManyEntries,
    #[error("terminal process-group census entry failed: {0}")]
    Entry(#[source] std::io::Error),
    #[error("terminal process-group reserved leader identity changed")]
    LeaderIdentityChanged,
    #[error("terminal process-group cleanup exceeded its observation deadline")]
    ObservationDeadline,
    #[error("terminal session member has an invalid PID")]
    InvalidMemberPid,
    #[error("terminal session member PID {pid} could not be pinned for cleanup: {source}")]
    PinMember {
        pid: i32,
        #[source]
        source: rustix::io::Errno,
    },
    #[error("terminal process-group census signal permission was revoked")]
    SignalRevoked,
    #[error("terminal session member PID {pid} termination failed: {source}")]
    SignalMember {
        pid: i32,
        #[source]
        source: rustix::io::Errno,
    },
    #[error("terminal process-group stat for PID {pid} could not be read: {source}")]
    ReadStat {
        pid: i32,
        #[source]
        source: std::io::Error,
    },
    #[error("terminal process-group stat exceeds 8192 bytes")]
    StatTooLarge,
    #[error("terminal process-group stat identity does not match its entry")]
    StatIdentityMismatch,
    #[error("terminal process-group stat contains an invalid identity")]
    StatInvalidIdentity,
    #[error("terminal process-group stat contains an invalid identity")]
    StatIdentityEncoding(#[source] std::str::Utf8Error),
    #[error("terminal process-group stat contains an invalid identity")]
    StatIdentityNumber(#[source] std::num::ParseIntError),
    #[error("terminal process-group stat has no command delimiter")]
    StatMissingCommand,
    #[error("terminal process-group stat has no closing command delimiter")]
    StatUnclosedCommand,
    #[error("terminal process-group stat has malformed command delimiters")]
    StatMalformedCommand,
    #[error("terminal process-group stat has an invalid task state")]
    StatInvalidState,
    #[error("terminal process-group stat has no parent")]
    StatMissingParent,
    #[error("terminal process-group stat has no group")]
    StatMissingGroup,
    #[error("terminal process-group stat has no session")]
    StatMissingSession,
    #[error("terminal process-group stat has no thread count")]
    StatMissingThreads,
    #[error("terminal process-group stat has an invalid thread count")]
    StatInvalidThreads,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ShellCleanupError {
    #[error("shell cleanup has not settled")]
    Unsettled,
    #[error("failed launch group termination failed: {0}")]
    FailedLaunchTermination(#[source] processkit::Error),
    #[error("failed launch tree census failed: {0}")]
    FailedLaunchTreeCensus(#[source] processkit::Error),
    #[cfg(windows)]
    #[error("failed launch job census failed: {0}")]
    FailedLaunchJobCensus(#[source] processkit::Error),
    #[error("failed launch group census failed: {0}")]
    FailedLaunchGroupCensus(#[source] processkit::Error),
    #[error("failed launch has no reserved group leader; cleanup is unconfirmed")]
    NoReservedLeader,
    #[error("failed launch has no supported group exit witness; cleanup is unconfirmed")]
    NoExitWitness,
    #[error("failed launch group did not exit within the cleanup bound")]
    FailedLaunchDeadline,
    #[cfg(not(windows))]
    #[error("shell containment is unavailable; failed launch cleanup is unconfirmed")]
    UncontainedLaunch(#[source] std::io::Error),
    #[cfg(not(windows))]
    #[error("{0}")]
    GroupKill(#[source] processkit::Error),
    #[cfg(not(windows))]
    #[error("{0}")]
    RootKill(#[source] std::io::Error),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[error("shell containment is unavailable; descendant cleanup cannot be confirmed")]
    ShellContainmentMissing,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[error("shell cgroup census failed: {0}")]
    ShellCgroupCensus(#[source] processkit::Error),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[error("shell group leader identity is unavailable")]
    ShellLeaderMissing,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[error("shell containment has no supported exit witness")]
    ShellWitnessMissing,
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    #[error("shell descendant exit confirmation is unavailable on this platform")]
    ShellConfirmationUnavailable,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[error("shell descendants did not exit within the cleanup bound")]
    ShellDescendantTimeout,
    #[error("shell root wait failed: {0}")]
    RootWait(#[source] std::io::Error),
    #[cfg(not(windows))]
    #[error("shell root wait failed: shell root reap was not confirmed")]
    ShellReapTimeout(#[source] tokio::time::error::Elapsed),
    #[cfg(windows)]
    #[error("shell root exit was not confirmed")]
    WindowsRootTimeout(#[source] tokio::time::error::Elapsed),
    #[cfg(target_os = "linux")]
    #[error("{0}")]
    SandboxSettle(#[source] SandboxSettleError),
    #[cfg(target_os = "linux")]
    #[error("{0}")]
    LinuxCensus(#[source] LinuxCensusError),
    #[cfg(target_os = "macos")]
    #[error("{0}")]
    MacCensus(#[source] super::macos::MacCensusError),
    #[cfg(windows)]
    #[error("terminal job cleanup failed: {0}")]
    JobTermination(#[source] std::io::Error),
    #[cfg(windows)]
    #[error("terminal job exit observation failed: {0}")]
    JobObservation(#[source] win32job::JobError),
    #[cfg(windows)]
    #[error("terminal job still had {active} active process(es) {} ms after termination; its capacity stays reserved", .bound.as_millis())]
    JobMembersRemain { active: usize, bound: Duration },
    #[error("shell output drain failed: {0}")]
    OutputDrain(#[source] std::io::Error),
    #[error("shell output pipes did not drain within the cleanup grace period")]
    OutputDrainTimeout,
    #[error("configured helper termination failed; descendants may still be running")]
    HelperTermination(#[source] processkit::Error),
    #[error("configured helper cleanup could not confirm leader exit")]
    HelperReapTimeout(#[source] tokio::time::error::Elapsed),
    #[error("configured helper leader reap failed")]
    HelperReap(#[source] std::io::Error),
    #[error("configured helper tree census failed: {0}")]
    HelperTreeCensus(#[source] processkit::Error),
    #[cfg(windows)]
    #[error("configured helper job census failed: {0}")]
    HelperJobCensus(#[source] processkit::Error),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[error("configured helper group leader identity is unavailable")]
    HelperLeaderMissing,
    #[error("configured helper cleanup has no whole-tree exit witness on this platform; cleanup is unconfirmed")]
    HelperWitnessMissing,
    #[error("configured helper descendants did not exit within the cleanup bound")]
    HelperDescendantTimeout,
}

pub(crate) type CleanupResult = Result<(), Arc<ShellCleanupError>>;

type PipeDrain = std::pin::Pin<Box<dyn std::future::Future<Output = CleanupResult> + Send>>;

enum Receipt {
    Running,
    Draining(Option<PipeDrain>),
    Settled(CleanupResult),
}

/// Separate process settlement from the command's success or cancellation.
#[derive(Clone)]
pub(crate) struct ShellCleanup(Arc<Mutex<Receipt>>);

impl Default for ShellCleanup {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Receipt::Settled(Ok(())))))
    }
}

impl ShellCleanup {
    pub(crate) fn started(&self) {
        *lock(&self.0) = Receipt::Running;
    }

    pub(crate) fn settled(&self, result: CleanupResult) {
        *lock(&self.0) = Receipt::Settled(result);
    }

    pub(crate) fn needs_stop(&self) -> bool {
        matches!(*lock(&self.0), Receipt::Running)
    }

    pub(crate) fn draining(
        &self,
        drain: impl std::future::Future<Output = CleanupResult> + Send + 'static,
    ) {
        *lock(&self.0) = Receipt::Draining(Some(Box::pin(drain)));
    }

    pub(crate) fn result(&self) -> CleanupResult {
        match &*lock(&self.0) {
            Receipt::Settled(result) => result.clone(),
            Receipt::Running | Receipt::Draining(_) => Err(Arc::new(ShellCleanupError::Unsettled)),
        }
    }

    /// Only the registered owner takes the drain, after replying to its caller.
    pub(super) fn take_drain(&self) -> Option<PipeDrain> {
        match &mut *lock(&self.0) {
            Receipt::Draining(drain) => drain.take(),
            Receipt::Running | Receipt::Settled(_) => None,
        }
    }

    pub(crate) async fn failed_spawn(
        &self,
        group: &processkit::ProcessGroup,
        error: &processkit::Error,
    ) -> CleanupResult {
        let cleanup = async {
            let terminated = group
                .kill_all()
                .map_err(ShellCleanupError::FailedLaunchTermination);
            let deadline = tokio::time::Instant::now() + STOP_SETTLE_BOUND;
            loop {
                let empty = match group.mechanism() {
                    processkit::Mechanism::CgroupV2 | processkit::Mechanism::ProcessReaper => group
                        .members()
                        .map_err(ShellCleanupError::FailedLaunchTreeCensus)?
                        .is_empty(),
                    #[cfg(windows)]
                    processkit::Mechanism::JobObject => group
                        .members_info()
                        .map_err(ShellCleanupError::FailedLaunchJobCensus)?
                        .is_empty(),
                    processkit::Mechanism::ProcessGroup => {
                        // POSIX reports exec refusal before user code runs and
                        // reaps the failed child. An empty group alone cannot
                        // establish that for arbitrary post-spawn I/O errors.
                        if !matches!(
                            error.reason(),
                            processkit::ErrorReason::Spawn { source, .. }
                                if exec_refused(source)
                        ) {
                            return Err(ShellCleanupError::NoReservedLeader);
                        }
                        group
                            .members()
                            .map_err(ShellCleanupError::FailedLaunchGroupCensus)?
                            .is_empty()
                    }
                    _ => return Err(ShellCleanupError::NoExitWitness),
                };
                if empty {
                    return terminated;
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(ShellCleanupError::FailedLaunchDeadline);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        .await
        .map_err(Arc::new);
        self.settled(cleanup.clone());
        cleanup
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Only failures attributable to path resolution or exec itself prove
/// non-launch. In particular, leave ambiguous pipe/registration errors held.
fn exec_refused(source: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    #[cfg(unix)]
    if source.raw_os_error() == Some(nix::libc::ENOEXEC) {
        return true;
    }
    matches!(
        source.kind(),
        ErrorKind::NotFound
            | ErrorKind::PermissionDenied
            | ErrorKind::NotADirectory
            | ErrorKind::ExecutableFileBusy
            | ErrorKind::ArgumentListTooLong
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn cleanup_exposes_the_original_io_error() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let missing = directory.path().join("missing");
        let io_error = || -> std::io::Result<std::io::Error> {
            match std::fs::File::open(&missing) {
                Err(error) => Ok(error),
                Ok(_) => Err(std::io::Error::other("missing fixture unexpectedly exists")),
            }
        };
        let raw = io_error()?.raw_os_error();
        assert!(raw.is_some());
        let cleanup_errors = [
            ShellCleanupError::RootWait(io_error()?),
            ShellCleanupError::OutputDrain(io_error()?),
            #[cfg(not(windows))]
            ShellCleanupError::UncontainedLaunch(io_error()?),
        ];
        for cleanup in cleanup_errors {
            let source = cleanup
                .source()
                .and_then(|error| error.downcast_ref::<std::io::Error>());
            assert_eq!(source.and_then(std::io::Error::raw_os_error), raw);
        }
        Ok(())
    }
}
