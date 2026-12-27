//! Share one link for this crate's integration tests.
//! Source files stay in place so their relative fixtures and paths survive.

#[path = "../../../../test-support/tmp_guard.rs"]
mod tmp_guard;

mod form_service;
mod global_forms;
mod schema_single_commit;
