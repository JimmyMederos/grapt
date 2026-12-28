//! Rust-authoritative arguments and provider projections for the dogfood tools.

mod approval_preview;
pub(crate) mod ask;
mod background;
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
pub(crate) mod paths;
mod permission_hooks;
mod plan;
pub(crate) mod public_failure;
mod redaction;
pub(crate) mod sandbox;
mod schema {
    //! Validate against the exact schema of the route made available to the model.

    pub(super) use grapt_tools::local::schema::validate;

    pub(super) fn validate_published(
        published: &grapt_extensions::mcp::PublishedTools,
        name: &str,
        input: &[u8],
    ) -> Result<(), &'static str> {
        if let Some(definition) = published
            .definitions
            .iter()
            .find(|entry| entry.name == name)
        {
            validate(&definition.input_schema, input)
        } else if published.routes.contains_key(name) {
            Err("published tool definition is absent")
        } else {
            // Built-ins use their strict Rust argument decoders; unknown names
            // still reach the existing unknown-tool refusal.
            Ok(())
        }
    }

    #[cfg(test)]
    mod published_input {
        use super::*;
        #[test]
        fn a_plugin_without_an_mcp_route_uses_the_original_composite_schema() {
            let mut published = grapt_extensions::mcp::PublishedTools::default();
            published.definitions.push(grapt_provider::ToolDefinition {
                input_format: grapt_provider::ToolInputFormat::Json,
                name: "plugin_lookup".into(), description: None,
                input_schema: r#"{"type":"object","properties":{"query":{"type":"string"},"id":{"type":"integer"}},"additionalProperties":false,"oneOf":[{"required":["query"]},{"required":["id"]}]}"#.into(),
            });
            assert!(published.routes.is_empty());
            assert!(
                validate_published(&published, "plugin_lookup", br#"{"query":"record"}"#).is_ok()
            );
            assert!(validate_published(&published, "plugin_lookup", br#"{"id":7}"#).is_ok());
            for invalid in [
                br#"{}"#.as_slice(),
                br#"{"id":7,"query":"record"}"#,
                br#"{"query":7}"#,
            ] {
                assert!(validate_published(&published, "plugin_lookup", invalid).is_err());
            }
        }
    }
}
pub(crate) mod selection;
pub(crate) mod shadow;
pub(crate) mod shell_environment;
pub(crate) use catalog::BUILTIN_TOOL_NAMES;
#[cfg(test)]
use catalog::{EDIT_DESCRIPTION, HISTORY_DESCRIPTION, READ_DESCRIPTION, SUBAGENT_DESCRIPTION};
#[cfg(test)]
use failure_detail::EARLY_FAILURE_DETAIL_BYTES;
use failure_detail::{captured_failure, failed_with_detail};
pub(crate) use history::HistoryArguments;
use mcp_call::run_mcp;
use paths::{
    bare_invoke_capability, filesystem_capability, invoke_capability, invoke_program_capability,
    path_text, protected_paths, resolve_existing_typed as resolve_existing,
    sandbox_process_capability,
};
pub(crate) use redaction::redact_report;
pub(crate) use runner::{
    LEGACY_PERMISSION_REJECTED_DETAIL, PERMISSION_REJECTED_DETAIL, PERMISSION_REJECTED_REASON,
};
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

pub(crate) use codemode::CodeModeError;

pub(crate) fn composition_definition(
    published: &grapt_extensions::mcp::PublishedTools,
) -> Result<Option<ToolDefinition>, CodeModeError> {
    codemode::definition(published)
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
const _: () = assert!(READ_PAGE_LINES == grapt_types::tool_lens::arguments::READ_PAGE_LINES);
const SHELL_STREAM_MAX_BYTES: usize = 512 * 1_024;
const SHELL_DEFAULT_TIMEOUT_MS: u64 = 120_000;
const SHELL_MAX_TIMEOUT_MS: u64 = 600_000;

#[macro_use]
mod arguments;
use arguments::{
    deserialize_present_non_null, tool_definition, ProviderFieldSchema, ToolArguments,
};
pub(crate) use arguments::{BoundedU64, NonEmptyString, JSON_SAFE_INTEGER_MAX};

mod agents;
mod catalog;
mod codemode;
mod description {
    //! Display-only input: validate its bound; execution uses the original command.
    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    pub(crate) struct ToolDescription;
    impl<'de> Deserialize<'de> for ToolDescription {
        fn deserialize<D: Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
            let value = String::deserialize(decoder)?;
            if value.chars().take(161).count() > 160 {
                return Err(D::Error::custom("tool description exceeds 160 characters"));
            }
            Ok(Self)
        }
    }
    impl ProviderFieldSchema for ToolDescription {
        fn provider_schema() -> serde_json::Value {
            serde_json::json!({"type":"string", "maxLength":160,
                "description":"Clear 5-10 word description of what this does, shown to the user."})
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn display_descriptions_are_optional_flat_strings_with_a_unicode_bound(
        ) -> Result<(), Box<dyn std::error::Error>> {
            for schema in [
                ShellArguments::provider_schema(),
                terminal::ExecArguments::provider_schema(),
            ] {
                let schema: serde_json::Value = serde_json::from_str(&schema)?;
                assert_eq!(schema["properties"]["description"]["type"], "string");
                assert_eq!(schema["properties"]["description"]["maxLength"], 160);
                assert!(!schema["required"]
                    .as_array()
                    .ok_or("required fields")?
                    .iter()
                    .any(|field| field == "description"));
                let encoded = schema.to_string();
                assert!(!encoded.contains("oneOf") && !encoded.contains("anyOf"));
            }
            for description in [
                None,
                Some("Check the current build and status".to_owned()),
                Some("中".repeat(160)),
            ] {
                let mut shell = serde_json::json!({"command":"echo unchanged"});
                let mut exec = serde_json::json!({"cmd":"echo unchanged"});
                if let Some(description) = description {
                    shell["description"] = description.clone().into();
                    exec["description"] = description.into();
                }
                assert_eq!(
                    serde_json::from_value::<ShellArguments>(shell)?
                        .command
                        .as_str(),
                    "echo unchanged"
                );
                assert_eq!(
                    serde_json::from_value::<terminal::ExecArguments>(exec)?
                        .cmd
                        .as_str(),
                    "echo unchanged"
                );
            }
            for description in [
                serde_json::Value::Null,
                serde_json::json!(3),
                serde_json::json!("中".repeat(161)),
            ] {
                assert!(serde_json::from_value::<ShellArguments>(
                    serde_json::json!({"command":"echo unchanged", "description":description})
                )
                .is_err());
                assert!(serde_json::from_value::<terminal::ExecArguments>(
                    serde_json::json!({"cmd":"echo unchanged", "description":description})
                )
                .is_err());
            }
            Ok(())
        }
    }
}
mod diagnostics;
mod documents;
use description::ToolDescription;
pub(crate) mod coding;
pub(crate) mod image;
mod runtime_context;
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
        flat_nullable force: bool,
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
        optional run_in_background: bool,
    }
}

impl ShellArguments {
    /// How long the call waits for its command.
    pub(in crate::tools) fn wait_ms(&self) -> u64 {
        self.timeout_ms
            .map_or(SHELL_DEFAULT_TIMEOUT_MS, BoundedU64::get)
    }
}

pub(crate) fn definitions() -> Vec<ToolDefinition> {
    catalog::definitions()
}

pub(crate) fn needs_interactive_approver(tool: &str) -> bool {
    matches!(tool, ask::TOOL | SANDBOX_ACCESS_TOOL)
}

mod plan_mode;
mod private_access;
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
        agent_type: Option<AgentId>,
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
        artifact: Option<grapt_types::ArtifactId>,
        cursor: Option<u64>,
        offset: Option<u64>,
        limit: Option<usize>,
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
    /// Direct write intent survives input rewrites by hooks.
    create_only: bool,
    machine_output: bool,
    /// True for CodeMode (`execute`) nested calls and outside-turn runs (user
    /// shell, plugin host effects), which always speak canonical tools and are
    /// never restricted by a model's closed wire ToolLens.
    canonical_vocabulary: bool,
    plugin_hooks: bool,
    hook: crate::hooks::HookResult,
    observation: Option<Arc<shadow::Dispatch>>,
    /// What was corrected in the model's call, told to it in the result.
    corrections: Vec<String>,
    /// What a call that names a missing path or text may have meant, for its
    /// refusal to show.
    refusal_hint: Option<String>,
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
    corrections: Vec<String>,
    pre_annotations: Vec<String>,
    refusal_hint: Option<String>,
    machine_output: bool,
    /// A person typed this call: nothing waits for it as a turn does.
    typed_input: bool,
    hooks: Option<Arc<crate::hooks::HookRuntime>>,
    workspace: runtime_context::ToolWorkspace,
    store: runtime_context::ToolStore,
    target: Mutex<Option<(EffectTarget, diagnostics::Consent)>>,
    /// The private paths this call was authorized around.
    private: Option<Arc<sandbox::PrivatePaths>>,
    extensions: runtime_context::ToolExtensions,
    forms: grapt_extensions::mcp::elicitation::FormProducer<crate::mcp_events::HubEvents>,
    approvals: grapt_api::ApprovalWatch,
    decision_waits: Arc<crate::human_input::Waits>,
    state_feedback: Option<crate::session_status::RetryFeedback>,
    /// The route back to the one execution owner for subagent calls.
    child_seam: crate::application::tool_seam::ChildSeam,
    scope: runtime_context::CallScope,
    tool: String,
    vocabulary: grapt_engine::tool_lens::LensVocabulary,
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
    hooks: Option<Arc<crate::hooks::HookRuntime>>,
    edits: Arc<runner::EditQueue>,
    workspace: runtime_context::ToolWorkspace,
    scope: runtime_context::CallScope,
    project: ProjectId,
    approvals: runtime_context::ApprovalGovernance,
    store: runtime_context::ToolStore,
    clock: Arc<SystemClock>,
    hub: Arc<DogfoodEventHub>,
    decision_waits: Arc<crate::human_input::Waits>,
    state_feedback: Option<crate::session_status::RetryFeedback>,
    /// The catalog this execution planned against; paired with `extensions.mcp`
    /// so every call resolves to the SAME route the model was shown.
    published: Arc<grapt_extensions::mcp::PublishedTools>,
    extensions: runtime_context::ToolExtensions,
    /// The route a subagent tool call uses to run its child through the one
    /// execution owner.
    child_seam: crate::application::tool_seam::ChildSeam,
    /// Active ToolLens vocabulary shared with the execution's request planner.
    lens_vocabulary: Option<Arc<dyn Fn() -> grapt_engine::tool_lens::LensVocabulary + Send + Sync>>,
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
pub(crate) use runner::{intended_tool, ToolRunnerContext, ToolRunnerServices};

mod agent_followup;
mod agent_interrupt;
mod agent_message;
mod agent_spawn;
pub(crate) mod agent_wait;
mod delegation;
mod edit_miss;
mod effects;
mod memory;
mod near_path;
mod read_awareness;
pub(crate) mod read_history;
mod skill;
mod web;
use delegation::{run_subagent, SubagentArguments};
#[cfg(test)]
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
    Private(#[from] private_access::PrivateRefusal),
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
