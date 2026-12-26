//! Cohesive domain subsystems carried from `PermissionToolRunner` through
//! `ProjectToolExecutor` into `Dispatch`.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use grapt_api::{DogfoodEventHub, SealedPrincipal};
use grapt_extensions::mcp;
use grapt_permission::{PermissionHttpState, ToolPermissionAuthority};
use grapt_runtime::BoxFuture;
use grapt_session::inbox::InboxGateway;
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::{OsRandomIds, SystemClock};
use grapt_types::{
    AgentId, EventId, IdAuthority, IdError, MessageId, PermissionId, SessionId, ToolCallId,
};

use super::{
    codemode, diagnostics, mcp_call, terminal, SandboxWorktreeNotices, UnexecutedApprovals,
};

/// Process, filesystem, and checkpoint execution environment for one Session's
/// tool calls.
#[derive(Clone, Debug)]
pub(in crate::tools) struct ToolWorkspace {
    pub(in crate::tools) root: PathBuf,
    pub(in crate::tools) ephemeral: bool,
    pub(in crate::tools) checkpoint_root: Option<PathBuf>,
    pub(in crate::tools) workers: Arc<codemode::Workers>,
    pub(in crate::tools) terminals: Arc<terminal::TerminalRegistry>,
    pub(in crate::tools) sandbox_worktree_notices: SandboxWorktreeNotices,
    pub(in crate::tools) credential_environment: Vec<String>,
    pub(in crate::tools) background_lifetime:
        Arc<Mutex<crate::background_timeout::BackgroundLifetime>>,
    pub(in crate::tools) execution_trimmed: Arc<AtomicBool>,
}

impl ToolWorkspace {
    pub(in crate::tools) fn background_lifetime(
        &self,
    ) -> crate::background_timeout::BackgroundLifetime {
        *super::lock(&self.background_lifetime)
    }

    pub(in crate::tools) fn set_background_lifetime(
        &self,
        lifetime: crate::background_timeout::BackgroundLifetime,
    ) {
        *super::lock(&self.background_lifetime) = lifetime;
    }

    pub(in crate::tools) fn apply_background_timeout(
        &self,
        timeout: grapt_types::BackgroundTimeout,
    ) {
        let mut held = super::lock(&self.background_lifetime);
        *held = held.with_prompt_override(Some(timeout));
    }
    pub(in crate::tools) fn settle_workers(&self) -> BoxFuture<'static, bool> {
        let workers = Arc::clone(&self.workers);
        Box::pin(async move { workers.settle().await })
    }

    pub(in crate::tools) fn set_ephemeral(&mut self, ephemeral: bool) {
        self.ephemeral = ephemeral;
        if ephemeral {
            self.checkpoint_root = None;
        }
    }

    pub(in crate::tools) fn set_checkpoints(&mut self, service_root: PathBuf) {
        if !self.ephemeral {
            self.checkpoint_root = Some(service_root);
        }
    }
}

/// MCP registry, plugin runtime/generation, session capability custody, and
/// registry location shared across tool preparation and dispatch.
#[derive(Clone, Debug)]
pub(in crate::tools) struct ToolExtensions {
    pub(in crate::tools) mcp: Arc<mcp::McpRegistry>,
    pub(in crate::tools) plugins: Arc<crate::plugin_runtime::PluginRuntime>,
    pub(in crate::tools) plugin_generation: Option<Arc<grapt_plugin::PluginGeneration>>,
    pub(in crate::tools) session_capabilities:
        Arc<Mutex<crate::application::session_capabilities::SessionCapabilities>>,
    pub(in crate::tools) location: String,
}

impl ToolExtensions {
    pub(in crate::tools) fn disable_plugin_generation(&mut self) {
        self.plugin_generation = None;
    }

    pub(in crate::tools) fn for_executor(&self, plugin_hooks: bool) -> Self {
        Self {
            mcp: Arc::clone(&self.mcp),
            plugins: Arc::clone(&self.plugins),
            plugin_generation: plugin_hooks
                .then(|| self.plugin_generation.as_ref().map(Arc::clone))
                .flatten(),
            session_capabilities: Arc::clone(&self.session_capabilities),
            location: self.location.clone(),
        }
    }

    /// This call's plugin generation, when one of its plugins registered the
    /// `tool` callback `name`; without one there is no event to build.
    pub(in crate::tools) fn generation_hooking(
        &self,
        name: &str,
    ) -> Option<&grapt_plugin::PluginGeneration> {
        self.plugin_generation.as_deref().filter(|generation| {
            crate::plugin_runtime::PluginRuntime::has_callback(generation, "tool", name)
        })
    }

    pub(in crate::tools) fn has_plugin_route(
        &self,
        published: &mcp::PublishedTools,
        tool: &str,
    ) -> bool {
        self.plugin_generation.as_deref().is_some_and(|generation| {
            crate::plugin_runtime::PluginRuntime::route(generation, published, tool).is_some()
        })
    }
}

/// Session, message, agent, and sealed principal coordinates for the calling
/// turn.
#[derive(Clone, Debug)]
pub(in crate::tools) struct CallScope {
    pub(in crate::tools) session: SessionId,
    pub(in crate::tools) message: MessageId,
    pub(in crate::tools) agent: AgentId,
    pub(in crate::tools) principal: SealedPrincipal,
}

impl CallScope {
    pub(in crate::tools) fn plugin_scope(&self) -> crate::plugin_runtime::PluginCallScope {
        crate::plugin_runtime::PluginCallScope {
            principal: self.principal.clone(),
            session: self.session.clone(),
            agent: self.agent.clone(),
            message: Some(self.message.clone()),
            operations: crate::plugin_runtime::SESSION_CALL_OPERATIONS,
        }
    }

    /// Grant authority for tool hooks run on behalf of one tool call.
    pub(in crate::tools) fn hook_authority(
        &self,
        call: &ToolCallId,
    ) -> grapt_plugin::CallAuthority {
        grapt_plugin::CallAuthority::Scoped {
            scope: Arc::new(self.plugin_scope()),
            call: call.as_str().to_owned(),
        }
    }

    pub(in crate::tools) fn plugin_context_json(&self, call: &ToolCallId) -> serde_json::Value {
        serde_json::json!({
            "sessionID": self.session.as_str(),
            "agent": self.agent.as_str(),
            "messageID": self.message.as_str(),
            "callID": call.as_str(),
        })
    }
}

/// Durable identity, artifact store, and inbox gateway adapters shared by
/// tool runners and dispatched effects.
#[derive(Clone, Debug)]
pub(in crate::tools) struct ToolStore {
    pub(in crate::tools) ids: Arc<OsRandomIds>,
    pub(in crate::tools) artifacts: Arc<FilesystemArtifactStore>,
    pub(in crate::tools) gateway: InboxGateway,
}

impl ToolStore {
    pub(in crate::tools) fn mint_permission_id(&self) -> Result<PermissionId, IdError> {
        format!("per_{}", self.ids.mint().as_str()).parse()
    }

    pub(in crate::tools) fn mint_event_id(&self) -> Result<EventId, IdError> {
        format!("evt_{}", self.ids.mint().as_str()).parse()
    }

    pub(in crate::tools) fn form_producer(
        &self,
        clock: Arc<SystemClock>,
        hub: Arc<DogfoodEventHub>,
        session: SessionId,
        hooks: Option<Arc<crate::hooks::HookRuntime>>,
    ) -> mcp::elicitation::FormProducer<crate::mcp_events::HubEvents> {
        mcp::elicitation::FormProducer {
            gateway: self.gateway.clone(),
            ids: Arc::clone(&self.ids),
            clock,
            events: mcp_call::session_events(hub, session, hooks),
        }
    }
}

/// The active turn's message attribution and owning user input for approvals.
/// Updated in place when a steer promotes into an in-flight chain.
#[derive(Clone, Debug)]
pub(in crate::tools) struct TurnAttribution {
    pub(in crate::tools) message: MessageId,
    pub(in crate::tools) owner_input: Option<MessageId>,
}

/// Permission policy, HTTP decision state, tool authorization authority,
/// approval location, and unexecuted-approval tracking for `PermissionToolRunner`.
#[derive(Clone)]
pub(in crate::tools) struct ApprovalGovernance {
    pub(in crate::tools) location: grapt_types::LocationRef,
    pub(in crate::tools) attribution: Arc<Mutex<TurnAttribution>>,
    pub(in crate::tools) permissions: Arc<Mutex<PermissionHttpState>>,
    pub(in crate::tools) authority: Arc<ToolPermissionAuthority>,
    pub(in crate::tools) policy: crate::permission_preset::ResolvedPolicy,
    pub(in crate::tools) unexecuted: UnexecutedApprovals,
}

impl ApprovalGovernance {
    pub(in crate::tools) fn new(
        location: grapt_types::LocationRef,
        message: MessageId,
        owner_input: Option<MessageId>,
        permissions: Arc<Mutex<PermissionHttpState>>,
        authority: Arc<ToolPermissionAuthority>,
        policy: crate::permission_preset::ResolvedPolicy,
    ) -> Self {
        Self {
            location,
            attribution: Arc::new(Mutex::new(TurnAttribution {
                message,
                owner_input,
            })),
            permissions,
            authority,
            policy,
            unexecuted: UnexecutedApprovals::default(),
        }
    }

    pub(in crate::tools) fn attribution(&self) -> TurnAttribution {
        super::lock(&self.attribution).clone()
    }

    pub(in crate::tools) fn set_attribution(&self, attribution: TurnAttribution) {
        *super::lock(&self.attribution) = attribution;
    }

    pub(in crate::tools) fn diagnostics_consent(&self) -> diagnostics::Consent {
        diagnostics::Consent(self.policy.clone())
    }

    pub(in crate::tools) fn is_plan_mode(&self) -> bool {
        self.policy.mode == grapt_types::SessionMode::Plan
    }

    pub(in crate::tools) fn known_unexecuted(&self, call: &ToolCallId) -> bool {
        self.unexecuted.take_if_unexecuted(call)
    }
}
