mod authorize;
mod dispatch;
mod prepare;

#[cfg(test)]
pub(super) use authorize::{refusal_detail, settle_authorized_effect};

use super::*;
use std::{collections::BTreeMap, sync::Weak};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::application::session_capabilities;
use crate::plugin_runtime as plugins;
use crate::{hooks, permission_preset};
use grapt_extensions::mcp;

/// Coordinates and policy admitted for this execution's tool calls.
pub(crate) struct ToolRunnerContext {
    pub root: PathBuf,
    pub session: SessionId,
    pub message: MessageId,
    pub agent: AgentId,
    pub principal: SealedPrincipal,
    pub project: ProjectId,
    pub location: String,
    pub approval_location: grapt_types::LocationRef,
    pub policy: permission_preset::ResolvedPolicy,
    pub credential_environment: Vec<String>,
}

/// Execution-owned adapters shared by provider and plugin dispatch.
pub(crate) struct ToolRunnerServices {
    pub permissions: Arc<Mutex<PermissionHttpState>>,
    pub authority: Arc<ToolPermissionAuthority>,
    pub gateway: InboxGateway,
    pub ids: Arc<OsRandomIds>,
    pub clock: Arc<SystemClock>,
    pub artifacts: Arc<FilesystemArtifactStore>,
    pub hub: Arc<DogfoodEventHub>,
    pub published: Arc<mcp::PublishedTools>,
    pub mcp: Arc<mcp::McpRegistry>,
    pub plugins: Arc<plugins::PluginRuntime>,
    pub session_capabilities: Arc<Mutex<session_capabilities::SessionCapabilities>>,
    pub child_seam: crate::application::tool_seam::ChildSeam,
    pub worker_registry: Arc<WorkerRegistry>,
    pub terminals: Arc<TerminalRegistry>,
}

/// The turn's concurrent calls share a permit for each resolved edit path.
/// No file contents or approval preview are read until the permit is held.
#[derive(Default)]
pub(super) struct EditQueue(Mutex<BTreeMap<PathBuf, Weak<Semaphore>>>);

impl EditQueue {
    async fn enter(&self, path: &Path) -> Result<OwnedSemaphorePermit, tokio::sync::AcquireError> {
        let permit = {
            let mut active = lock(&self.0);
            active.retain(|_, queue| queue.strong_count() > 0);
            if let Some(queue) = active.get(path).and_then(Weak::upgrade) {
                queue
            } else {
                let queue = Arc::new(Semaphore::new(1));
                active.insert(path.to_path_buf(), Arc::downgrade(&queue));
                queue
            }
        };
        permit.acquire_owned().await
    }
}

impl ToolRunner for PermissionToolRunner {
    fn is_composition(&self, tool: &str) -> bool {
        tool == EXECUTE_TOOL
    }
    fn settle_attempt(&self) -> BoxFuture<'static, bool> {
        let workers = Arc::clone(&self.workers);
        Box::pin(async move { workers.settle().await })
    }
    fn known_unexecuted(&self, call: &ToolCallId) -> bool {
        self.unexecuted_approvals.take_if_unexecuted(call)
    }
    fn run_with_nested(
        &self,
        attempt: Option<grapt_types::PhysicalAttemptId>,
        call: ToolCallId,
        tool: String,
        input: BoundedToolInput,
        nested: Option<grapt_runtime::NestedTools>,
    ) -> BoxFuture<'static, ToolTerminalOutcome> {
        self.run_for_output(attempt, call, tool, input, shadow::Origin::Direct, nested)
    }
    fn decision_waits(&self) -> Option<tokio::sync::watch::Receiver<u32>> {
        Some(self.decision_waits.subscribe())
    }
    fn run(
        &self,
        call: ToolCallId,
        tool: String,
        input: BoundedToolInput,
    ) -> BoxFuture<'static, ToolTerminalOutcome> {
        self.run_with_attempt(None, call, tool, input)
    }

    /// THE ATTEMPT ENTERS THE DISPATCH PATH HERE, and nowhere earlier.
    ///
    /// It is owned by the recording side — the durable owner holds the attempt
    /// currently streaming and looks it up when a terminal arrives — so it has
    /// never been available to a tool while the tool ran. `attempt_loop` knows
    /// it at spawn time; this carries it the rest of the way so a nested
    /// elicitation can record WHICH dispatch raised it.
    fn run_with_attempt(
        &self,
        attempt: Option<grapt_types::PhysicalAttemptId>,
        call: ToolCallId,
        tool: String,
        input: BoundedToolInput,
    ) -> BoxFuture<'static, ToolTerminalOutcome> {
        self.run_for_output(attempt, call, tool, input, shadow::Origin::Direct, None)
    }

    fn run_nested(
        &self,
        attempt: Option<grapt_types::PhysicalAttemptId>,
        call: ToolCallId,
        tool: String,
        input: BoundedToolInput,
    ) -> BoxFuture<'static, ToolTerminalOutcome> {
        self.run_for_output(attempt, call, tool, input, shadow::Origin::Nested, None)
    }
}

impl PermissionToolRunner {
    pub(super) fn planning(&self) -> bool {
        self.policy.mode == grapt_types::SessionMode::Plan
    }

    pub(super) fn early_failure(
        &self,
        tool: &str,
        reason: ToolFailureReason,
        detail: String,
    ) -> BoxFuture<'static, ToolTerminalOutcome> {
        let detail = if matches!(
            reason,
            ToolFailureReason::EffectFailed
                | ToolFailureReason::InfrastructureFailed
                | ToolFailureReason::ApprovalUnavailable
        ) && sandbox::receipt(&detail).is_none()
        {
            native_failure::format(tool, true, &detail, &self.credential_environment)
        } else {
            detail
        };
        failed_with_detail(Arc::clone(&self.artifacts), reason, detail)
    }
    pub(crate) fn new(context: ToolRunnerContext, services: ToolRunnerServices) -> Self {
        let ToolRunnerContext {
            root,
            session,
            message,
            agent,
            principal,
            project,
            location,
            approval_location,
            policy,
            credential_environment,
        } = context;
        let ToolRunnerServices {
            permissions,
            authority,
            gateway,
            ids,
            clock,
            artifacts,
            hub,
            published,
            mcp,
            plugins,
            session_capabilities,
            child_seam,
            worker_registry,
            terminals,
        } = services;
        Self {
            shadow: Arc::new(shadow::Ledger::disabled()),
            approval_location,
            ephemeral: false,
            credential_environment,
            hooks: None,
            checkpoint_root: None,
            edits: Arc::default(),
            terminals,
            workers: Arc::new(codemode::Workers::new(worker_registry, session.clone())),
            root,
            session,
            message,
            agent,
            principal,
            project,
            permissions,
            authority,
            sandbox_worktree_notices: SandboxWorktreeNotices::new(
                gateway.clone(),
                Arc::clone(&clock),
                Arc::clone(&ids),
                Arc::clone(&hub),
            ),
            gateway,
            ids,
            clock,
            artifacts,
            hub,
            decision_waits: Arc::new(crate::human_input::Waits::default()),
            state_feedback: None,
            published,
            mcp,
            plugin_generation: (policy.mode == grapt_types::SessionMode::Implement)
                .then(|| plugins.generation())
                .flatten(),
            plugins,
            session_capabilities,
            location,
            child_seam,
            policy,
            unexecuted_approvals: UnexecutedApprovals::default(),
        }
    }

    /// Restrict this runner to foreground tools without harness persistence.
    ///
    /// The caller must supply a volatile inbox and artifact store and select
    /// volatile composition before starting plugins, MCP, or lifecycle hooks.
    /// This is not an OS/provider retention guarantee: coding/shell effects are
    /// intentional user effects, including atomic file-replacement staging.
    /// Automatic checkpoint capture and file undo are unavailable. HTTP/slash
    /// undo routes must also be disabled by the caller.
    pub(crate) fn with_ephemeral(mut self, ephemeral: bool) -> Self {
        self.ephemeral = ephemeral;
        if ephemeral {
            self.shadow = Arc::new(shadow::Ledger::disabled());
            self.hooks = None;
            self.checkpoint_root = None;
            self.plugin_generation = None;
        }
        self
    }

    pub(crate) fn with_shadow_ledger(mut self, ledger: Arc<shadow::Ledger>) -> Self {
        if !self.ephemeral {
            self.shadow = ledger;
        }
        self
    }

    pub(crate) fn with_status_feedback(
        mut self,
        feedback: crate::session_status::RetryFeedback,
    ) -> Self {
        feedback.attach_input_waits(Arc::clone(&self.decision_waits));
        self.state_feedback = Some(feedback);
        self
    }

    pub(crate) fn with_hooks(mut self, runtime: Arc<hooks::HookRuntime>) -> Self {
        if !self.ephemeral && !self.planning() {
            self.hooks = Some(runtime);
        }
        self
    }

    /// Enable automatic before-images on the live patch path. Fixture runners
    /// that invoke effects directly need no service profile.
    pub(crate) fn with_checkpoints(mut self, service_root: PathBuf) -> Self {
        if !self.ephemeral {
            self.checkpoint_root = Some(service_root);
        }
        self
    }
}

impl PermissionToolRunner {
    /// Refuse a model's call that does not fit, before preparation or any
    /// permission work, recording the hint its refusal shows.
    pub(super) fn screened(
        &self,
        tool: &str,
        input: &BoundedToolInput,
        options: &ToolRunOptions,
    ) -> Option<BoxFuture<'static, ToolTerminalOutcome>> {
        if options.hook.input.is_some() {
            return None;
        }
        let refusal = catalog::repair_schemas().screen(tool, input, || self.serves(tool))?;
        Some(self.refuse(tool, refusal, options.observation.as_deref()))
    }

    /// Refuse a builtin call that repeats a JSON key before any plugin
    /// callback, hook or rewrite reads it as a value and keeps one repeat.
    pub(super) fn repeated_key(
        &self,
        tool: &str,
        input: &BoundedToolInput,
        observation: Option<&shadow::Dispatch>,
    ) -> Option<BoxFuture<'static, ToolTerminalOutcome>> {
        let refusal = catalog::repair_schemas().repeated(tool, input)?;
        Some(self.refuse(tool, refusal, observation))
    }

    fn refuse(
        &self,
        tool: &str,
        refusal: grapt_engine::call_repair::Refusal,
        observation: Option<&shadow::Dispatch>,
    ) -> BoxFuture<'static, ToolTerminalOutcome> {
        if let Some(observation) = observation {
            observation.hinted(refusal.hint);
        }
        self.early_failure(tool, ToolFailureReason::EffectFailed, refusal.detail)
    }

    /// Whether any builtin, CodeMode, published MCP route or plugin route
    /// answers for `tool` in this execution.
    fn serves(&self, tool: &str) -> bool {
        catalog::BUILTIN_TOOL_NAMES.contains(&tool)
            || tool == EXECUTE_TOOL
            || self.published.routes.contains_key(tool)
            || self.plugin_generation.as_deref().is_some_and(|generation| {
                crate::plugin_runtime::PluginRuntime::route(generation, &self.published, tool)
                    .is_some()
            })
    }
}
