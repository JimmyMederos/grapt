//! Rust-authoritative arguments and provider projections for the dogfood tools.

mod approval_preview;
pub(crate) mod ask;
mod call_input;
pub(crate) mod codemode_failure;
mod contained;
mod decision_wait;
mod failure_detail;
mod formatting;
mod history;
mod hook_decision;
mod mcp_call;
mod mcp_failure;
mod mcp_recovery;
pub(crate) mod native_failure;
mod paths;
mod permission_hooks;
mod plan;
mod redaction;
pub(crate) mod sandbox;
mod schema;
mod selection;
pub(crate) mod shadow;
pub(crate) mod shell_environment;
pub(crate) use call_input::context_call;
pub(crate) use catalog::BUILTIN_TOOL_NAMES;
#[cfg(test)]
use catalog::{
    EDIT_DESCRIPTION, HISTORY_DESCRIPTION, READ_DESCRIPTION, SHELL_DESCRIPTION,
    SUBAGENT_DESCRIPTION,
};
#[cfg(test)]
use failure_detail::EARLY_FAILURE_DETAIL_BYTES;
use failure_detail::{captured_failure, failed_with_detail};
pub(crate) use history::HistoryArguments;
use mcp_call::run_mcp;
use paths::{
    filesystem_capability, path_text, protected_paths, resolve_existing_typed as resolve_existing,
};
pub(crate) use selection::{ephemeral_definitions, offered_definitions};
pub(crate) use skill::public_missing_detail as public_missing_skill_detail;
pub(crate) use terminal::exec_description;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use super::sandbox_worktree_notices::SandboxWorktreeNotices;
use grapt_api::{DogfoodEventHub, SealedPrincipal};
use grapt_permission::{PermissionHttpState, ToolAuthorizationError, ToolPermissionAuthority};
use grapt_provider::ToolDefinition;
use grapt_runtime::{
    BoundedArtifactWriter, BoundedProgressSink, BoundedToolInput, BoxFuture, GovernedToolExecutor,
    GovernedToolRunner, ToolCancellation, ToolExecutionTerminal, ToolRunner,
};
use grapt_session::inbox::InboxGateway;
use grapt_store::artifact::FilesystemArtifactStore;
#[cfg(test)]
use grapt_store::artifact::{ArtifactStore, ReadBudget};
use grapt_store::{OsRandomIds, SystemClock};
use grapt_tools::local::FILE_EFFECT_MAX_BYTES;
use grapt_types::{
    AgentId, CapabilityId, ClockAuthority, EffectClass, EgressAuthority, EventId,
    FilesystemAuthority, IdAuthority, MessageId, PathIdentity, ProgramIdentity, ProjectId,
    RealizedEnforcement, ResolvedCapability, SessionId, ToolCallId, ToolFailureReason,
    ToolTerminalOutcome,
};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};

pub(crate) use grapt_extensions::tool_names::{
    APPLY_PATCH_TOOL, EDIT_TOOL, EXEC_COMMAND_TOOL as EXEC_COMMAND, GLOB_TOOL, GREP_TOOL,
    HISTORY_TOOL, INTEGRATION_COMMAND_TOOL, LIST_TOOL, PATCH_TOOL, PLAN_TOOL, READ_LINES_TOOL,
    READ_TOOL, SANDBOX_ACCESS_TOOL, SHELL_TOOL, SUBAGENT_TOOL, WRITE_STDIN_TOOL as WRITE_STDIN,
    WRITE_TOOL,
};
pub(crate) const EXECUTE_TOOL: &str = "execute";

pub(crate) fn composition_definition(
    published: &grapt_extensions::mcp::PublishedTools,
) -> Result<Option<ToolDefinition>, String> {
    codemode::definition(published).map_err(|error| error.to_string())
}

/// A guard on `mutex`, recovered if a panicking holder poisoned it: every
/// value these locks guard stays valid across a holder's panic.
pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// The furthest line a read may start at.
const READ_MAX_LINE: u64 = 1_000_000_000;
/// Lines in one read page by default, and the most a read may ask for.
const READ_PAGE_LINES: u64 = read_window::READ_LINES;
const SHELL_STREAM_MAX_BYTES: usize = 512 * 1_024;
const SHELL_DEFAULT_TIMEOUT_MS: u64 = 30_000;
const SHELL_MAX_TIMEOUT_MS: u64 = 120_000;

#[macro_use]
mod arguments;
use arguments::{
    deserialize_present_non_null, tool_definition, ProviderFieldSchema, ToolArguments,
};
pub(crate) use arguments::{BoundedU64, NonEmptyString, JSON_SAFE_INTEGER_MAX};

mod agents;
mod catalog;
mod codemode;
mod description;
mod diagnostics;
mod documents;
use description::ToolDescription;
pub(crate) mod coding;
pub(crate) mod image;
mod terminal;
pub(crate) use codemode::WorkerRegistry;
pub(crate) use terminal::recovery as terminal_recovery;
#[cfg(windows)]
pub(crate) use terminal::shim_main;
pub(crate) use terminal::TerminalRegistry;

tool_arguments! {
    pub(crate) struct ReadArguments => READ_TOOL {
        required path: String,
        optional offset: BoundedU64<1, READ_MAX_LINE>,
        optional limit: BoundedU64<1, READ_PAGE_LINES>,
    }
}

tool_arguments! {
    pub(crate) struct EditArguments => EDIT_TOOL {
        required path: String,
        required old_text: NonEmptyString,
        required new_text: String,
        optional replace_all: bool,
    }
}

tool_arguments! {
    pub(crate) struct ShellArguments => SHELL_TOOL {
        required command: NonEmptyString,
        optional description: ToolDescription,
        optional timeout_ms: BoundedU64<1, SHELL_MAX_TIMEOUT_MS>,
        optional msys_unconfined: bool,
    }
}

pub(crate) fn definitions() -> Vec<ToolDefinition> {
    catalog::definitions()
}

pub(crate) fn needs_interactive_approver(tool: &str) -> bool {
    matches!(tool, ask::TOOL | SANDBOX_ACCESS_TOOL)
}

mod plan_mode;
mod sandbox_access;
/// Prepared built-in effects, bound to the values checked before authorization.
/// Every tool's preparation produces one and the runner dispatches on it.
#[derive(Debug, Clone)]
pub(in crate::tools) enum EffectTarget {
    Plan,
    PlanGit(grapt_permission::session_mode::GitInspection),
    Ask(ask::Arguments),
    AgentFollowup {
        target: SessionId,
        text: String,
    },
    AgentMessage {
        target: SessionId,
        text: String,
    },
    WebFetch(grapt_tools::web::WebUrl),
    AgentWait {
        timeout_ms: u64,
    },
    AgentList {
        after: Option<grapt_types::SubagentOperationId>,
    },
    CodeMode {
        request: grapt_tools::codemode::ExecuteRequest,
        nested: grapt_runtime::NestedTools,
    },
    Read(PathBuf),
    Lsp(diagnostics::navigation::Query),
    Image(PathBuf),
    Document(Readable),
    NotebookEdit(PathBuf),
    Edit(PathBuf),
    Coding(coding::CodingTarget),
    TerminalExec(terminal::ExecSpec),
    TerminalStdin(terminal::StdinSpec),
    Shell {
        command: String,
        program: PathBuf,
        environment: shell_environment::Environment,
    },
    /// A child Session that answers one question and settles.
    Subagent {
        task: String,
    },
    AgentSpawn(agent_spawn::SpawnTask),
    AgentInterrupt {
        child: SessionId,
    },
    /// Discover installed metadata, or load one skill/resource by id.
    Skill(skill::Request),
    ReadHistory(read_history::Request),
    Memory(memory::Request),
    History {
        call: Option<ToolCallId>,
        cursor: Option<u64>,
        offset: Option<u64>,
    },
    /// A call on a configured MCP server, bound to the exact route it was
    /// published from rather than to the qualified name a model produced.
    Mcp {
        route: grapt_extensions::mcp::McpRoute,
        arguments: serde_json::Value,
    },
    Plugin {
        route: grapt_plugin::PluginToolRoute,
        arguments: serde_json::Value,
    },
    /// One integration command method's exact argv, run without a shell.
    IntegrationCommand {
        argv: Vec<String>,
    },
}

#[derive(Debug)]
pub(in crate::tools) struct PreparedEffect {
    pub(in crate::tools) target: EffectTarget,
    pub(in crate::tools) capability: CapabilityId,
    /// What the user is asked to approve. A `String` rather than a static
    /// name because an MCP action is the qualified tool name, which is
    /// discovered rather than compiled in.
    pub(in crate::tools) action: String,
    pub(in crate::tools) resource: String,
}

/// Which document a read names, fixed at authorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tools) enum Readable {
    Pdf(PathBuf),
    Notebook(PathBuf),
}

struct ToolRunOptions {
    machine_output: bool,
    plugin_hooks: bool,
    hook: crate::hooks::HookResult,
    observation: Option<Arc<shadow::Dispatch>>,
    /// A caller's stop signal for the effect; `None` for runs that stop only
    /// when their future is dropped.
    cancellation: Option<ToolCancellation>,
    /// The input is what a person typed: a plugin before hook may read it
    /// but not rewrite it, so the recorded command is the one that runs.
    typed_input: bool,
}

#[derive(Debug)]
struct ProjectToolExecutor {
    observation: Option<Arc<shadow::Dispatch>>,
    pre_annotations: Vec<String>,
    credential_environment: Vec<String>,
    machine_output: bool,
    ephemeral: bool,
    hooks: Option<Arc<crate::hooks::HookRuntime>>,
    checkpoint_root: Option<PathBuf>,
    workers: Arc<codemode::Workers>,
    terminals: Arc<terminal::TerminalRegistry>,
    ids: Arc<OsRandomIds>,
    artifact_store: Arc<FilesystemArtifactStore>,
    gateway: InboxGateway,
    sandbox_worktree_notices: SandboxWorktreeNotices,
    root: PathBuf,
    target: Mutex<Option<(EffectTarget, diagnostics::Consent)>>,
    mcp: Arc<grapt_extensions::mcp::McpRegistry>,
    plugins: Arc<crate::plugin_runtime::PluginRuntime>,
    plugin_generation: Option<Arc<grapt_plugin::PluginGeneration>>,
    session_capabilities: Arc<Mutex<crate::application::session_capabilities::SessionCapabilities>>,
    location: String,
    forms: grapt_extensions::mcp::elicitation::FormProducer<crate::mcp_events::HubEvents>,
    approvals: grapt_api::ApprovalWatch,
    decision_waits: Arc<crate::human_input::Waits>,
    state_feedback: Option<crate::session_status::RetryFeedback>,
    /// Everything a subagent call needs: the route back to the one execution
    /// owner, and the parent coordinates the child inherits its lineage and
    /// authority from.
    child_seam: crate::application::tool_seam::ChildSeam,
    parent: SessionId,
    message: MessageId,
    agent: AgentId,
    tool: String,
    principal: SealedPrincipal,
    /// The attempt that admitted the call this executor is running, when one is
    /// known. `None` where no attempt frames the call — a direct test drive —
    /// never a minted substitute.
    attempt: Option<grapt_types::PhysicalAttemptId>,
}

#[derive(Clone, Default)]
struct UnexecutedApprovals(Arc<Mutex<std::collections::HashSet<ToolCallId>>>);

impl UnexecutedApprovals {
    fn mark_pending(&self, call: &ToolCallId) {
        lock(&self.0).insert(call.clone());
    }

    fn clear(&self, call: &ToolCallId) {
        lock(&self.0).remove(call);
    }

    fn take_if_unexecuted(&self, call: &ToolCallId) -> bool {
        lock(&self.0).remove(call)
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        lock(&self.0).is_empty()
    }
}

#[derive(Clone)]
pub(crate) struct PermissionToolRunner {
    shadow: Arc<shadow::Ledger>,
    approval_location: grapt_types::LocationRef,
    ephemeral: bool,
    hooks: Option<Arc<crate::hooks::HookRuntime>>,
    checkpoint_root: Option<PathBuf>,
    edits: Arc<runner::EditQueue>,
    workers: Arc<codemode::Workers>,
    terminals: Arc<terminal::TerminalRegistry>,
    root: PathBuf,
    credential_environment: Vec<String>,
    session: SessionId,
    message: MessageId,
    agent: AgentId,
    principal: SealedPrincipal,
    project: ProjectId,
    permissions: Arc<Mutex<PermissionHttpState>>,
    authority: Arc<ToolPermissionAuthority>,
    gateway: InboxGateway,
    sandbox_worktree_notices: SandboxWorktreeNotices,
    ids: Arc<OsRandomIds>,
    clock: Arc<SystemClock>,
    artifacts: Arc<FilesystemArtifactStore>,
    hub: Arc<DogfoodEventHub>,
    decision_waits: Arc<crate::human_input::Waits>,
    state_feedback: Option<crate::session_status::RetryFeedback>,
    /// The catalog this execution planned against, and the registry that holds
    /// the connections it names. Both are needed at execution because a call
    /// must resolve to the SAME route the model was shown.
    published: Arc<grapt_extensions::mcp::PublishedTools>,
    mcp: Arc<grapt_extensions::mcp::McpRegistry>,
    plugins: Arc<crate::plugin_runtime::PluginRuntime>,
    plugin_generation: Option<Arc<grapt_plugin::PluginGeneration>>,
    session_capabilities: Arc<Mutex<crate::application::session_capabilities::SessionCapabilities>>,
    location: String,
    /// The route a subagent tool call uses to run its child through the one
    /// execution owner.
    child_seam: crate::application::tool_seam::ChildSeam,
    /// The trust level this Session's calls are decided under.
    policy: crate::permission_preset::ResolvedPolicy,
    /// Calls currently awaiting human approval that have NOT yet been dispatched
    /// to an effect handler. Cleared immediately inside `consume_and_run` before
    /// `governed.run_effect` begins, so a provider-aborted pending approval is
    /// classified as `EffectFailed` while any dispatched call remains `EffectUnknown`.
    unexecuted_approvals: UnexecutedApprovals,
}

struct PermissionStartFailure {
    reason: ToolFailureReason,
    detail: String,
}
impl From<&str> for PermissionStartFailure {
    fn from(detail: &str) -> Self {
        detail.to_owned().into()
    }
}
impl From<String> for PermissionStartFailure {
    fn from(detail: String) -> Self {
        Self {
            reason: ToolFailureReason::AuthorityUnavailable,
            detail,
        }
    }
}

mod permission_decision;
use permission_decision::PendingDecision;
mod prepare;
#[cfg(test)]
use prepare::prepare_effect;
use prepare::{prepare_effect_inner, prepare_effect_with_plugins};

mod ephemeral;
mod executor;
#[cfg(test)]
pub(crate) use executor::{annotate_failure_detail, annotate_success_output};
mod runner;
#[cfg(test)]
use runner::settle_authorized_effect;
pub(crate) use runner::{ToolRunnerContext, ToolRunnerServices};

fn decode_input<T: for<'de> Deserialize<'de>>(input: &BoundedToolInput) -> Result<T, String> {
    decode_tool_input(input).map_err(|error| error.to_string())
}

mod agent_followup;
mod agent_interrupt;
mod agent_message;
mod agent_spawn;
pub(crate) mod agent_wait;
mod delegation;
mod effects;
mod memory;
pub(crate) mod read_history;
mod skill;
mod web;
use delegation::{run_subagent, SubagentArguments};
use documents::run_read;
#[cfg(test)]
use effects::*;
use grapt_tools::local::read_window;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod sustained_tests;

#[derive(Debug, thiserror::Error)]
#[error("tool input is invalid: {0}")]
pub(crate) struct ToolInputError(#[from] serde_json::Error);

fn decode_tool_input<T: for<'de> Deserialize<'de>>(
    input: &BoundedToolInput,
) -> Result<T, ToolInputError> {
    Ok(serde_json::from_slice(input.as_bytes())?)
}

#[derive(Debug, thiserror::Error)]
enum PreparationError {
    #[error("{}", grapt_permission::session_mode::REFUSAL)]
    PlanMode,
    #[error("{0}")]
    Existing(String),
    #[error("{0}")]
    Native(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("write_stdin requires a Session-owned terminal registry")]
    StdinRequiresRegistry,
    #[error("provider requested an unknown tool")]
    UnknownTool,
    #[error("tool unavailable in ephemeral sessions: terminal/background processes, delegation, MCP, plugins/auth, skills, CodeMode, and undo are disabled; no effect ran")]
    UnsupportedEphemeralTool,
    #[error("Session shell preparation requires a shell tool")]
    NotSessionShellTool,
    #[error("Session shell preparation returned another effect")]
    NotSessionShellEffect,
}
impl PreparationError {
    fn native(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Native(Box::new(error))
    }
}
