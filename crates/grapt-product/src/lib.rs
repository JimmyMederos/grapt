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

mod agent_definitions;
mod cache_scope;
mod catalog_config;
mod catalog_markdown;
mod catalog_mcp;
mod catalog_origin;
mod catalogs;
mod cleanup_command;
mod command;
mod commit_executor;
mod compaction_config;
mod compose;
mod compose_host;
mod connection_setup;
mod connections;
mod context;
mod context_projection;
mod continuation;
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
mod instructions;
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
mod skills_watch;
mod source_cache;
mod source_file;
mod startup;
mod stateengine;
mod stateengine_seat;
mod target_authority;
mod tools_local;

pub use helper::dispatch_helper;
pub use server::run;
pub use server_log::{install_log_file, log_error};
