//! Aggregate supervisor-wide containment for every bridge process.

use super::*;
use crate::supervisor::budget::ProcessBudgetSlot;

/// Aggregate containment for every bridge process of one supervisor: hard,
/// kernel-enforced on Linux and Windows; watchdog-enforced on macOS.
pub(in crate::supervisor) struct AggregateContainment {
    #[cfg(target_os = "linux")]
    pub(super) slice: String,
    #[cfg(windows)]
    pub(super) group: processkit::ProcessGroup,
    #[cfg(windows)]
    pub(super) cpu_cores: f64,
    #[cfg(target_os = "macos")]
    pub(super) watchdog: super::macos::Supervision,
}

impl core::fmt::Debug for AggregateContainment {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("AggregateContainment")
            .finish_non_exhaustive()
    }
}

#[cfg(target_os = "linux")]
static NEXT_SLICE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl AggregateContainment {
    #[cfg(target_os = "linux")]
    pub(in crate::supervisor) fn establish(
        budget: SupervisorBudget,
        _recovery: &crate::supervisor::RecoveryJournal,
        _reap: Duration,
    ) -> Result<Self, PluginError> {
        let sequence = NEXT_SLICE_ID
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |value| {
                value.checked_add(1)
            })
            .map_err(|_| PluginError::Runtime("plugin slice identity overflowed".to_owned()))?;
        let slice = format!("secode_plugins_{}_{sequence}.slice", std::process::id());
        super::linux::configure_slice(&slice, budget)?;
        Ok(Self { slice })
    }

    #[cfg(windows)]
    pub(in crate::supervisor) fn establish(
        budget: SupervisorBudget,
        _recovery: &crate::supervisor::RecoveryJournal,
        _reap: Duration,
    ) -> Result<Self, PluginError> {
        let processes = u32::from(budget.tasks);
        let cpu_cores = f64::from(budget.cpu_percent) / 100.0;
        let group = processkit::ProcessGroup::with_options(
            processkit::ProcessGroupOptions::default()
                .max_memory(budget.rss_bytes)
                .max_processes(processes)
                .cpu_quota(cpu_cores),
        )
        .map_err(|error| PluginError::Spawn(error.to_string()))?;
        Ok(Self { group, cpu_cores })
    }

    /// macOS has no kernel boundary for a process tree: the aggregate is
    /// one watchdog over every bridge (see `process::tree`).
    /// macOS also reclaims a crashed predecessor's launches first, from the
    /// recovery journal (SC-MAC-02b).
    #[cfg(target_os = "macos")]
    pub(in crate::supervisor) fn establish(
        budget: SupervisorBudget,
        recovery: &crate::supervisor::RecoveryJournal,
        reap: Duration,
    ) -> Result<Self, PluginError> {
        Ok(Self {
            watchdog: super::macos::Supervision::establish(budget, recovery, reap)?,
        })
    }

    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    pub(in crate::supervisor) fn establish(
        _budget: SupervisorBudget,
        _recovery: &crate::supervisor::RecoveryJournal,
        _reap: Duration,
    ) -> Result<Self, PluginError> {
        Err(PluginError::Runtime(super::UNSUPPORTED_PLATFORM.to_owned()))
    }
}

impl AggregateContainment {
    /// A start failed: its admission stays charged while any child it left
    /// unreaped is still owned (macOS); otherwise the admission is released.
    pub(in crate::supervisor) fn settle_failed_start(
        &self,
        instance: u64,
        admission: ProcessBudgetSlot,
    ) {
        #[cfg(target_os = "macos")]
        let admission = self.watchdog.stranded.charge(instance, admission);
        #[cfg(not(target_os = "macos"))]
        let _ = instance;
        drop(admission);
    }
}

impl Drop for AggregateContainment {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        super::linux::stop_slice(&self.slice);
        #[cfg(windows)]
        {
            let _ = self.group.kill_all();
        }
    }
}
