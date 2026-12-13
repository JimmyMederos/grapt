use super::*;
use std::{collections::BTreeMap, sync::Weak};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::application::session_capabilities;
use crate::permission_preset;
use crate::plugin_runtime as plugins;
use crate::subagent;
use crate::{hooks, mcp};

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
    pub child_seam: subagent::ChildSeam,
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

/// How a run outside any turn differs by who asked for it.
struct OutsideTurn {
    origin: shadow::Origin,
    machine_output: bool,
    /// Plugin `hook.execute.before` and `hook.execute.after` run together or not at all.
    plugin_hooks: bool,
    cancellation: Option<ToolCancellation>,
    /// Why an ephemeral Session refuses it.
    ephemeral: &'static str,
}

impl PermissionToolRunner {
    /// Run a host operation that originated inside a plugin callback.
    ///
    /// The outer callback already owns the plugin supervisor exchange, so
    /// attempting `hook.execute.before` again would wait on that same exchange
    /// until its timeout. The operation still enters the ordinary prepared
    /// permission and governed-effect path; only the reentrant plugin hook pass
    /// is omitted.
    pub(crate) fn run_plugin_host_effect(
        &self,
        call: ToolCallId,
        tool: String,
        input: BoundedToolInput,
    ) -> BoxFuture<'static, ToolTerminalOutcome> {
        self.run_outside_turn(
            call,
            tool,
            input,
            OutsideTurn {
                origin: shadow::Origin::PluginHost,
                machine_output: true,
                plugin_hooks: false,
                cancellation: None,
                ephemeral:
                    "plugin host effects are unavailable in ephemeral sessions; no effect ran",
            },
        )
    }

    /// Run a command a person typed into their Session, outside any turn.
    /// It takes the ordinary plugin-callback, prepared permission and
    /// governed-effect path, and its output reads as a model-facing shell
    /// result: any exit code completes, ending with that code. Firing
    /// `cancellation` stops the command; the run returns once its process
    /// group is reaped.
    pub(crate) fn run_user_shell(
        &self,
        call: ToolCallId,
        input: BoundedToolInput,
        cancellation: ToolCancellation,
    ) -> BoxFuture<'static, ToolTerminalOutcome> {
        self.run_outside_turn(
            call,
            SHELL_TOOL.to_owned(),
            input,
            OutsideTurn {
                origin: shadow::Origin::User,
                machine_output: false,
                plugin_hooks: true,
                cancellation: Some(cancellation),
                ephemeral:
                    "direct shell commands are unavailable in ephemeral sessions; no command ran",
            },
        )
    }

    fn run_outside_turn(
        &self,
        call: ToolCallId,
        tool: String,
        input: BoundedToolInput,
        options: OutsideTurn,
    ) -> BoxFuture<'static, ToolTerminalOutcome> {
        if self.planning() {
            return self.early_failure(
                &tool,
                ToolFailureReason::PlanMode,
                grapt_permission::session_mode::REFUSAL.into(),
            );
        }
        if self.ephemeral {
            return self.early_failure(
                &tool,
                ToolFailureReason::EffectFailed,
                options.ephemeral.into(),
            );
        }
        let runner = self.clone();
        Box::pin(async move {
            let observation = runner
                .shadow
                .dispatch(&runner.session, None, options.origin, &tool);
            if let Some(refused) = runner.repeated_key(&tool, &input, observation.as_deref()) {
                return finished(observation, refused.await);
            }
            let run = ToolRunOptions {
                machine_output: options.machine_output,
                plugin_hooks: options.plugin_hooks,
                hook: crate::hooks::HookResult::default(),
                observation: observation.clone(),
                cancellation: options.cancellation,
                typed_input: matches!(options.origin, shadow::Origin::User),
            };
            // The plugin input callback runs exactly when its after hook does.
            let outcome = if options.plugin_hooks {
                runner
                    .apply_input_callbacks(None, call, tool, input, run, None)
                    .await
            } else {
                runner
                    .run_prepared(None, call, tool, input, run, None)
                    .await
            };
            finished(observation, outcome)
        })
    }

    pub(super) fn run_for_output(
        &self,
        attempt: Option<grapt_types::PhysicalAttemptId>,
        call: ToolCallId,
        tool: String,
        input: BoundedToolInput,
        origin: shadow::Origin,
        nested: Option<grapt_runtime::NestedTools>,
    ) -> BoxFuture<'static, ToolTerminalOutcome> {
        if self.planning() && !plan_mode::allows_tool(&tool) {
            return self.early_failure(
                &tool,
                ToolFailureReason::PlanMode,
                grapt_permission::session_mode::REFUSAL.into(),
            );
        }
        // Refuse before callbacks, preparation, permissions, or external work.
        // The integration-command effect runs only a plugin method's declared
        // argv through `run_plugin_host_effect`; no model or CodeMode call can
        // name it.
        if tool == INTEGRATION_COMMAND_TOOL {
            return self.early_failure(
                &tool,
                ToolFailureReason::EffectFailed,
                "plugin_integration_command is a product-internal effect, not a tool; no command ran"
                    .into(),
            );
        }
        if self.ephemeral {
            if let Err(detail) = ephemeral::ensure_supported(&tool) {
                return self.early_failure(
                    &tool,
                    ToolFailureReason::EffectFailed,
                    detail.to_string(),
                );
            }
        }
        let runner = self.clone();
        Box::pin(async move {
            let observation =
                runner
                    .shadow
                    .dispatch(&runner.session, attempt.as_ref(), origin, &tool);
            if let Some(refused) = runner.repeated_key(&tool, &input, observation.as_deref()) {
                return finished(observation, refused.await);
            }
            // Before hooks, preparation and permissions: every later check
            // sees the repaired call.
            let (input, repair) = call_repair::repair(&tool, input);
            if let (Some(repair), Some(observation)) = (repair, &observation) {
                observation.repaired(repair);
            }
            let outcome = runner
                .apply_input_callbacks(
                    attempt,
                    call,
                    tool,
                    input,
                    ToolRunOptions {
                        machine_output: matches!(origin, shadow::Origin::Nested),
                        plugin_hooks: true,
                        hook: crate::hooks::HookResult::default(),
                        observation: observation.clone(),
                        cancellation: None,
                        typed_input: false,
                    },
                    nested,
                )
                .await;
            finished(observation, outcome)
        })
    }

    fn apply_input_callbacks(
        &self,
        attempt: Option<grapt_types::PhysicalAttemptId>,
        call: ToolCallId,
        tool: String,
        input: BoundedToolInput,
        options: ToolRunOptions,
        nested: Option<grapt_runtime::NestedTools>,
    ) -> BoxFuture<'static, ToolTerminalOutcome> {
        let runner = self.clone();
        Box::pin(async move {
            let input_value = match serde_json::from_slice::<serde_json::Value>(input.as_bytes()) {
                Ok(value) => value,
                Err(error) => {
                    return runner
                        .early_failure(
                            &tool,
                            ToolFailureReason::EffectFailed,
                            format!("tool input is invalid JSON: {error}"),
                        )
                        .await;
                }
            };
            let typed = options.typed_input.then(|| input_value.clone());
            let event = serde_json::json!({
                "tool": tool,
                "sessionID": runner.session.as_str(),
                "agent": runner.agent.as_str(),
                "messageID": runner.message.as_str(),
                "callID": call.as_str(),
                "input": input_value,
            });
            let input = match runner.plugin_generation.as_deref() {
                Some(generation) => {
                    match runner
                        .plugins
                        .apply_callbacks(
                            (generation, "tool", "hook.execute.before"),
                            event,
                            super::executor::hook_authority(
                                &runner.principal,
                                &runner.session,
                                &runner.agent,
                                &runner.message,
                                &call,
                            ),
                            crate::plugin_runtime::OnCallbackFailure::Refuse,
                        )
                        .await
                    {
                        Ok(Some(event)) => {
                            let Some(value) = event.get("input") else {
                                return runner
                                    .early_failure(
                                        &tool,
                                        ToolFailureReason::EffectFailed,
                                        "plugin tool before hook removed the input".to_owned(),
                                    )
                                    .await;
                            };
                            if typed.as_ref().is_some_and(|typed| typed != value) {
                                return runner
                                    .early_failure(
                                        &tool,
                                        ToolFailureReason::EffectFailed,
                                        "a plugin before hook rewrote the typed command; it did not run".to_owned(),
                                    )
                                    .await;
                            }
                            let bytes = match serde_json::to_vec(value) {
                                Ok(bytes) => bytes,
                                Err(error) => {
                                    return runner.early_failure(&tool,
                                    ToolFailureReason::EffectFailed,
                                    format!("plugin tool before hook returned invalid input: {error}"),
                                )
                                .await;
                                }
                            };
                            match BoundedToolInput::new(bytes) {
                                Ok(input) => input,
                                Err(error) => {
                                    return runner.early_failure(&tool,
                                    ToolFailureReason::EffectFailed,
                                    format!("plugin tool before hook exceeded the input bound: {error}"),
                                )
                                .await;
                                }
                            }
                        }
                        Ok(None) => input,
                        Err(error) => {
                            return runner
                                .early_failure(
                                    &tool,
                                    ToolFailureReason::EffectFailed,
                                    format!("plugin tool before hook failed: {error}"),
                                )
                                .await;
                        }
                    }
                }
                None => input,
            };
            runner
                .run_prepared(attempt, call, tool, input, options, nested)
                .await
        })
    }

    pub(super) async fn prepare_and_authorize(
        &self,
        attempt: Option<grapt_types::PhysicalAttemptId>,
        call: ToolCallId,
        tool: String,
        input: BoundedToolInput,
        options: ToolRunOptions,
        nested: Option<grapt_runtime::NestedTools>,
    ) -> ToolTerminalOutcome {
        if !self.policy.permits_agent_tool(&tool) {
            return self
                .early_failure(
                    &tool,
                    ToolFailureReason::AuthorityUnavailable,
                    "tool is excluded by this agent or an ancestor's tool list".to_owned(),
                )
                .await;
        }
        if self.ephemeral {
            if let Err(detail) = ephemeral::ensure_supported(&tool) {
                return self
                    .early_failure(&tool, ToolFailureReason::EffectFailed, detail.to_string())
                    .await;
            }
        }
        // Every published MCP or plugin tool keeps its original schema on
        // ordinary model calls as well as CodeMode/machine-output calls.
        if let Err(error) = schema::validate_published(&self.published, &tool, input.as_bytes()) {
            if options.hook.input.is_some() {
                return self.rejected_hook_input(&tool, error).await;
            }
            return self
                .early_failure(
                    &tool,
                    ToolFailureReason::EffectFailed,
                    format!("tool input does not match its published schema: {error}"),
                )
                .await;
        }
        let preparation = self.prepare_tool_effect(&tool, &input, nested).await;
        let mut prepared = match preparation {
            Ok(prepared) => prepared,
            Err(error) => {
                return self
                    .preparation_failure(&tool, options.hook.input.is_some(), error)
                    .await;
            }
        };
        if self.policy.denies_memory_write() && prepared.action == "memory.write" {
            return self
                .early_failure(
                    &tool,
                    ToolFailureReason::AuthorityUnavailable,
                    "memory.write is denied by the agent permission policy; do not repeat the call"
                        .to_owned(),
                )
                .await;
        }
        if let EffectTarget::TerminalExec(spec) = &mut prepared.target {
            if let Err(error) = self.terminals.prepare_grants(&self.project, spec) {
                return self
                    .early_failure(
                        &tool,
                        ToolFailureReason::AuthorityUnavailable,
                        error.to_string(),
                    )
                    .await;
            }
        }
        self.authorize_with_hooks(attempt, call, tool, input, options, prepared)
            .await
    }

    async fn prepare_tool_effect(
        &self,
        tool: &str,
        input: &BoundedToolInput,
        nested: Option<grapt_runtime::NestedTools>,
    ) -> Result<PreparedEffect, PreparationError> {
        if self.planning() && tool == SHELL_TOOL {
            plan_mode::prepare_git(&self.root, input)
        } else if self.planning() && tool == memory::TOOL {
            memory::prepare(&self.root, input, true)
        } else if self.ephemeral {
            ephemeral::prepare(
                &self.root,
                self.plugins.service_root(),
                tool,
                input,
                &self.credential_environment,
                &self.session,
                lock(&self.permissions).msys_session_granted(&self.session),
            )
        } else if tool == terminal::WRITE_STDIN {
            self.terminals
                .prepare_stdin(&self.root, &self.session, input)
                .await
                .map_err(PreparationError::native)
        } else if tool == diagnostics::navigation::TOOL {
            self.prepare_lsp(input).await
        } else if tool == EXECUTE_TOOL {
            codemode::prepare(&self.published, input, nested).map_err(PreparationError::native)
        } else if matches!(
            tool,
            SHELL_TOOL | terminal::EXEC_COMMAND | sandbox_access::TOOL
        ) {
            shell_environment::prepare_session(
                &self.root,
                self.plugins.service_root(),
                tool,
                input,
                &self.credential_environment,
                &self.session,
                lock(&self.permissions).msys_session_granted(&self.session),
            )
        } else {
            prepare_effect_with_plugins(
                &self.root,
                tool,
                input,
                &self.published,
                &self.plugins,
                self.plugin_generation.as_deref(),
                &self.credential_environment,
            )
        }
    }

    async fn prepare_lsp(
        &self,
        input: &BoundedToolInput,
    ) -> Result<PreparedEffect, PreparationError> {
        let root = self.root.clone();
        let service = self.plugins.service_root().to_path_buf();
        let credentials = self.credential_environment.clone();
        let input = input.clone();
        tokio::task::spawn_blocking(move || {
            diagnostics::navigation::prepare(&root, &service, &credentials, &input)
        })
        .await
        .map_err(PreparationError::native)?
        .map_err(PreparationError::native)
    }

    async fn preparation_failure(
        &self,
        tool: &str,
        hook_replaced_input: bool,
        error: PreparationError,
    ) -> ToolTerminalOutcome {
        if matches!(&error, PreparationError::PlanMode) {
            return self
                .early_failure(tool, ToolFailureReason::PlanMode, error.to_string())
                .await;
        }
        let error = error.to_string();
        if hook_replaced_input {
            return self.rejected_hook_input(tool, &error).await;
        }
        let detail = if sandbox::receipt(&error).is_some() {
            error
        } else {
            format!("tool preparation failed: {error}")
        };
        self.early_failure(tool, ToolFailureReason::EffectFailed, detail)
            .await
    }

    async fn authorize_with_hooks(
        &self,
        attempt: Option<grapt_types::PhysicalAttemptId>,
        call: ToolCallId,
        tool: String,
        input: BoundedToolInput,
        mut options: ToolRunOptions,
        prepared: PreparedEffect,
    ) -> ToolTerminalOutcome {
        let _edit = if let EffectTarget::Edit(path) = &prepared.target {
            match self.edits.enter(path).await {
                Ok(permit) => Some(permit),
                Err(error) => {
                    return self
                        .early_failure(
                            &tool,
                            ToolFailureReason::AuthorityUnavailable,
                            error.to_string(),
                        )
                        .await;
                }
            }
        } else {
            None
        };
        let mut plan = match self.permission_plan(&prepared, &input, options.hook.permission) {
            Ok(plan) => plan,
            Err(error) => return self.early_failure(&tool, error.reason, error.detail).await,
        };
        if let Some(hooks) = &self.hooks {
            let decision = async {
                if !self.needs_permission_hook(&plan, &prepared).await? {
                    return Ok(crate::hooks::HookResult::default());
                }
                let value = serde_json::from_slice(input.as_bytes())
                    .map_err(|_| "permission hook input is invalid JSON")?;
                let alias = self
                    .published
                    .routes
                    .get(&tool)
                    .map(|route| format!("mcp__{}__{}", route.server, route.tool.as_str()));
                hooks
                    .fire_tool(
                        crate::hooks::Event::PermissionRequest,
                        &self.session,
                        (&tool, &call),
                        &value,
                        alias.as_deref(),
                    )
                    .await
                    .map_err(|error| error.to_string())
            }
            .await;
            match decision {
                Ok(output) => {
                    hook_decision::layers(&mut plan.layers, &plan.checks, output.permission);
                    sandbox_access::consent_layers(&mut plan.layers, &plan.checks);
                    options.hook.notes.extend(output.notes);
                }
                Err(reason) => {
                    return self
                        .early_failure(
                            &tool,
                            ToolFailureReason::EffectFailed,
                            format!("PermissionRequest hook refused; no effect ran: {reason}"),
                        )
                        .await
                }
            }
        }
        self.authorize_prepared(
            PreparedCall {
                attempt,
                call,
                tool,
                input,
            },
            options,
            prepared,
            plan,
        )
        .await
    }

    fn project_executor(
        &self,
        target: EffectTarget,
        tool: String,
        attempt: Option<grapt_types::PhysicalAttemptId>,
        options: ToolRunOptions,
        approvals: grapt_api::ApprovalWatch,
    ) -> ProjectToolExecutor {
        ProjectToolExecutor {
            observation: options.observation,
            pre_annotations: options.hook.notes,
            credential_environment: self.credential_environment.clone(),
            machine_output: options.machine_output,
            ephemeral: self.ephemeral,
            hooks: self.hooks.as_ref().map(Arc::clone),
            checkpoint_root: self.checkpoint_root.clone(),
            workers: Arc::clone(&self.workers),
            terminals: Arc::clone(&self.terminals),
            ids: Arc::clone(&self.ids),
            artifact_store: Arc::clone(&self.artifacts),
            gateway: self.gateway.clone(),
            sandbox_worktree_notices: self.sandbox_worktree_notices.clone(),
            mcp: Arc::clone(&self.mcp),
            plugins: Arc::clone(&self.plugins),
            plugin_generation: options
                .plugin_hooks
                .then(|| self.plugin_generation.as_ref().map(Arc::clone))
                .flatten(),
            session_capabilities: Arc::clone(&self.session_capabilities),
            location: self.location.clone(),
            root: self.root.clone(),
            target: Mutex::new(Some((target, diagnostics::Consent(self.policy.clone())))),
            child_seam: Arc::clone(&self.child_seam),
            parent: self.session.clone(),
            message: self.message.clone(),
            agent: self.agent.clone(),
            tool,
            principal: self.principal.clone(),
            forms: crate::mcp::elicitation::FormProducer {
                gateway: self.gateway.clone(),
                ids: Arc::clone(&self.ids),
                clock: Arc::clone(&self.clock),
                hub: Arc::clone(&self.hub),
                hooks: self
                    .hooks
                    .as_ref()
                    .map(|hooks| (self.session.clone(), Arc::clone(hooks))),
            },
            attempt,
            approvals,
            decision_waits: Arc::clone(&self.decision_waits),
            state_feedback: self.state_feedback.clone(),
        }
    }

    /// Mint the permission, watch its approvers and register the pending
    /// decision, in that order. A refusal is the early failure to return.
    fn open_permission(
        &self,
        call: &ToolCallId,
        prepared: &PreparedEffect,
        plan: permission_hooks::PermissionPlan,
        tool: &str,
        refused: Option<&sandbox::Receipt>,
    ) -> Result<PermissionRequest, BoxFuture<'static, ToolTerminalOutcome>> {
        let permission: PermissionId = match format!("per_{}", self.ids.mint().as_str()).parse() {
            Ok(permission) => permission,
            Err(_) => {
                return Err(self.early_failure(
                    tool,
                    ToolFailureReason::AuthorityUnavailable,
                    refusal_detail(refused, "tool permission identity was invalid"),
                ))
            }
        };
        let location = self.approval_location.clone();
        let approval_watch = if needs_interactive_approver(tool) {
            self.hub.watch_interactive_approvals(
                &self.principal,
                &self.session,
                &permission,
                location,
            )
        } else {
            self.hub
                .watch_approvals(&self.principal, &self.session, &permission, location)
        };
        let approvals = match approval_watch {
            Ok(watch) => watch,
            Err(error) => {
                return Err(self.early_failure(
                    tool,
                    ToolFailureReason::AuthorityUnavailable,
                    refusal_detail(refused, &error.to_string()),
                ))
            }
        };
        match self.begin(call, prepared, permission, plan) {
            Ok((pending, guard)) => Ok(PermissionRequest {
                approvals,
                pending,
                guard,
            }),
            Err(error) => {
                Err(self.early_failure(tool, error.reason, refusal_detail(refused, &error.detail)))
            }
        }
    }

    fn authorize_prepared(
        &self,
        invocation: PreparedCall,
        mut options: ToolRunOptions,
        prepared: PreparedEffect,
        plan: permission_hooks::PermissionPlan,
    ) -> BoxFuture<'static, ToolTerminalOutcome> {
        let PreparedCall {
            attempt,
            call,
            tool,
            input,
        } = invocation;
        if let Some(observation) = &options.observation {
            observation.prepared(&prepared.target);
        }
        let refused = msys_refusal_receipt(&prepared.target);
        let PermissionRequest {
            approvals,
            pending,
            guard,
        } = match self.open_permission(&call, &prepared, plan, &tool, refused.as_ref()) {
            Ok(request) => request,
            Err(refusal) => return refusal,
        };
        let waiting_hooks = self.hooks.as_ref().map(Arc::clone);
        let hook_session = self.session.clone();
        let authorization_observation = options.observation.clone();
        let external = options.cancellation.take();
        let governed = GovernedToolRunner::new(
            Arc::new(self.project_executor(
                prepared.target,
                tool,
                attempt,
                options,
                approvals.clone(),
            )),
            Arc::clone(&self.artifacts),
        );
        let (progress, _drain) = BoundedProgressSink::channel();
        // A caller's signal stops the effect and awaits its cleanup. Without
        // one, the sender is held for the effect's lifetime so the channel
        // reads as open: an interrupt drops this future, and each effect's
        // drop guard is what cancels its external work.
        let (cancel, cancellation) = match external {
            Some(cancellation) => (None, cancellation),
            None => {
                let (cancel, cancellation) = ToolCancellation::channel();
                (Some(cancel), cancellation)
            }
        };
        let failure_artifacts = Arc::clone(&self.artifacts);
        let unexecuted_approvals = self.unexecuted_approvals.clone();
        Box::pin(async move {
            let _cancel = cancel;
            let waiting = pending.awaits_decision();
            if waiting {
                if let Err(reason) = announce_wait(waiting_hooks, &hook_session).await {
                    unexecuted_approvals.clear(&call);
                    return captured_failure(
                        &failure_artifacts,
                        ToolFailureReason::EffectFailed,
                        &refusal_detail(
                            refused.as_ref(),
                            &format!("permission wait hook failed; no effect ran: {reason}"),
                        ),
                    );
                }
            }
            let call_for_cleanup = call.clone();
            let stop = cancellation.clone();
            let unexecuted_for_dispatch = unexecuted_approvals.clone();
            // Clear pending-approval status inside consume_and_run BEFORE
            // entering governed.run_effect so any abort after dispatch fails
            // closed with EffectUnknown.
            let authorization = pending.consume_and_run(move |capability| {
                unexecuted_for_dispatch.clear(&call);
                if let Some(observation) = authorization_observation {
                    observation.authorized();
                }
                governed.run_effect(capability, call, input, progress, cancellation)
            });
            await_permission_and_settle(
                authorization,
                PermissionWait {
                    approvals,
                    waiting,
                    guard,
                    stop,
                },
                unexecuted_approvals,
                call_for_cleanup,
                failure_artifacts,
                refused,
            )
            .await
        })
    }
}

/// One tool call as its model made it, ready to ask for permission.
struct PreparedCall {
    attempt: Option<grapt_types::PhysicalAttemptId>,
    call: ToolCallId,
    tool: String,
    input: BoundedToolInput,
}

/// A permission decision in progress, and what ends it without an answer.
struct PermissionWait {
    approvals: grapt_api::ApprovalWatch,
    waiting: bool,
    guard: PendingDecision,
    stop: ToolCancellation,
}

/// An opened permission request: its approver watch, the pending effect and
/// the decision guard that settles it.
struct PermissionRequest {
    approvals: grapt_api::ApprovalWatch,
    pending: grapt_permission::PendingToolEffect,
    guard: PendingDecision,
}

/// The pending receipt of a shell or terminal effect that names MSYS
/// executables; every refusal before dispatch carries it.
fn msys_refusal_receipt(target: &EffectTarget) -> Option<sandbox::Receipt> {
    match target {
        EffectTarget::Shell { environment, .. } if !environment.msys_executables().is_empty() => {
            Some(environment.pending_receipt())
        }
        EffectTarget::TerminalExec(spec) if !spec.environment.msys_executables().is_empty() => {
            Some(spec.environment.pending_receipt())
        }
        _ => None,
    }
}

/// Fire the waiting-for-input hook, when hooks are configured.
async fn announce_wait(
    hooks: Option<Arc<crate::hooks::HookRuntime>>,
    session: &SessionId,
) -> Result<(), crate::hooks::HookDispatchError> {
    match hooks {
        Some(hooks) => hooks
            .dispatch(
                crate::hooks::Event::WaitingForInput,
                session,
                None,
                None,
                None,
            )
            .await
            .map(drop),
        None => Ok(()),
    }
}

async fn await_permission_and_settle<F>(
    authorization: F,
    wait: PermissionWait,
    unexecuted_approvals: UnexecutedApprovals,
    call: ToolCallId,
    failure_artifacts: Arc<FilesystemArtifactStore>,
    refused: Option<sandbox::Receipt>,
) -> ToolTerminalOutcome
where
    F: std::future::Future<
        Output = Result<BoxFuture<'static, ToolTerminalOutcome>, ToolAuthorizationError>,
    >,
{
    let PermissionWait {
        mut approvals,
        waiting,
        mut guard,
        stop,
    } = wait;
    tokio::pin!(authorization);
    let authorized = tokio::select! {
        biased;
        authorized = &mut authorization => authorized,
        availability = approvals.unavailable(), if waiting => {
            match guard.cancel(grapt_permission::CancelReason::ApprovalUnavailable) {
                Ok(false) => authorization.await, // An already-committed reply wins.
                Ok(true) => {
                    unexecuted_approvals.clear(&call);
                    let (reason, detail) = if availability.is_ok() {
                        (ToolFailureReason::ApprovalUnavailable,
                         "approval connection lost: no matching approver remains; no effect ran")
                    } else {
                        (ToolFailureReason::AuthorityUnavailable,
                         "approval availability could not be read; no effect ran")
                    };
                    return captured_failure(&failure_artifacts, reason,
                        &refusal_detail(refused.as_ref(), detail));
                }
                Err(error) => {
                    unexecuted_approvals.clear(&call);
                    return captured_failure(&failure_artifacts, ToolFailureReason::AuthorityUnavailable,
                        &refusal_detail(refused.as_ref(), &format!("approval unavailable; pending permission settlement failed: {error}; no effect ran")));
                }
            }
        }
        // A stop while the ask is open cancels the ask; nothing ran.
        by = stop_signal(stop), if waiting => {
            match guard.cancel(grapt_permission::CancelReason::Interrupted) {
                Ok(false) => authorization.await, // An already-committed reply wins.
                Ok(true) => {
                    unexecuted_approvals.clear(&call);
                    return ToolTerminalOutcome::Cancelled { by };
                }
                Err(error) => {
                    unexecuted_approvals.clear(&call);
                    return captured_failure(&failure_artifacts, ToolFailureReason::AuthorityUnavailable,
                        &refusal_detail(refused.as_ref(), &format!("stopped while waiting for permission; pending permission settlement failed: {error}; no effect ran")));
                }
            }
        }
    };
    // Remove on every non-aborted settlement path (including denial/rejection).
    unexecuted_approvals.clear(&call);
    guard.finish();
    drop(approvals);
    settle_authorized_effect(authorized, &failure_artifacts, refused.as_ref()).await
}

/// Resolves once `stop` is fired; never, if its sender goes away unfired.
async fn stop_signal(mut stop: ToolCancellation) -> grapt_types::InterruptionSource {
    loop {
        if let Some(by) = stop.cancelled_by() {
            return by;
        }
        if stop.changed().await.is_none() && stop.cancelled_by().is_none() {
            return std::future::pending().await;
        }
    }
}

pub(super) async fn settle_authorized_effect(
    authorized: Result<BoxFuture<'static, ToolTerminalOutcome>, ToolAuthorizationError>,
    artifacts: &FilesystemArtifactStore,
    refused: Option<&sandbox::Receipt>,
) -> ToolTerminalOutcome {
    match authorized {
        Ok(effect) => effect.await,
        Err(ToolAuthorizationError::ApprovalUnavailable(_)) => captured_failure(
            artifacts, ToolFailureReason::ApprovalUnavailable,
            &refusal_detail(refused, "approval unavailable (headless): no matching approver is attached; no effect ran"),
        ),
        Err(ToolAuthorizationError::Rejected(_)) => captured_failure(
            artifacts,
            ToolFailureReason::AuthorityUnavailable,
            &refusal_detail(refused, "the permission request was rejected; do not repeat the call unless the decision changes"),
        ),
        Err(error) => captured_failure(
            artifacts,
            ToolFailureReason::AuthorityUnavailable,
            &refusal_detail(refused, &format!("tool authorization failed: {error}")),
        ),
    }
}

pub(super) fn refusal_detail(receipt: Option<&sandbox::Receipt>, detail: &str) -> String {
    receipt.map_or_else(
        || detail.to_owned(),
        |receipt| native_failure::format(SHELL_TOOL, false, &receipt.error(detail), &[]),
    )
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
        let refusal = call_repair::screen(tool, input, || self.serves(tool))?;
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
        let refusal = call_repair::repeated(tool, input)?;
        Some(self.refuse(tool, refusal, observation))
    }

    fn refuse(
        &self,
        tool: &str,
        refusal: call_repair::Refusal,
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

/// A dispatch's outcome, after its shadow observation records it.
fn finished(
    observation: Option<Arc<shadow::Dispatch>>,
    outcome: ToolTerminalOutcome,
) -> ToolTerminalOutcome {
    if let Some(observation) = observation {
        observation.finish(&outcome);
    }
    outcome
}
