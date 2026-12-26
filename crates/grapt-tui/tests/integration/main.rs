//! Share one link for this crate's integration tests.
//! Source files stay in place so their relative fixtures and paths survive.

#[path = "../../../../test-support/tmp_guard.rs"]
mod tmp_guard;

#[path = "../clipboard_lifetime.rs"]
mod clipboard_lifetime;
#[path = "../external_editor.rs"]
mod external_editor;
#[path = "../launch_arguments.rs"]
mod launch_arguments;
#[path = "../launch_help.rs"]
mod launch_help;
