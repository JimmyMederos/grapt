//! Product composition root: the server's command surface, the optional linked
//! engine seam, and measurement surfaces shared with acceptance instruments.

pub mod embed;
pub mod session_cleanup;

#[cfg(test)]
use grapt_store::EventStore;
#[cfg(test)]
#[path = "../../../test-support/commit_fault.rs"]
mod commit_fault;

mod agent_definitions;
mod application;
mod application_composition;
mod application_port;
mod assembly;
mod backend_result {
    //! A published failure needs no fallback invalidation; its public text is unchanged.
    use crate::execution_types::ExecutionRefusal;

    #[derive(Debug, thiserror::Error)]
    pub(crate) enum ExecutionFailure {
        #[error("{0}")]
        Published(#[source] Box<dyn std::error::Error + Send + Sync>),
        #[error("{0}")]
        Unpublished(#[source] Box<dyn std::error::Error + Send + Sync>),
    }

    impl From<ExecutionRefusal> for ExecutionFailure {
        fn from(error: ExecutionRefusal) -> Self {
            match error {
                ExecutionRefusal::PublishedFailure(_) => Self::Published(Box::new(error)),
                ExecutionRefusal::Compose(_)
                | ExecutionRefusal::ComposeSource(_)
                | ExecutionRefusal::Run(_)
                | ExecutionRefusal::RunSource(_) => Self::Unpublished(Box::new(error)),
            }
        }
    }

    #[cfg(test)]
    impl ExecutionFailure {
        pub(crate) fn into_reason(self) -> String {
            self.to_string()
        }
    }

    #[cfg(test)]
    mod tests {
        use super::{ExecutionFailure, ExecutionRefusal};
        use std::error::Error;

        #[test]
        fn publication_status_preserves_the_started_error_text_and_source(
        ) -> Result<(), Box<dyn Error>> {
            let session: grapt_types::SessionId = "ses_published_failure".parse()?;
            let coordinator = grapt_runtime::CoordinatorError::Run {
                session: session.to_string(),
                reason: "provider refused".into(),
            };
            for published in [false, true] {
                let refusal = ExecutionRefusal::settled_run(coordinator.clone(), published);
                let failure = ExecutionFailure::from(refusal);
                assert_eq!(matches!(failure, ExecutionFailure::Published(_)), published);
                assert_eq!(
                    failure
                        .source()
                        .and_then(Error::source)
                        .and_then(|cause| cause.downcast_ref()),
                    Some(&coordinator),
                );
                assert_eq!(
                    failure.into_reason(),
                    "live provider execution refused: run failed for ses_published_failure: provider refused",
                );
            }
            Ok(())
        }
    }
}
mod background_child;
mod cache_scope;
mod capture;
mod catalog_mcp;
mod catalogs;
mod cleanup_command;
mod command;
mod command_catalog_route;
mod commit_executor {
    //! Hand off the scheduler core while the synchronous store commits on this thread.
    use grapt_store::{commit_executor::CommitExecutor, EventStore};
    use std::sync::Arc;

    #[derive(Debug)]
    struct RuntimeCommitExecutor;

    impl CommitExecutor for RuntimeCommitExecutor {
        fn execute(&self, work: &mut dyn FnMut()) {
            blocking(work);
        }
    }

    /// Run synchronous store work on this thread, first handing the scheduler
    /// core off when this thread is a multi-thread runtime worker.
    pub(crate) fn blocking<T>(work: impl FnOnce() -> T) -> T {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(work)
            }
            // Startup and synchronous/current-thread test owners have no
            // concurrent product HTTP host to hand off. Avoid Tokio's panic.
            _ => work(),
        }
    }

    pub(crate) fn install(store: &mut EventStore) {
        store.install_commit_executor(Arc::new(RuntimeCommitExecutor));
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn synchronous_and_current_thread_owners_run_once() -> Result<(), Box<dyn std::error::Error>>
        {
            let mut calls = 0;
            RuntimeCommitExecutor.execute(&mut || calls += 1);
            let runtime = tokio::runtime::Builder::new_current_thread().build()?;
            runtime.block_on(async { RuntimeCommitExecutor.execute(&mut || calls += 1) });
            assert_eq!(calls, 2);
            Ok(())
        }

        #[test]
        fn multi_thread_owner_hands_off_without_moving_borrowed_work(
        ) -> Result<(), Box<dyn std::error::Error>> {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .build()?;
            let mut calls = 0;
            runtime.block_on(async { RuntimeCommitExecutor.execute(&mut || calls += 1) });
            assert_eq!(calls, 1);
            Ok(())
        }
    }
}
mod compact_route;
mod compose;
mod compose_host;
mod connection_setup;
mod connections;
mod context_projection;
mod continuation;
mod continuity_attention;
mod continuity_packet;
mod continuity_principal;
mod diagnostics {
    //! Shared best-effort output for product lifecycle and timing diagnostics.
    pub(crate) use grapt_tools::diagnostics::{LossyOutput, Offer};

    pub(crate) fn report(message: String) -> (Offer, u64) {
        grapt_tools::diagnostics::report(message)
    }
}
mod execution;
mod execution_port;
mod execution_started;
mod execution_types;
mod fixture_seam;
mod followup;
mod fork_route;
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
mod host_control;
mod host_registration;
mod host_resume;
mod human_input;
mod input;
mod input_events;
mod installation;
mod instructions;
mod interrupt_pending;
mod locations;
mod mcp_auth_route;
mod mcp_config;
mod mcp_content;
mod mcp_events;
// Copyright 2025 OpenAI.
// SPDX-License-Identifier: Apache-2.0
mod path_display {
    //! Display-only Windows device path simplification. Canonical paths and
    //! persisted tool results stay intact.
    use std::borrow::Cow;

    pub(crate) fn failure_text(text: &str) -> Cow<'_, str> {
        if !text.contains(r"\\?\") {
            return Cow::Borrowed(text);
        }
        Cow::Owned(text.replace(r"\\?\UNC\", r"\\").replace(r"\\?\", ""))
    }
}
#[cfg(test)]
#[path = "path_display.rs"]
mod path_display_tests;
mod permission;
mod permission_preset;
mod permission_view;
#[cfg(feature = "loopback-provider-testkit")]
mod permission_view_fault;
mod plugin_host;
mod plugin_install;
mod plugin_runtime;
mod plugins {
    //! Plugin domain: dispatch authority, callback checks, installed packages and
    //! the integration rows shared by product routes and plugins.
    pub(crate) mod authority;
    pub(crate) mod callback_chain;
    pub(crate) mod claude;
    pub(crate) mod integration_catalog;
}
mod process_control {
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
}
mod product_refusal;
mod production;
mod production_backing;
mod prompt_driver;
mod prompt_extensions;
mod prompt_images;
mod prompt_mailbox;
mod prompt_submission;
mod provider_error_text;
mod providers;
mod public_terminal;
mod read_refusal;
mod ready;
mod receipt;
mod reconcile_route;
mod retire_service;
#[cfg(test)]
mod retired_mail_fixture;
mod rewind_route;
mod sandbox_worktree_config;
mod sandbox_worktree_notices;
mod saved_location;
mod server;
mod server_composition;
mod session_capability_store;
mod session_create;
mod session_snapshot;
mod session_status;
mod shell_environment;
mod shell_route;
mod skills_watch;
mod startup;
mod startup_recovery;
mod stateengine {
    //! StateEngine continuity resume, agent mail reconciliation, and external notice fencing.

    pub(crate) mod agent_mail;
    pub(crate) mod native_notice_fence;
    pub(crate) mod resume;
}
mod stateengine_seat;
mod step_events;
mod stream_diagnostics;
mod subagent;
mod subagent_lifecycle;
mod target_authority;
mod tool_entry {
    //! Child-process entry points for terminal and sandbox adapters.
    #[cfg(target_os = "linux")]
    pub(crate) use crate::tools::sandbox::posix::helper_main as sandbox_helper_main;
    pub(crate) use crate::tools::sandbox::preflight as sandbox_policy_preflight;
    #[cfg(windows)]
    pub(crate) use crate::tools::shim_main as terminal_shim_main;
}
mod tools;
mod undo_route;
mod usage;
mod wake_admission;
mod web_search;
mod wire_dto;
mod workspace_diff;
mod workspace_worktree;
mod writer_refusal;

pub use grapt_extensions::server_log::{install_log_file, log_error};
pub use helper::dispatch_helper;
pub use server::run;
