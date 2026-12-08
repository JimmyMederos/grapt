//! Cancellation and the cleanup receipt for a single process.
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::tools_local::terminal::STOP_SETTLE_BOUND;
use grapt_runtime::ToolCancellation;

pub(in crate::dogfood) struct ShellControl {
    pub(in crate::dogfood) observed_ms: Option<u64>,
    pub(in crate::dogfood) cancellation: ToolCancellation,
    pub(in crate::dogfood) cleanup: ShellCleanup,
}

#[cfg(target_os = "linux")]
#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum SandboxSettleError {
    #[error("sandbox target cleanup task: {0}")]
    Join(#[source] tokio::task::JoinError),
    #[error("sandbox target cleanup did not finish within the settle bound")]
    Timeout(#[source] tokio::time::error::Elapsed),
    #[error("{0}")]
    Targets(#[source] grapt_sandbox::SandboxError),
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum ShellCleanupError {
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
    UncontainedLaunch(#[source] Arc<std::io::Error>),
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
    RootWait(#[source] Arc<std::io::Error>),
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
    LinuxCensus(#[source] super::linux::LinuxCensusError),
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
    OutputDrain(#[source] Arc<std::io::Error>),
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

pub(in crate::dogfood) type CleanupResult = Result<(), Arc<ShellCleanupError>>;

/// Separate process settlement from the command's success or cancellation.
#[derive(Clone)]
pub(in crate::dogfood) struct ShellCleanup(Arc<Mutex<Option<CleanupResult>>>);

impl Default for ShellCleanup {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Some(Ok(())))))
    }
}

impl ShellCleanup {
    pub(in crate::dogfood) fn started(&self) {
        *lock(&self.0) = None;
    }

    pub(in crate::dogfood) fn settled(&self, result: CleanupResult) {
        *lock(&self.0) = Some(result);
    }

    pub(in crate::dogfood) fn pending(&self) -> bool {
        lock(&self.0).is_none()
    }

    pub(in crate::dogfood) fn result(&self) -> CleanupResult {
        lock(&self.0)
            .clone()
            .unwrap_or_else(|| Err(Arc::new(ShellCleanupError::Unsettled)))
    }

    pub(in crate::dogfood) async fn failed_spawn(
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
                        // A missing executable fails before user code runs, and
                        // POSIX spawn waits for the failed child. Only then can
                        // this fresh group's empty tracked set witness no work.
                        if !matches!(
                            error.reason(),
                            processkit::ErrorReason::Spawn { source, .. }
                                if source.kind() == std::io::ErrorKind::NotFound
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

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
