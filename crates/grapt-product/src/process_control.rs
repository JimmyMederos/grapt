//! Shared process cancellation, ownership and cleanup receipts.
mod control;
#[cfg(target_os = "linux")]
pub(crate) use control::SandboxSettleError;
pub(crate) use control::{CleanupResult, ShellCleanup, ShellCleanupError, ShellControl};
#[cfg(target_os = "linux")]
pub(crate) mod linux;
#[cfg(any(target_os = "macos", all(test, target_os = "linux")))]
pub(crate) mod macos;
mod owners;
pub(crate) use owners::{
    ShellOwners, ShellRunError, ShellStopError, BACKGROUND_RESOURCES, GLOBAL_RESOURCES,
    SESSION_RESOURCES,
};
