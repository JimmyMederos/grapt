//! The R4 CLI/noninteractive/ACP owner.
//!
//! This crate is a client of the versioned `grapt-api` DTO surface. It owns no
//! Session, provider, permission, service-election, or database state. Durable
//! relist is authoritative; live SSE is advisory. Every input, output, retry,
//! process, frame, and retained-cursor dimension has an explicit finite bound.

#![forbid(unsafe_code)]

pub mod acp;
mod bounded_stderr;
pub mod bounds;
mod branding_compat;
pub mod build_identity;
pub mod client;
pub mod command;
mod command_error;
pub mod compatibility;
#[cfg(test)]
#[path = "../../../test-support/held_clock.rs"]
mod held_clock;
#[cfg(test)]
#[path = "../../../test-support/test_clock.rs"]
mod test_clock;
#[cfg(test)]
#[path = "../../../test-support/tmp_guard.rs"]
mod tmp_guard;
mod connection_choice {
    //! How a command connects to the product service.
    use std::path::PathBuf;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum ConnectionChoice {
        Discover {
            service_root: PathBuf,
        },
        Remote {
            endpoint: String,
            credential_file: PathBuf,
        },
        Embedded {
            product_binary: PathBuf,
            service_root: PathBuf,
        },
        /// No connection was named: the user's default profile, through its
        /// running service or one this command owns until it exits.
        DefaultProfile,
    }
}
pub mod convergence;
pub mod discovery;
pub mod doctor;
pub mod entrypoint;
pub mod events;
mod execution;
pub mod executor;
mod failure;
pub mod host;
pub mod installation;
pub mod migration;
mod operator_text;
pub mod output;
mod render;
pub mod run;
pub mod seat;
mod selection;
pub mod server_log;
mod startup_stderr;
pub mod stateengine_runtime;
mod terminal_command;
#[cfg(test)]
mod testfs;

pub use acp::{
    serve_acp, AcpConnectionError, FrameRead, FrameReader, Inbound, RpcFault, RpcId,
    ACP_PROTOCOL_VERSION,
};
pub use bounds::{CliLimitValues, CliLimits, CliLimitsError};
pub use client::terminal::{HostedTerminal, TerminalStart};
pub use client::{ApiClient, ApiClientError, ClientEndpoint, ClientMode};
pub use command::{
    AutoReply, CliCommand, CommandError, ConnectionChoice, OutputMode, PromptSource, ServiceAction,
    SessionSelector, PRESETS,
};
pub use compatibility::Refusal;
pub use convergence::{ConvergenceError, CursorConvergence, CursorPage, CursorRecord, CursorToken};
pub use discovery::{
    ChildLiveness, ClientCredential, DiscoveredService, DiscoveryError, LaunchWindowObservation,
    ReadinessWait, ServiceDiscovery, ServiceStatusReceipt,
};
pub use events::{AdvisoryDurable, AdvisoryError, AdvisoryEvent};
pub use executor::{
    command_error_exit, connect, embedded_client, execute, execute_with, launch,
    run_with_cancellation,
};
pub use failure::{CommandFailure, HostFailure, TransportFailure};
pub use grapt_client::api::stall::MAX_CONSECUTIVE_TRANSPORT_FAILURES;
pub use host::{CliHost, Finished, Host, HostFuture, ServiceStart, StartPurpose};
pub use output::{BoundedOutput, OutputError, OutputReceipt};
pub use run::{
    CancellationCause, CancellationOutcome, ExitClass, RetryGate, RunError, RunReceipt, Runner,
    TerminalSettlement, CANCELLATION_HANDOFF, SERVER_LOSS_EXIT_BOUND, TRANSPORT_STALL_EXIT_BOUND,
};
pub use selection::{RequestedModel, StartupSelection};
