mod authorize;
mod dispatch;
mod mutation_paths;
mod prepare;

#[cfg(test)]
pub(super) use authorize::{refusal_detail, settle_authorized_effect};
pub(crate) use authorize::{
    LEGACY_PERMISSION_REJECTED_DETAIL, PERMISSION_REJECTED_DETAIL, PERMISSION_REJECTED_REASON,
};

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
    pub approval_input: Option<MessageId>,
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
    fn file_access(&self, tool: &str) -> grapt_runtime::supervisor::FileAccess {
        use grapt_runtime::supervisor::FileAccess;
        let vocabulary = self.vocabulary_for_call(false);
        if let Some(access) = FileAccess::builtin(vocabulary.canonical_for(tool).unwrap_or(tool)) {
            access
        } else if self.serves(tool, &vocabulary) {
            // CodeMode, MCP and plugin calls may run arbitrary file effects.
            // Only their direct call participates in response ordering.
            FileAccess::Command
        } else {
            FileAccess::Independent
        }
    }

    fn mutation_paths(&self, tool: &str, input: &BoundedToolInput) -> Option<Vec<PathBuf>> {
        let vocabulary = self.vocabulary_for_call(false);
        let canonical = vocabulary.canonical_for(tool).unwrap_or(tool);
        let (decoded, _) =
            dispatch::decode_direct_input(&vocabulary, canonical, input.clone()).ok()?;
        mutation_paths::keys(&self.workspace.root, canonical, &decoded)
    }

    fn is_composition(&self, tool: &str) -> bool {
        tool == EXECUTE_TOOL
    }
    fn promote_input(
        &self,
        input: &grapt_types::MessageId,
    ) -> Result<(), grapt_runtime::supervisor::ToolPromotionError> {
        let session = self.scope.session.clone();
        let promoted = input.clone();
        let (owner_input, promoted_metadata) =
            crate::application::read_projection::blocking(|| {
                self.store.gateway.exclusive_blocking(move |inbox| {
                    let owner = inbox.approval_owner_input(&session, &promoted)?;
                    let metadata = inbox.promoted_input(&session, &promoted)?.metadata;
                    Ok::<_, grapt_session::inbox::InboxError>((owner, metadata))
                })
            })
            .map_err(|error| grapt_runtime::supervisor::ToolPromotionError::new(error.to_string()))?
            .map_err(|error| {
                grapt_runtime::supervisor::ToolPromotionError::new(error.to_string())
            })?;
        let override_timeout = grapt_session::inbox::admission::options::background_timeout(
            promoted_metadata.as_ref(),
        )
        .map_err(|error| grapt_runtime::supervisor::ToolPromotionError::new(error.to_owned()))?;
        if let Some(limit) = override_timeout {
            self.workspace.apply_background_timeout(limit);
        }
        self.approvals
            .set_attribution(runtime_context::TurnAttribution {
                message: input.clone(),
                owner_input,
            });
        Ok(())
    }
    fn settle_attempt(&self) -> BoxFuture<'static, bool> {
        self.workspace.settle_workers()
    }
    fn known_unexecuted(&self, call: &ToolCallId) -> bool {
        self.approvals.known_unexecuted(call)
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
        self.approvals.is_plan_mode()
    }

    pub(super) fn current_scope(&self) -> runtime_context::CallScope {
        let mut scope = self.scope.clone();
        scope.message = self.approvals.attribution().message;
        scope
    }

    pub(super) fn early_failure(
        &self,
        tool: &str,
        reason: ToolFailureReason,
        detail: String,
    ) -> BoxFuture<'static, ToolTerminalOutcome> {
        self.early_failure_for_lens(
            tool,
            reason,
            detail,
            &grapt_engine::tool_lens::LensVocabulary::canonical(),
        )
    }

    pub(super) fn early_failure_for_lens(
        &self,
        tool: &str,
        reason: ToolFailureReason,
        detail: String,
        vocabulary: &grapt_engine::tool_lens::LensVocabulary,
    ) -> BoxFuture<'static, ToolTerminalOutcome> {
        let detail = if matches!(
            reason,
            ToolFailureReason::EffectFailed
                | ToolFailureReason::InfrastructureFailed
                | ToolFailureReason::ApprovalUnavailable
        ) && sandbox::receipt(&detail).is_none()
        {
            native_failure::format_for_lens(
                tool,
                true,
                &detail,
                &self.workspace.credential_environment,
                vocabulary,
            )
        } else {
            detail
        };
        failed_with_detail(Arc::clone(&self.store.artifacts), reason, detail)
    }
    pub(crate) fn new(context: ToolRunnerContext, services: ToolRunnerServices) -> Self {
        let ToolRunnerContext {
            root,
            session,
            message,
            approval_input,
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
        let workers = Arc::new(codemode::Workers::new(worker_registry, session.clone()));
        let sandbox_worktree_notices = SandboxWorktreeNotices::new(
            gateway.clone(),
            Arc::clone(&clock),
            Arc::clone(&ids),
            Arc::clone(&hub),
        );
        let plugin_generation = (policy.mode == grapt_types::SessionMode::Implement)
            .then(|| plugins.generation())
            .flatten();
        Self {
            shadow: Arc::new(shadow::Ledger::disabled()),
            hooks: None,
            edits: Arc::default(),
            workspace: runtime_context::ToolWorkspace {
                root,
                ephemeral: false,
                checkpoint_root: None,
                workers,
                terminals,
                sandbox_worktree_notices,
                credential_environment,
                background_lifetime: Arc::new(Mutex::new(
                    crate::background_timeout::BackgroundLifetime::interactive(),
                )),
                execution_trimmed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
            scope: runtime_context::CallScope {
                session,
                message: message.clone(),
                agent,
                principal,
            },
            project,
            approvals: runtime_context::ApprovalGovernance::new(
                approval_location,
                message,
                approval_input,
                permissions,
                authority,
                policy,
            ),
            store: runtime_context::ToolStore {
                ids,
                artifacts,
                gateway,
            },
            clock,
            hub,
            decision_waits: Arc::new(crate::human_input::Waits::default()),
            state_feedback: None,
            published,
            extensions: runtime_context::ToolExtensions {
                mcp,
                plugins,
                plugin_generation,
                session_capabilities,
                location,
            },
            child_seam,
            lens_vocabulary: None,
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
        self.workspace.set_ephemeral(ephemeral);
        if ephemeral {
            self.shadow = Arc::new(shadow::Ledger::disabled());
            self.hooks = None;
            self.extensions.disable_plugin_generation();
        }
        self
    }

    pub(crate) fn with_shadow_ledger(mut self, ledger: Arc<shadow::Ledger>) -> Self {
        if !self.workspace.ephemeral {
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

    pub(crate) fn with_background_lifetime(
        self,
        lifetime: crate::background_timeout::BackgroundLifetime,
    ) -> Self {
        self.workspace.set_background_lifetime(lifetime);
        self
    }

    pub(crate) fn with_hooks(mut self, runtime: Arc<hooks::HookRuntime>) -> Self {
        if !self.workspace.ephemeral && !self.planning() {
            self.hooks = Some(runtime);
        }
        self
    }

    /// Enable automatic before-images on the live patch path. Fixture runners
    /// that invoke effects directly need no service profile.
    pub(crate) fn with_checkpoints(mut self, service_root: PathBuf) -> Self {
        self.workspace.set_checkpoints(service_root);
        self
    }

    /// Share the execution's active ToolLens vocabulary so call screening uses
    /// the exact tool surface advertised to the provider.
    pub(crate) fn with_lens_vocabulary(
        mut self,
        vocabulary: Arc<dyn Fn() -> grapt_engine::tool_lens::LensVocabulary + Send + Sync>,
    ) -> Self {
        self.lens_vocabulary = Some(vocabulary);
        self
    }

    /// Share whether the active execution has trimmed context on any step so
    /// duplicate-read pointer suppression is disabled for the remainder of the
    /// trimmed execution.
    pub(crate) fn with_execution_trimmed(
        mut self,
        trimmed: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        self.workspace.execution_trimmed = trimmed;
        self
    }
}

impl PermissionToolRunner {
    pub(super) fn vocabulary_for_call(
        &self,
        canonical_vocabulary: bool,
    ) -> grapt_engine::tool_lens::LensVocabulary {
        if canonical_vocabulary {
            return grapt_engine::tool_lens::LensVocabulary::canonical();
        }
        self.lens_vocabulary.as_ref().map_or_else(
            grapt_engine::tool_lens::LensVocabulary::canonical,
            |reader| reader(),
        )
    }

    /// Whether `canonical` is permitted by this Session's canonical policy,
    /// mode, and ephemeral profile so Tier 2 hints never suggest withheld or
    /// denied capabilities.
    pub(super) fn permits_hint_candidate(&self, canonical: &str) -> bool {
        self.approvals.policy.permits_agent_tool(canonical)
            && !self.approvals.policy.withholds(canonical)
            && (!self.planning() || plan_mode::allows_tool(canonical))
            && (!self.workspace.ephemeral || ephemeral::ensure_supported(canonical).is_ok())
    }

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
        let vocabulary = self.vocabulary_for_call(options.canonical_vocabulary);
        let refusal = catalog::repair_schemas().screen_with_policy(
            tool,
            input,
            &vocabulary,
            || self.serves(tool, &vocabulary),
            |canonical| self.permits_hint_candidate(canonical),
        )?;
        Some(self.refuse(tool, refusal, options.observation.as_deref(), &vocabulary))
    }

    /// Refuse a builtin call that repeats a JSON key before any plugin
    /// callback, hook or rewrite reads it as a value and keeps one repeat,
    /// without leaking schemas for withheld, excluded, or unadvertised tools.
    pub(super) fn repeated_key(
        &self,
        tool: &str,
        input: &BoundedToolInput,
        canonical_vocabulary: bool,
        observation: Option<&shadow::Dispatch>,
    ) -> Option<BoxFuture<'static, ToolTerminalOutcome>> {
        let vocabulary = self.vocabulary_for_call(canonical_vocabulary);
        let refusal = catalog::repair_schemas().repeated_with_policy(
            tool,
            input,
            &vocabulary,
            || self.serves(tool, &vocabulary),
            |canonical| self.permits_hint_candidate(canonical),
        )?;
        Some(self.refuse(tool, refusal, observation, &vocabulary))
    }

    pub(super) fn refuse(
        &self,
        tool: &str,
        refusal: grapt_engine::call_repair::Refusal,
        observation: Option<&shadow::Dispatch>,
        vocabulary: &grapt_engine::tool_lens::LensVocabulary,
    ) -> BoxFuture<'static, ToolTerminalOutcome> {
        if let Some(observation) = observation {
            observation.hinted(refusal.hint);
        }
        self.early_failure_for_lens(
            tool,
            ToolFailureReason::EffectFailed,
            refusal.detail,
            vocabulary,
        )
    }

    /// Whether any builtin (permitted by a closed lens vocabulary), CodeMode,
    /// published MCP route or plugin route answers for `tool` in this execution.
    fn serves(&self, tool: &str, vocabulary: &grapt_engine::tool_lens::LensVocabulary) -> bool {
        if let Some(canonical) = vocabulary.canonical_for(tool) {
            if catalog::BUILTIN_TOOL_NAMES.contains(&canonical) {
                return vocabulary.allows_builtin(canonical);
            }
        }
        if catalog::BUILTIN_TOOL_NAMES.contains(&tool) {
            return vocabulary.allows_builtin(tool);
        }
        tool == EXECUTE_TOOL
            || self.published.routes.contains_key(tool)
            || self.extensions.has_plugin_route(&self.published, tool)
    }
}
