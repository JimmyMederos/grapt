//! Product composition root: the server's command surface, the optional linked
//! engine seam, and measurement surfaces shared with acceptance instruments.

pub mod cache_accounting;
pub mod checkpoint;
#[cfg(feature = "checkpoint-fixture")]
pub mod checkpoint_fixture;
pub mod embed;
pub mod session_cleanup;
pub mod toolchain;
pub mod usage_accounting;

#[cfg(test)]
use grapt_store::EventStore;
#[cfg(test)]
#[path = "../../../test-support/commit_fault.rs"]
mod commit_fault;

mod cleanup_command;
mod command;
mod commit_executor;
mod compose;
mod compose_host;
mod connection_setup;
mod connections;
mod context;
mod diagnostics;
mod dogfood;
mod dogfood_application_port;
mod dogfood_composition;
mod fixture_seam;
mod handover;
mod helper;
mod hooks;
mod input;
mod installation;
mod mcp;
mod plugins;
mod product_refusal;
mod provider_error_text;
mod providers;
mod ready;
mod receipt;
mod retire_service;
#[cfg(test)]
mod retired_mail_fixture;
mod server;
mod server_composition;
mod server_log;
mod startup;
mod stateengine;
mod stateengine_seat;
mod tools_local;

pub use helper::dispatch_helper;
pub use server::run;
pub use server_log::{install_log_file, log_error};
