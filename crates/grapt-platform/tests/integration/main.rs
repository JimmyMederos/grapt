//! Share one link for this crate's integration tests.
//! Source files stay in place so their relative fixtures and paths survive.

#[path = "../../../../test-support/tmp_guard.rs"]
mod tmp_guard;

#[path = "../aws_credential_owner.rs"]
mod aws_credential_owner;
#[path = "../connection_startup.rs"]
mod connection_startup;
#[path = "../google_adc_bootstrap.rs"]
mod google_adc_bootstrap;
#[path = "../platform_vertical.rs"]
mod platform_vertical;

/// The libtest path of test `name` in the module whose `module_path!()` is
/// `module`, for a test that re-runs itself in a child process.
pub(crate) fn exact(module: &str, name: &str) -> String {
    let path = module.split_once("::").map_or(module, |(_, path)| path);
    format!("{path}::{name}")
}
