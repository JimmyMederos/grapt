//! Child-process entry points for terminal and sandbox adapters.
#[cfg(target_os = "linux")]
pub(crate) use super::tools::sandbox::posix::helper_main as sandbox_helper_main;
pub(crate) use super::tools::sandbox::preflight as sandbox_policy_preflight;
#[cfg(windows)]
pub(crate) use super::tools::shim_main as terminal_shim_main;
