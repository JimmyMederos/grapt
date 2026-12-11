//! Rust-authoritative arguments and provider projections for the dogfood tools.

mod approval_preview;
pub(crate) mod ask;
mod call_input;
mod catalog;
pub(crate) mod codemode_failure;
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
pub(crate) mod sandbox;
mod schema;
mod selection;
pub(crate) mod shadow;
pub(crate) mod shell_environment;
pub(crate) use call_input::context_call;
pub(crate) use catalog::BUILTIN_TOOL_NAMES;
#[cfg(test)]
use catalog::{
    tool_definition, EDIT_DESCRIPTION, HISTORY_DESCRIPTION, READ_DESCRIPTION, SHELL_DESCRIPTION,
    SUBAGENT_DESCRIPTION,
};
#[cfg(test)]
use failure_detail::EARLY_FAILURE_DETAIL_BYTES;
use failure_detail::{captured_failure, failed_with_detail};
pub(crate) use history::HistoryArguments;
use mcp_call::run_mcp;
use paths::{filesystem_capability, protected_paths, resolve_existing_typed as resolve_existing};
pub(crate) use selection::{ephemeral_definitions, offered_definitions};
pub(crate) use skill::public_missing_detail as public_missing_skill_detail;
pub(crate) use terminal::exec_description;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::sandbox_worktree_notices::SandboxWorktreeNotices;
use crate::tools_local::FILE_EFFECT_MAX_BYTES;
use grapt_api::{DogfoodEventHub, SealedPrincipal};
use grapt_permission::{
    PermissionHttpSource, PermissionHttpState, ToolAuthorizationError, ToolPermissionAuthority,
};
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
use grapt_types::{
    AgentId, CapabilityId, ClockAuthority, EffectClass, EgressAuthority, EventId,
    FilesystemAuthority, IdAuthority, MessageId, PathIdentity, PermissionId, ProgramIdentity,
    ProjectId, RealizedEnforcement, ResolvedCapability, SessionId, ToolCallId, ToolFailureReason,
    ToolTerminalOutcome,
};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};

pub(crate) const READ_TOOL: &str = "read";
pub(crate) const EDIT_TOOL: &str = "edit";
pub(crate) const WRITE_TOOL: &str = "write";
pub(crate) const GLOB_TOOL: &str = "glob";
pub(crate) const GREP_TOOL: &str = "grep";
pub(crate) const READ_LINES_TOOL: &str = "read_lines";
pub(crate) const LIST_TOOL: &str = "list";
pub(crate) const PATCH_TOOL: &str = "patch";
pub(crate) const APPLY_PATCH_TOOL: &str = "apply_patch";
pub(crate) const SHELL_TOOL: &str = "shell";
/// Product-internal effect a plugin integration command method runs through.
/// It is never published to a model and a plugin tool cannot claim the name.
pub(crate) const INTEGRATION_COMMAND_TOOL: &str = grapt_permission::INTEGRATION_COMMAND_ACTION;
pub(crate) const SUBAGENT_TOOL: &str = "subagent";
pub(crate) const HISTORY_TOOL: &str = "history";
pub(crate) const MEMORY_TOOL: &str = memory::TOOL;
pub(crate) const PLAN_TOOL: &str = "update_plan";
pub(crate) const EXECUTE_TOOL: &str = "execute";

pub(crate) fn composition_definition(
    published: &crate::mcp::PublishedTools,
) -> Result<Option<ToolDefinition>, String> {
    codemode::definition(published).map_err(|error| error.to_string())
}

/// A child that exceeds this finite budget fails and is cancelled.
const SUBAGENT_BUDGET: Duration = Duration::from_secs(300);

/// The budget this composition will actually enforce.
///
/// Ordinary builds always answer [`SUBAGENT_BUDGET`]. The override exists under
/// the same named testkit feature the loopback provider endpoint uses, and for
/// the same reason: a five-minute budget cannot be reached inside a gate, so
/// without it the timeout path would be the one branch here with no witness —
/// asserted by reading the code rather than by running it. It narrows the
/// budget only; it cannot widen it, so no test can grant a child more time than
/// production allows.
fn subagent_budget() -> Duration {
    #[cfg(feature = "loopback-provider-testkit")]
    if let Some(raw) = std::env::var_os("GRAPT_SUBAGENT_BUDGET_MS") {
        if let Some(ms) = raw.to_str().and_then(|value| value.parse::<u64>().ok()) {
            return Duration::from_millis(ms).min(SUBAGENT_BUDGET);
        }
    }
    SUBAGENT_BUDGET
}

/// The furthest line a read may start at.
const READ_MAX_LINE: u64 = 1_000_000_000;
/// Lines in one read page by default, and the most a read may ask for.
const READ_PAGE_LINES: u64 = read_window::READ_LINES;
const SHELL_STREAM_MAX_BYTES: usize = 512 * 1_024;
const SHELL_DEFAULT_TIMEOUT_MS: u64 = 30_000;
const SHELL_MAX_TIMEOUT_MS: u64 = 120_000;

/// The widest integer bound an advertised schema may carry: 2^53 - 1, the
/// largest integer an IEEE 754 double represents exactly. Serving backends
/// reject requests advertising wider bounds, so every published bound is
/// capped here while the runtime decoders keep accepting the full u64 range.
pub(crate) const JSON_SAFE_INTEGER_MAX: u64 = 9_007_199_254_740_991;

trait ProviderFieldSchema {
    fn provider_schema() -> serde_json::Value;
}

impl ProviderFieldSchema for String {
    fn provider_schema() -> serde_json::Value {
        serde_json::json!({"type": "string"})
    }
}

impl ProviderFieldSchema for u64 {
    fn provider_schema() -> serde_json::Value {
        serde_json::json!({"type": "integer", "minimum": 0,
            "maximum": JSON_SAFE_INTEGER_MAX})
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BoundedU64<const MIN: u64, const MAX: u64>(u64);

impl<const MIN: u64, const MAX: u64> BoundedU64<MIN, MAX> {
    const fn get(self) -> u64 {
        self.0
    }
}

impl<'de, const MIN: u64, const MAX: u64> Deserialize<'de> for BoundedU64<MIN, MAX> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = u64::deserialize(deserializer)?;
        if value < MIN || value > MAX {
            return Err(D::Error::custom(format_args!(
                "integer must be between {MIN} and {MAX} inclusive"
            )));
        }
        Ok(Self(value))
    }
}

impl<const MIN: u64, const MAX: u64> ProviderFieldSchema for BoundedU64<MIN, MAX> {
    fn provider_schema() -> serde_json::Value {
        serde_json::json!({"type": "integer", "minimum": MIN.min(JSON_SAFE_INTEGER_MAX),
            "maximum": MAX.min(JSON_SAFE_INTEGER_MAX)})
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct NonEmptyString(String);

impl NonEmptyString {
    fn as_str(&self) -> &str {
        &self.0
    }

    fn into_inner(self) -> String {
        self.0
    }
}

impl<'de> Deserialize<'de> for NonEmptyString {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        if value.is_empty() {
            return Err(D::Error::custom("string must not be empty"));
        }
        Ok(Self(value))
    }
}

impl ProviderFieldSchema for NonEmptyString {
    fn provider_schema() -> serde_json::Value {
        serde_json::json!({"type": "string", "minLength": 1})
    }
}

trait ToolArguments {
    const TOOL_NAME: &'static str;

    fn provider_schema() -> String;
}

fn deserialize_present_non_null<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

macro_rules! tool_arguments {
    (
        $visibility:vis struct $name:ident => $tool_name:ident {
            $(required $required_field:ident: $required_type:ty,)*
            $(optional $optional_field:ident: $optional_type:ty,)*
            $(nullable $nullable_field:ident: $nullable_type:ty,)*
        }
    ) => {
        #[derive(Debug, Deserialize, PartialEq, Eq)]
        #[serde(deny_unknown_fields)]
        $visibility struct $name {
            $($visibility $required_field: $required_type,)*
            $(
                #[serde(default, deserialize_with = "deserialize_present_non_null")]
                $visibility $optional_field: Option<$optional_type>,
            )*
            $(
                #[serde(default)]
                $visibility $nullable_field: Option<$nullable_type>,
            )*
        }

        impl ToolArguments for $name {
            const TOOL_NAME: &'static str = $tool_name;

            fn provider_schema() -> String {
                let mut properties = serde_json::Map::new();
                $(
                    properties.insert(
                        stringify!($required_field).to_owned(),
                        <$required_type as ProviderFieldSchema>::provider_schema(),
                    );
                )*
                $(
                    properties.insert(
                        stringify!($optional_field).to_owned(),
                        <$optional_type as ProviderFieldSchema>::provider_schema(),
                    );
                )*
                $(
                    properties.insert(
                        stringify!($nullable_field).to_owned(),
                        serde_json::json!({"anyOf": [
                            <$nullable_type as ProviderFieldSchema>::provider_schema(),
                            {"type": "null"}
                        ]}),
                    );
                )*
                serde_json::json!({
                    "type": "object",
                    "additionalProperties": false,
                    "properties": properties,
                    "required": [$(stringify!($required_field)),*],
                })
                .to_string()
            }
        }
    };
}

mod agents;
mod codemode;
mod description;
mod diagnostics;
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
    matches!(tool, ask::TOOL | sandbox_access::TOOL)
}

mod plan_mode;
mod sandbox_access;
mod target;
use target::{EffectTarget, PreparedEffect};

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
    target: Mutex<Option<EffectTarget>>,
    mcp: Arc<crate::mcp::McpRegistry>,
    plugins: Arc<crate::dogfood::plugins::PluginRuntime>,
    plugin_generation: Option<Arc<grapt_plugin::PluginGeneration>>,
    session_capabilities: Arc<Mutex<crate::dogfood::session_capabilities::SessionCapabilities>>,
    location: String,
    forms: crate::mcp::elicitation::FormProducer,
    approvals: grapt_api::ApprovalWatch,
    decision_waits: Arc<crate::dogfood::human_input::Waits>,
    state_feedback: Option<crate::dogfood::session_status::RetryFeedback>,
    /// Everything a subagent call needs: the route back to the one execution
    /// owner, and the parent coordinates the child inherits its lineage and
    /// authority from.
    child_seam: crate::dogfood::subagent::ChildSeam,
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
    decision_waits: Arc<crate::dogfood::human_input::Waits>,
    state_feedback: Option<crate::dogfood::session_status::RetryFeedback>,
    /// The catalog this execution planned against, and the registry that holds
    /// the connections it names. Both are needed at execution because a call
    /// must resolve to the SAME route the model was shown.
    published: Arc<crate::mcp::PublishedTools>,
    mcp: Arc<crate::mcp::McpRegistry>,
    plugins: Arc<crate::dogfood::plugins::PluginRuntime>,
    plugin_generation: Option<Arc<grapt_plugin::PluginGeneration>>,
    session_capabilities: Arc<Mutex<crate::dogfood::session_capabilities::SessionCapabilities>>,
    location: String,
    /// The route a subagent tool call uses to run its child through the one
    /// execution owner.
    child_seam: crate::dogfood::subagent::ChildSeam,
    /// The trust level this Session's calls are decided under.
    policy: crate::dogfood::permission_preset::ResolvedPolicy,
    /// Calls currently awaiting human approval that have NOT yet been dispatched
    /// to an effect handler. Cleared immediately inside `consume_and_run` before
    /// `governed.run_effect` begins, so a provider-aborted pending approval is
    /// classified as `EffectFailed` while any dispatched call remains `EffectUnknown`.
    unexecuted_approvals: UnexecutedApprovals,
}

/// A command prefix does not authorize startup profiles or another executable.
fn terminal_prefix_grants(spec: &terminal::ExecSpec) -> bool {
    let native_arguments = if cfg!(windows) {
        spec.arguments
            .iter()
            .map(String::as_str)
            .eq(["/D", "/S", "/C", spec.command.as_str()])
    } else {
        spec.arguments
            .iter()
            .map(String::as_str)
            .eq(["-c", spec.command.as_str()])
    };
    let native_invocation = native_arguments && spec.cmd_shell == cfg!(windows);
    native_invocation && shell_program().is_ok_and(|program| program == spec.program)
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

/// Name the refusal in the words the Session's preset uses for it.
fn permission_start_failure(
    error: grapt_permission::PermissionHttpError,
    preset: grapt_permission::preset::Preset,
) -> PermissionStartFailure {
    let reason = if matches!(
        error,
        grapt_permission::PermissionHttpError::ApprovalUnavailable
    ) {
        ToolFailureReason::ApprovalUnavailable
    } else if matches!(
        error,
        grapt_permission::PermissionHttpError::Denied { layer: "plan", .. }
    ) {
        ToolFailureReason::PlanMode
    } else {
        ToolFailureReason::AuthorityUnavailable
    };
    PermissionStartFailure {
        reason,
        detail: crate::dogfood::permission_preset::refusal(error, preset),
    }
}

impl PermissionToolRunner {
    /// Ask the permission authority about one prepared call. A call this
    /// Session's preset denies is refused in its own words, never asked.
    fn begin(
        &self,
        call: &ToolCallId,
        prepared: &PreparedEffect,
        permission: PermissionId,
        plan: permission_hooks::PermissionPlan,
    ) -> Result<(grapt_permission::PendingToolEffect, PendingDecision), PermissionStartFailure>
    {
        let event = format!("evt_{}", self.ids.mint().as_str())
            .parse()
            .map_err(|_| "tool permission event identity was invalid".to_owned())?;
        let cancellation_event: EventId = format!("evt_{}", self.ids.mint().as_str())
            .parse()
            .map_err(|_| "tool cancellation event identity was invalid".to_owned())?;
        let source = PermissionHttpSource::Tool {
            message_id: self.message.as_str().to_owned(),
            call_id: call.as_str().to_owned(),
        };
        let action = prepared.action.clone();
        let capability = prepared.capability.clone();
        let runner = self.clone();
        let request = permission.clone();
        let pending = crate::dogfood::read_projection::blocking(|| {
            self.gateway.exclusive_blocking(move |inbox| {
                let mut permissions = lock(&runner.permissions);
                let owner = crate::dogfood::permission::permission_owner(&runner.principal);
                let pending = runner
                    .hub
                    .with_permission_approval(
                        &runner.principal,
                        &runner.session,
                        &request,
                        |attached| {
                            permissions.begin_tool(
                                inbox.store_mut(),
                                &runner.authority,
                                capability,
                                &owner,
                                &event,
                                &request,
                                &runner.session,
                                &runner.agent,
                                &plan.layers,
                                &runner.project,
                                &action,
                                &plan.resources,
                                Some(&plan.save),
                                plan.metadata.as_ref(),
                                Some(&source),
                                runner.clock.now().as_millis(),
                                plan.consequences.as_deref(),
                                attached == Some(true),
                            )
                        },
                    )
                    .map_err(|error| error.to_string())?
                    .map_err(|error| permission_start_failure(error, runner.policy.preset))?;
                crate::dogfood::input_events::publish_id(
                    inbox,
                    &runner.hub,
                    &runner.session,
                    &event,
                );
                Ok::<_, PermissionStartFailure>(pending)
            })
        })
        .map_err(|error| error.to_string())??;
        let mut guard = PendingDecision {
            permission,
            session: self.session.clone(),
            principal: self.principal.clone(),
            event: cancellation_event,
            permissions: Arc::clone(&self.permissions),
            authority: Arc::clone(&self.authority),
            gateway: self.gateway.clone(),
            clock: Arc::clone(&self.clock),
            hub: Arc::clone(&self.hub),
            wait: None,
            armed: pending.awaits_decision(),
        };
        if guard.armed {
            self.unexecuted_approvals.mark_pending(call);
            guard.wait = Some(
                decision_wait::DecisionWait::begin(
                    &self.decision_waits,
                    crate::dogfood::human_input::Kind::Permission,
                )
                .map_err(|error| error.to_string())?
                .with_feedback(self.state_feedback.clone()),
            );
        }
        Ok((pending, guard))
    }
}

struct PendingDecision {
    permission: PermissionId,
    session: SessionId,
    principal: SealedPrincipal,
    event: EventId,
    permissions: Arc<Mutex<PermissionHttpState>>,
    authority: Arc<ToolPermissionAuthority>,
    gateway: InboxGateway,
    clock: Arc<SystemClock>,
    hub: Arc<DogfoodEventHub>,
    wait: Option<decision_wait::DecisionWait>,
    armed: bool,
}

impl PendingDecision {
    fn finish(&mut self) {
        self.armed = false;
        self.release_wait();
    }
    fn release_wait(&mut self) {
        self.wait = None;
    }
}

impl PendingDecision {
    fn cancel(&mut self, reason: grapt_permission::CancelReason) -> Result<bool, String> {
        let principal = self.principal.clone();
        let session = self.session.clone();
        let permission = self.permission.clone();
        let event = self.event.clone();
        let permissions = Arc::clone(&self.permissions);
        let authority = Arc::clone(&self.authority);
        let hub = Arc::clone(&self.hub);
        let now = self.clock.now().as_millis();
        let cancelled = crate::dogfood::read_projection::blocking(|| {
            self.gateway.exclusive_blocking(move |inbox| {
                let owner = crate::dogfood::permission::permission_owner(&principal);
                let committed = lock(&permissions)
                    .cancel_tool_because(
                        inbox.store_mut(),
                        &owner,
                        &session,
                        &permission,
                        &event,
                        now,
                        reason,
                    )
                    .map_err(|error| error.to_string())?;
                if let Some(committed) = committed {
                    authority.cancel(committed);
                    crate::dogfood::input_events::publish_id(inbox, &hub, &session, &event);
                    return Ok(true);
                }
                Ok::<_, String>(false)
            })
        })
        .map_err(|error| error.to_string())??;
        self.finish();
        Ok(cancelled)
    }
}

impl Drop for PendingDecision {
    fn drop(&mut self) {
        if self.armed {
            if let Err(error) = self.cancel(grapt_permission::CancelReason::Interrupted) {
                crate::diagnostics::report(format!(
                    "permission cancellation failed for {} in {}: {error}",
                    self.permission, self.session
                ));
                self.hub.invalidate_session_because(
                    &self.session,
                    "permission cancellation could not be projected",
                );
            }
        }
        self.release_wait();
    }
}

mod ephemeral;
mod executor;
#[cfg(test)]
pub(crate) use executor::{annotate_failure_detail, annotate_success_output};
mod runner;
#[cfg(test)]
use runner::settle_authorized_effect;
pub(crate) use runner::{ToolRunnerContext, ToolRunnerServices};

#[cfg(test)]
fn prepare_effect(
    root: &Path,
    tool: &str,
    input: &BoundedToolInput,
    routes: &std::collections::BTreeMap<String, crate::mcp::McpRoute>,
) -> Result<PreparedEffect, String> {
    let published = crate::mcp::PublishedTools {
        routes: routes.clone(),
        ..crate::mcp::PublishedTools::default()
    };
    prepare_effect_inner(root, tool, input, &published, None, None, &[])
        .map_err(|error| error.to_string())
}

fn prepare_effect_with_plugins(
    root: &Path,
    tool: &str,
    input: &BoundedToolInput,
    published: &crate::mcp::PublishedTools,
    plugins: &crate::dogfood::plugins::PluginRuntime,
    plugin_generation: Option<&grapt_plugin::PluginGeneration>,
    credential_environment: &[String],
) -> Result<PreparedEffect, PreparationError> {
    prepare_effect_inner(
        root,
        tool,
        input,
        published,
        Some(plugins),
        plugin_generation,
        credential_environment,
    )
}

fn prepare_edit(root: &Path, input: &BoundedToolInput) -> Result<PreparedEffect, PreparationError> {
    let args: EditArguments = decode_tool_input(input).map_err(PreparationError::native)?;
    let target = resolve_existing(root, &args.path, true).map_err(PreparationError::native)?;
    let resource = path_text(&target);
    Ok(PreparedEffect {
        capability: filesystem_capability(EffectClass::FilesystemWrite, &resource, true),
        target: EffectTarget::Edit(target),
        action: "fs.modify".to_owned(),
        resource,
    })
}

fn prepare_effect_inner(
    root: &Path,
    tool: &str,
    input: &BoundedToolInput,
    published: &crate::mcp::PublishedTools,
    plugins: Option<&crate::dogfood::plugins::PluginRuntime>,
    plugin_generation: Option<&grapt_plugin::PluginGeneration>,
    credential_environment: &[String],
) -> Result<PreparedEffect, PreparationError> {
    // The internal integration-command effect is resolved before any route so
    // no published plugin or MCP tool can answer for it.
    if tool == INTEGRATION_COMMAND_TOOL {
        return prepare_integration_command(root, input).map_err(PreparationError::Existing);
    }
    // BUILT-INS FIRST. Publication already refuses a qualified name that
    // shadows a built-in, but that guard lives in a different module and a
    // dispatch that consulted routes first would let a route which reached
    // this map by any other path answer for `read`. The built-in owns its
    // name here too, so both sides have to fail before a server can capture
    // one.
    if !BUILTIN_TOOL_NAMES.contains(&tool) {
        // An MCP name is resolved through the ROUTE recorded when it was
        // published, never by taking the qualified string apart: the join
        // character is also the sanitiser, so the name cannot say which half
        // was the server. A name with no route is a name this execution did
        // not publish, and it is refused rather than guessed at.
        if let (Some(plugins), Some(generation)) = (plugins, plugin_generation) {
            if let Some(route) =
                crate::dogfood::plugins::PluginRuntime::route(generation, published, tool)
            {
                return prepare_plugin_effect(root, tool, route, input, plugins)
                    .map_err(PreparationError::Existing);
            }
        }
        if let Some(route) = published.routes.get(tool) {
            return prepare_mcp_effect(root, tool, route, input)
                .map_err(PreparationError::Existing);
        }
    }
    let service = plugins.map_or(root, crate::dogfood::plugins::PluginRuntime::service_root);
    match tool {
        web::FETCH_TOOL => web::prepare(root, input).map_err(PreparationError::native),
        agents::LIST_AGENTS_TOOL => {
            agents::prepare_list(root, input).map_err(PreparationError::native)
        }
        agent_wait::WAIT_AGENT_TOOL => {
            agent_wait::prepare(root, input).map_err(PreparationError::native)
        }
        agent_message::SEND_MESSAGE_TOOL => {
            agent_message::prepare(root, input).map_err(PreparationError::native)
        }
        agent_followup::FOLLOWUP_TASK_TOOL => {
            agent_followup::prepare(root, input).map_err(PreparationError::native)
        }
        WRITE_TOOL | GLOB_TOOL | GREP_TOOL | READ_LINES_TOOL | LIST_TOOL | PATCH_TOOL
        | APPLY_PATCH_TOOL => coding::prepare(root, tool, input).map_err(PreparationError::native),
        READ_TOOL => {
            let args: ReadArguments = decode_tool_input(input).map_err(PreparationError::native)?;
            let target = match resolve_existing(root, &args.path, false) {
                Ok(target) => target,
                Err(error) => {
                    return coding::prepare_missing(root, &args.path, error)
                        .map_err(PreparationError::native)
                }
            };
            let resource = path_text(&target);
            Ok(PreparedEffect {
                capability: filesystem_capability(EffectClass::FilesystemRead, &resource, false),
                target: EffectTarget::Read(target),
                action: "read".to_owned(),
                resource,
            })
        }
        image::TOOL => image::prepare(root, input).map_err(PreparationError::native),
        diagnostics::navigation::TOOL => {
            diagnostics::navigation::prepare(root, service, credential_environment, input)
                .map_err(PreparationError::native)
        }
        EDIT_TOOL => prepare_edit(root, input),
        SUBAGENT_TOOL => {
            delegation::prepare_subagent(root, input).map_err(PreparationError::native)
        }
        agent_interrupt::INTERRUPT_AGENT_TOOL => {
            agent_interrupt::prepare(root, input).map_err(PreparationError::native)
        }
        agent_spawn::SPAWN_AGENT_TOOL => {
            agent_spawn::prepare(root, input).map_err(PreparationError::native)
        }
        skill::SKILL_TOOL => skill::prepare(root, input).map_err(PreparationError::Existing),
        PLAN_TOOL => plan::prepare(root, input).map_err(PreparationError::native),
        ask::TOOL => ask::prepare(root, input).map_err(PreparationError::native),
        HISTORY_TOOL => history::prepare(root, input).map_err(PreparationError::native),
        read_history::TOOL => read_history::prepare(root, input).map_err(PreparationError::native),
        memory::TOOL => memory::prepare(root, input, false),
        sandbox_access::TOOL => sandbox_access::prepare(
            root,
            input,
            shell_environment::Environment::read(service, root, credential_environment)
                .map_err(PreparationError::Existing)?,
        ),
        terminal::EXEC_COMMAND => terminal::prepare_exec(
            root,
            input,
            shell_environment::Environment::read(service, root, credential_environment)
                .map_err(PreparationError::Existing)?,
        )
        .map_err(PreparationError::native),
        terminal::WRITE_STDIN => Err(PreparationError::StdinRequiresRegistry),
        SHELL_TOOL => {
            shell_environment::prepare_shell(root, service, input, credential_environment)
                .map_err(PreparationError::Existing)
        }
        _ => Err(PreparationError::UnknownTool),
    }
}

fn prepare_plugin_effect(
    root: &Path,
    tool: &str,
    route: grapt_plugin::PluginToolRoute,
    input: &BoundedToolInput,
    plugins: &crate::dogfood::plugins::PluginRuntime,
) -> Result<PreparedEffect, String> {
    let arguments: serde_json::Value = serde_json::from_slice(input.as_bytes())
        .map_err(|error| format!("plugin tool arguments are not JSON: {error}"))?;
    let runtime = plugins
        .runtime_identity()
        .ok_or_else(|| "plugin runtime identity is absent".to_owned())?;
    let canonical = grapt_store::event::canonical::canonical_string(&arguments);
    let program = ProgramIdentity::new(
        PathIdentity::canonical(path_text(&runtime.executable)),
        vec![
            route.plugin_id.clone(),
            route.generation.value().to_string(),
            route.callback.to_string(),
            tool.to_owned(),
            canonical,
        ],
        PathIdentity::canonical(path_text(root)),
        Vec::new(),
    );
    let resolved = ResolvedCapability::new(
        EffectClass::ToolInvoke,
        Some(program),
        FilesystemAuthority::new(Vec::new(), Vec::new(), protected_paths(root)),
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    );
    Ok(PreparedEffect {
        capability: CapabilityId::derive(&resolved),
        target: EffectTarget::Plugin { route, arguments },
        action: tool.to_owned(),
        resource: tool.to_owned(),
    })
}

/// Bind an MCP call to a capability the user can meaningfully approve.
///
/// Ratified law C5: approval binds the exact PROGRAM and ARGUMENT VECTOR, and
/// a later argv rewrite is a different capability rather than the approved
/// one. An MCP server is a spawned program, so that law applies literally
/// here: the capability carries the declared command, the tool the server
/// published, and the arguments as canonical JSON.
///
/// The consequence is the one that matters. Approving `github_create_issue`
/// with one set of arguments does not approve it with another, and a
/// declaration repointed at a different command is a different capability
/// rather than a reused approval — so an approval cannot be inherited by a
/// server the user never agreed to run.
fn prepare_mcp_effect(
    root: &Path,
    qualified: &str,
    route: &crate::mcp::McpRoute,
    input: &BoundedToolInput,
) -> Result<PreparedEffect, String> {
    let arguments: serde_json::Value = serde_json::from_slice(input.as_bytes())
        .map_err(|error| format!("MCP tool arguments are not JSON: {error}"))?;
    if !arguments.is_object() {
        return Err("MCP tool arguments must be a JSON object".to_owned());
    }
    // Canonical rather than as-received, so two spellings of one argument set
    // are one capability and cannot be used to dodge a prior refusal.
    let canonical = grapt_store::event::canonical::canonical_string(&arguments);

    // A connection with no recorded program cannot be bound to one, and an
    // approval that binds nothing is not an approval.
    if route.launch.program.is_empty() {
        return Err(format!(
            "MCP server {:?} has no resolved program to bind an approval to",
            route.server
        ));
    }
    let mut argv = route.launch.arguments.clone();
    argv.push(route.tool.as_str().to_owned());
    argv.push(canonical);
    // Bind the capability to this published route. The registry separately
    // permits transport recovery under its immutable declaration grant;
    // a newly published route still has its own capability identity.
    argv.push(format!("connection:{}", route.launch.incarnation));

    // The RESOLVED program and the cwd the child ACTUALLY ran in, not the
    // configured string and not the Session root. `spawn_local` resolves a
    // bare program itself, and binding what was declared rather than what ran
    // would be a capability describing something that never executed.
    let identity = ProgramIdentity::new(
        PathIdentity::canonical(route.launch.program.clone()),
        argv,
        PathIdentity::canonical(route.launch.cwd.clone()),
        Vec::new(),
    );
    let resolved = ResolvedCapability::new(
        EffectClass::ToolInvoke,
        Some(identity),
        FilesystemAuthority::new(Vec::new(), Vec::new(), protected_paths(root)),
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    );
    Ok(PreparedEffect {
        capability: CapabilityId::derive(&resolved),
        target: EffectTarget::Mcp {
            route: route.clone(),
            arguments,
        },
        // The action a user sees is the qualified name, which is also what the
        // model was shown and what a receipt records. One identity, three
        // places, per the oracle's own posture at tool/mcp.ts:114.
        action: qualified.to_owned(),
        resource: format!("{}/{}", route.server, route.tool.as_str()),
    })
}

fn decode_input<T: for<'de> Deserialize<'de>>(input: &BoundedToolInput) -> Result<T, String> {
    decode_tool_input(input).map_err(|error| error.to_string())
}

mod agent_followup;
mod agent_interrupt;
mod agent_message;
mod agent_spawn;
pub(crate) mod agent_wait;
mod call_repair;
mod delegation;
mod effects;
mod memory;
pub(crate) mod read_history;
mod skill;
mod web;
use crate::tools_local::read_window;
use delegation::{run_subagent, SubagentArguments};
use effects::*;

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
