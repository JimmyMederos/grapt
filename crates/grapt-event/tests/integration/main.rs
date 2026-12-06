//! Share one link for this crate's integration tests.
//! Source files stay in place so their relative fixtures and paths survive.

#[path = "../fixture_root.rs"]
mod fixture_root;
#[path = "../kind_fixture.rs"]
mod kind_fixture;
#[path = "../mail_progress.rs"]
mod mail_progress;
#[path = "../rust_native_envelope_grid.rs"]
mod rust_native_envelope_grid;
#[path = "../summary_restart_adversary.rs"]
mod summary_restart_adversary;

/// The libtest path of test `name` in the module whose `module_path!()` is
/// `module`, for a test that re-runs itself in a child process.
pub(crate) fn exact(module: &str, name: &str) -> String {
    let path = module.split_once("::").map_or(module, |(_, path)| path);
    format!("{path}::{name}")
}
