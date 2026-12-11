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
mod authority_path;
mod background_child;
mod cache_scope;
mod capture;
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
mod continuity_attention;
mod continuity_packet;
mod continuity_principal;
mod diagnostics;
mod dogfood;
mod dogfood_application_port;
mod dogfood_composition;
mod execution;
mod execution_port;
mod execution_started;
mod execution_types;
mod fixture_seam;
mod followup;
mod form;
mod form_catalog;
mod global_form;
mod global_form_events;
mod handover;
mod helper;
mod history;
mod history_compaction;
mod history_coordinates;
mod history_json;
mod history_notices;
mod hook_import;
mod hooks;
mod input;
mod installation;
mod instructions;
mod interrupt_pending;
mod locations;
mod mcp;
mod mcp_config;
mod mcp_content;
mod path_display;
mod permission;
mod permission_preset;
mod permission_view;
#[cfg(feature = "loopback-provider-testkit")]
mod permission_view_fault;
mod plugin_runtime;
mod plugins;
mod process_control;
mod product_refusal;
mod production;
mod prompt_driver;
mod prompt_extensions;
mod prompt_images;
mod prompt_submission;
mod provider_error_text;
mod providers;
mod ready;
mod receipt;
mod retire_service;
#[cfg(test)]
mod retired_mail_fixture;
mod sandbox_worktree_config;
mod sandbox_worktree_notices;
mod saved_location;
mod server;
mod server_composition;
mod server_log;
mod session_status;
mod shell_environment;
mod skills_watch;
mod source_cache;
mod source_file;
mod startup;
mod startup_recovery;
mod stateengine;
mod stateengine_seat;
mod step_events;
mod stream_diagnostics;
mod subagent;
mod target_authority;
mod tool_entry;
mod tools;
mod tools_local;
mod usage;
mod wake_admission;
mod wake_custody;
mod web_search;
mod workspace_diff;
mod workspace_worktree;

pub use helper::dispatch_helper;
pub use server::run;
pub use server_log::{install_log_file, log_error};
