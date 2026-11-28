//! Cancellation and the cleanup receipt for a single process.
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use grapt_runtime::ToolCancellation;
use grapt_tools_local::terminal::stop::STOP_SETTLE_BOUND;

pub(in crate::dogfood) struct ShellControl {
    pub(in crate::dogfood) observed_ms: Option<u64>,
    pub(in crate::dogfood) cancellation: ToolCancellation,
    pub(in crate::dogfood) cleanup: ShellCleanup,
}

/// Separate process settlement from the command's success or cancellation.
#[derive(Clone)]
pub(in crate::dogfood) struct ShellCleanup(Arc<Mutex<Option<Result<(), String>>>>);

impl Default for ShellCleanup {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Some(Ok(())))))
    }
}

impl ShellCleanup {
    pub(in crate::dogfood) fn started(&self) {
        *lock(&self.0) = None;
    }

    pub(in crate::dogfood) fn settled(&self, result: Result<(), String>) {
        *lock(&self.0) = Some(result);
    }

    pub(in crate::dogfood) fn pending(&self) -> bool {
        lock(&self.0).is_none()
    }

    pub(in crate::dogfood) fn result(&self) -> Result<(), String> {
        lock(&self.0)
            .clone()
            .unwrap_or_else(|| Err("shell cleanup has not settled".into()))
    }

    pub(in crate::dogfood) async fn failed_spawn(
        &self,
        group: &processkit::ProcessGroup,
        error: &processkit::Error,
    ) -> Result<(), String> {
        let cleanup = async {
            let terminated = group.kill_all().map_err(|error| {
                format!("failed launch group termination failed: {error}")
            });
            let deadline = tokio::time::Instant::now() + STOP_SETTLE_BOUND;
            loop {
                let empty = match group.mechanism() {
                    processkit::Mechanism::CgroupV2 | processkit::Mechanism::ProcessReaper => group
                        .members()
                        .map_err(|error| format!("failed launch tree census failed: {error}"))?
                        .is_empty(),
                    #[cfg(windows)]
                    processkit::Mechanism::JobObject => group
                        .members_info()
                        .map_err(|error| format!("failed launch job census failed: {error}"))?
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
                            return Err("failed launch has no reserved group leader; cleanup is unconfirmed".into());
                        }
                        group
                            .members()
                            .map_err(|error| format!("failed launch group census failed: {error}"))?
                            .is_empty()
                    }
                    _ => return Err("failed launch has no supported group exit witness; cleanup is unconfirmed".into()),
                };
                if empty {
                    return terminated;
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err("failed launch group did not exit within the cleanup bound".into());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        .await;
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
