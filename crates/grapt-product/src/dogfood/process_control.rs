//! Shared process cancellation, ownership and cleanup receipts.
mod control;
#[cfg(target_os = "linux")]
pub(super) use control::SandboxSettleError;
pub(super) use control::{CleanupResult, ShellCleanup, ShellCleanupError, ShellControl};
#[cfg(target_os = "linux")]
pub(super) mod linux;
#[cfg(any(target_os = "macos", all(test, target_os = "linux")))]
pub(super) mod macos;
mod owners;
pub(super) use owners::{
    ShellOwners, ShellRunError, ShellStopError, GLOBAL_RESOURCES, SESSION_RESOURCES,
};
