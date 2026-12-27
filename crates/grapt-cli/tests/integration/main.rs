//! Share one link for this crate's integration tests.
//! Source files stay in place so their relative fixtures and paths survive.

#[path = "../../../../test-support/tmp_guard.rs"]
mod tmp_guard;

#[path = "../bypass_preset.rs"]
mod bypass_preset;
#[path = "../contracts.rs"]
mod contracts;
mod documents;
#[path = "../ephemeral.rs"]
mod ephemeral;
#[path = "../executable_preparation.rs"]
mod executable_preparation;
#[path = "../first_run_command.rs"]
mod first_run_command;
#[path = "../import_commands.rs"]
mod import_commands;
#[path = "../import_files.rs"]
mod import_files;
#[path = "../login_chatgpt.rs"]
mod login_chatgpt;
#[path = "../mcp_commands.rs"]
mod mcp_commands;
mod memory;
#[path = "../server_logs.rs"]
mod server_logs;
