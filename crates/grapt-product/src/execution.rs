use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use grapt_api::wire::{
    AggregateIdDto, DogfoodEvent, DurableEvent, DurableEventRef, FiniteF64, LiveEvent,
    SliceDeltaData, SliceEndedData, SliceStartedData, UsageUpdatedData, WireId,
};
use grapt_api::{DogfoodEventHub, SealedPrincipal};
use grapt_permission::{PermissionHttpState, ToolPermissionAuthority};
use grapt_platform::{CredentialAuthority, CredentialResolutionRequest, ProviderTargetAuthority};
use grapt_provider::{AttemptFragment, AttemptOpener, CodexDeadlines, CodexLimits, TokenUsage};
use grapt_runtime::{
    AttemptPlan, Clock, CommittedFactSink, DurableAttemptOwner, DurableFact, HistoryCursor,
    HistoryGeneration, LocationError, LocationRuntime, LocationServiceMap, Promotion,
    ProviderAttemptSource, RuntimeApplication, SessionCoordinator, StepChain, StepPolicy,
    WakeOutcome,
};
use grapt_session::inbox::{Inbox, InboxGateway};
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::{AttemptRecordCeiling, OsRandomIds, SystemClock};
use grapt_types::{
    AgentId, ClockAuthority, ContentKind, EventId, ExecutionId, IdAuthority, LocationId, MessageId,
    PhysicalAttemptId, ProviderId, ResolvedModelTarget, SessionId, StepNumber, TurnOwner,
};

#[cfg(test)]
use grapt_runtime::SessionPorts;
#[cfg(test)]
use grapt_types::{DeterministicAuthorities, ToolCallId, ToolTerminalOutcome};

use super::execution_types::ExecutionRefusal;
use super::production::ProductPlan;
use super::usage::costed_usage_dto;
use crate::application::context_trim_notice::TrimFeedback;
use crate::continuation::DurableContinuation;
use crate::providers::generation::PlatformTargets;
use crate::providers::limits::ProductionProviderLimits;
use crate::tools::{PermissionToolRunner, ToolRunnerContext, ToolRunnerServices};
use durable_history::DurableHistory;

mod cache_refresh;
mod calibration;
mod chain;
mod compose;
pub(crate) use compose::ProviderSeed;
mod credentials;
#[cfg(test)]
pub(crate) use credentials::open_with_issuer;
mod durable_history;
mod ephemeral;
pub(crate) mod failure_notice;
mod hook_events;
mod inbox_access;
#[cfg(test)]
mod inbox_access_tests;
use inbox_access::InboxAccess;
mod live_sink;
mod location;
#[cfg(test)]
mod observation_start_tests;
mod observations;
#[cfg(test)]
mod open_chain_tests;
mod plugin;
mod principals;
#[cfg(test)]
#[path = "session_status_revision_tests.rs"]
mod revision_order_tests;
mod side_context;
mod state {
    //! Read live execution state through its durable confirmation boundary.
    use grapt_types::{ExecutionId, SessionId};
    use serde_json::{Map, Value};

    use super::LiveExecutor;
    use crate::session_status;

    impl LiveExecutor {
        pub(crate) fn session_state_fields(
            &self,
            connection: &rusqlite::Connection,
            session: &SessionId,
        ) -> Map<String, Value> {
            session_status::state_fields(&self.active, connection, session, None)
        }

        pub(crate) fn active_state_row(
            &self,
            connection: &rusqlite::Connection,
            session: &SessionId,
            execution: &ExecutionId,
            include_provider_waiting: bool,
        ) -> Value {
            let mut fields =
                session_status::state_fields(&self.active, connection, session, Some(execution));
            if include_provider_waiting && self.active.provider_waiting(session, execution) {
                fields.insert("providerWaiting".into(), Value::Bool(true));
            }
            fields.insert("type".into(), serde_json::json!("running"));
            fields.insert("executionID".into(), serde_json::json!(execution.as_str()));
            Value::Object(fields)
        }
    }
}
mod task_application;
mod timing;
mod tool_events;
mod transient;
mod user_shell;
use grapt_engine::wake_custody::{self, WakeCustody, WakeSlots};

use self::location::SessionTargetError;
use self::principals::{PromptPrincipal, PromptPrincipals};
pub(crate) use self::{
    plugin::PluginEffectError, transient::TransientGenerationError,
    user_shell::stopped as user_shell_stopped,
};
use super::session_status::LiveActiveExecutions;
use crate::production_backing::{open_artifacts, RuntimeEventIds};

#[derive(Debug, thiserror::Error)]
#[error("connect a provider before starting execution")]
pub(crate) struct NoProvider;

/// The key a Session's MCP connections are held under.
///
/// ONE DERIVATION, used by publication, the execution-budget lookup and
/// dispatch. They previously derived it separately and disagreed: publication
/// used the placement directory and dispatch canonicalized it, which on
/// Windows is a verbatim path that never matches. A helper is not decoration
/// here -- it is what makes the three sites incapable of drifting apart again.
///
/// It is NOT a normalisation. The placement directory is the Session's own
/// recorded identity and is carried through unmodified; anything else would
/// change what an approval binds.
fn registry_location(placement: &grapt_types::LocationRef) -> String {
    placement.directory().to_owned()
}

const MAX_PUBLICATION_REFUSALS: usize = 64;
const MAX_TRANSIENT_GENERATION_BYTES: usize = 4 * 1024 * 1024;

/// The coding chain has no turn budget: a turn runs until the model finishes
/// or the user interrupts. Only opt-in caps stop it: `--max-steps` on an input
/// or `steps` in the selected agent's definition.
fn coding_step_allowance() -> Option<grapt_runtime::StepAllowance> {
    None
}

use crate::providers::endpoint::LiveEndpoint;
use crate::providers::generation::{self as provider_generation, LiveProviders};
mod provider_update;
pub(crate) mod providers;
mod publication;
pub(crate) mod run;
use grapt_engine::execution::block_events::LiveBlock;
use grapt_engine::execution::interrupt_truth::InterruptTruth;
#[cfg(test)]
pub(crate) use publication::project_catalog;
pub(crate) use publication::PublicationLedger;
use publication::{PublishedSnapshotGuard, PublishedSnapshots};
pub(crate) use run::ExecutionStartup;

#[derive(Debug)]
struct LiveSink {
    artifacts: Arc<FilesystemArtifactStore>,
    tools: BTreeMap<grapt_types::ToolCallId, bool>,
    access: InboxAccess,
    hub: Arc<DogfoodEventHub>,
    ids: Arc<OsRandomIds>,
    clock: Arc<SystemClock>,
    session: SessionId,
    execution: ExecutionId,
    publication: Arc<PublicationLedger>,
    blocks: Vec<LiveBlock>,
    /// Finished reasoning the owner holds uncommitted until visible output
    /// follows (SC-REL-02c), in close order; `None` for one whose projection
    /// was refused. The owner commits them in this order, so each reasoning
    /// capture ends the first; a discarded attempt drops them all.
    pending: std::collections::VecDeque<Option<LiveBlock>>,
    /// Nonempty reasoning beyond the live snapshot's capacity. Its text
    /// stays with the owner until capture. A retry drops just this count.
    deferred_reasoning: u64,
    /// Blocks whose public projection was refused, at most one per content
    /// kind, tagged with whether the refusal was size-only (`BOUND_REFUSAL`).
    /// Each refusal invalidates subscribers once; later frames are dropped,
    /// and size-refused blocks still emit throttled liveness pulses while the
    /// provider streams.
    refused: Vec<(u32, ContentKind, bool)>,
    /// Last millisecond a live progress pulse was published for an oversized
    /// block, streaming tool arguments or a provider keep-alive.
    last_progress_pulse_ms: Option<i64>,
    attempt: Option<PhysicalAttemptId>,
    text_ordinal: u64,
    reasoning_ordinal: u64,
    /// The public ordinals when the current attempt started. A retrying
    /// attempt has no closed block, so every ordinal it took was a block the
    /// owner discarded; the retry takes them again.
    attempt_ordinals: (u64, u64),
    step: StepNumber,
    agent: WireId<AgentId>,
    model: grapt_api::wire::ModelRefDto,
    message: Option<MessageId>,
}

type LiveOwner = DurableAttemptOwner<'static, FilesystemArtifactStore, LiveSink>;
type LiveAttempts = ProviderAttemptSource<ProductPlan>;

/// Process-owned tool registries, artifact store, shadow ledger, and
/// session-end lifecycle hooks for a live location.
struct ToolHost {
    session_ends: Arc<crate::hooks::session_end::SessionEnds>,
    artifacts: Arc<FilesystemArtifactStore>,
    codemode_workers: Arc<crate::tools::WorkerRegistry>,
    shadow: Arc<crate::tools::shadow::Ledger>,
    terminals: Arc<crate::tools::TerminalRegistry>,
}

impl ToolHost {
    /// The artifact store for work one Session runs: what it captures stays
    /// while that work may still commit the event naming it.
    fn artifacts_for(&self, session: &SessionId) -> Arc<FilesystemArtifactStore> {
        Arc::new(self.artifacts.for_session(session))
    }

    fn terminals(&self) -> Arc<crate::tools::TerminalRegistry> {
        Arc::clone(&self.terminals)
    }

    fn session_ends(&self) -> Arc<crate::hooks::session_end::SessionEnds> {
        Arc::clone(&self.session_ends)
    }

    fn close_session(&self, session: &SessionId) {
        self.terminals.close_session(session);
        self.session_ends.forget(session);
        self.session_ends
            .async_hooks()
            .cancel_session(session, grapt_types::InterruptionSource::User);
    }

    fn cancel_processes(&self, session: &SessionId) {
        self.terminals.cancel_session(session);
    }

    async fn stop_processes(
        &self,
        session: &SessionId,
    ) -> Result<(), super::execution_types::ProcessStopError> {
        use super::execution_types::ProcessStopError;

        let (terminals, workers) = tokio::join!(
            self.terminals.stop_session(session),
            self.codemode_workers.stop_session(session),
        );
        match (terminals, workers) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(terminals), Ok(())) => Err(ProcessStopError::Terminal(terminals)),
            (Ok(()), Err(workers)) => Err(ProcessStopError::Workers(Box::new(workers))),
            (Err(terminals), Err(workers)) => Err(ProcessStopError::Both {
                terminals,
                workers: Box::new(workers),
            }),
        }
    }
}

/// Per-session continuation caches carried across executions: published tool
/// snapshots, confirmed-usage calibrations, compaction recovery state, and
/// resolved workspace locations.
struct SessionContinuationState {
    /// Shared with the executor that refreshes it, so the snapshot a Session
    /// took in the async run before planning is the one this synchronous seam
    /// reads for THAT Session.
    published: PublishedSnapshots,
    /// Each Session's latest confirmed-usage calibration, outliving the
    /// execution that observed it.
    calibrations: crate::continuation::admission::SessionCalibrations,
    compaction_recovery: crate::continuation::compaction_recovery::Registry,
    locations: crate::locations::SessionLocations,
}

impl SessionContinuationState {
    fn published_for(&self, session: &SessionId) -> Arc<grapt_extensions::mcp::PublishedTools> {
        self.published.get(session)
    }
}

/// Permission, MCP, plugin, session-capability, and subagent-seam governance
/// shared with every tool runner created under this location.
struct ExecutionGovernance {
    permissions: Arc<Mutex<PermissionHttpState>>,
    tool_permissions: Arc<ToolPermissionAuthority>,
    /// The same registry the executor snapshotted from, so a call reaches the
    /// connection the catalog was read from rather than a second copy of it.
    mcp: Arc<grapt_extensions::mcp::McpRegistry>,
    plugins: Arc<crate::plugin_runtime::PluginRuntime>,
    session_capabilities: Arc<Mutex<crate::application::session_capabilities::SessionCapabilities>>,
    /// The route the subagent tool uses to run its child through the one
    /// execution owner.
    child_seam: crate::application::tool_seam::ChildSeam,
}

impl ExecutionGovernance {
    fn tool_runner_services(
        &self,
        access: &InboxAccess,
        hub: &Arc<DogfoodEventHub>,
        tools: &ToolHost,
        (session, published): (&SessionId, Arc<grapt_extensions::mcp::PublishedTools>),
    ) -> ToolRunnerServices {
        ToolRunnerServices {
            permissions: Arc::clone(&self.permissions),
            authority: Arc::clone(&self.tool_permissions),
            gateway: access.gateway(),
            ids: access.ids(),
            clock: access.clock(),
            artifacts: tools.artifacts_for(session),
            hub: Arc::clone(hub),
            published,
            mcp: Arc::clone(&self.mcp),
            plugins: Arc::clone(&self.plugins),
            session_capabilities: Arc::clone(&self.session_capabilities),
            child_seam: self.child_seam.clone(),
            worker_registry: Arc::clone(&tools.codemode_workers),
            terminals: Arc::clone(&tools.terminals),
        }
    }
}

struct LiveLocation {
    ephemeral: bool,
    active: Arc<LiveActiveExecutions>,
    service_root: PathBuf,
    providers: provider_generation::Publication,
    access: InboxAccess,
    timing: Arc<dyn grapt_types::timing::TimingObserver>,
    ceiling: AttemptRecordCeiling,
    hub: Arc<DogfoodEventHub>,
    publication: Arc<PublicationLedger>,
    principals: Arc<PromptPrincipals>,
    tools: ToolHost,
    continuation: SessionContinuationState,
    governance: ExecutionGovernance,
}

impl LocationRuntime for LiveLocation {
    type Attempts = LiveAttempts;
    type History = DurableHistory;
    type Tools = PermissionToolRunner;
    type Owner = LiveOwner;

    fn input_step_limit(&self, session: &SessionId) -> Result<Option<NonZeroU32>, LocationError> {
        use location::PreparationError;
        let read = || -> Result<Option<NonZeroU32>, PreparationError> {
            let record = self.access.record_blocking(session)?;
            let agents = crate::agent_definitions::Catalog::read(
                &self.service_root,
                Path::new(record.placement.directory()),
            )
            .map_err(|error| PreparationError::Agent(error.to_string()))?;
            Ok(agents
                .selected(record.agent.as_deref().unwrap_or("default"))
                .map_err(|error| PreparationError::Agent(error.to_string()))?
                .and_then(|agent| agent.steps))
        };
        read().map_err(|error| LocationError::Refused {
            location: self.service_root.to_string_lossy().into_owned(),
            session: session.as_str().to_owned(),
            reason: error.to_string(),
        })
    }

    fn notify_pending_inputs_changed(&self, session: &SessionId) {
        self.hub.invalidate_session_because(
            session,
            &format!("session {session}: retired stale automatic resume input"),
        );
    }

    async fn open_chain(
        &self,
        session: &SessionId,
        promotion: &Promotion,
        cursor: HistoryCursor,
        gateway: grapt_session::inbox::InboxGateway,
    ) -> Result<StepChain<Self>, LocationError> {
        self.open_step_chain(session, promotion, cursor, gateway)
            .await
    }
}

/// What the chain's synchronous refusals established, for open_chain.
struct Preflight {
    request_policy: grapt_config::request_policy::RequestPolicy,
    providers: Arc<LiveProviders>,
    record: grapt_session::SessionRecord,
    compaction: grapt_extensions::compaction_config::CompactionSettings,
    targets: Arc<dyn crate::target_authority::ProductTargetAuthority>,
    issued: ResolvedModelTarget,
    tool_root: PathBuf,
    policy: crate::permission_preset::ResolvedPolicy,
    conversation_cache: grapt_types::PromptCacheTtl,
    background_lifetime: crate::background_timeout::BackgroundLifetime,
}

use task_application::{LiveApplication, OneLocation};

#[derive(Debug)]
pub struct LiveExecutor {
    dispatch: grapt_provider::DispatchObserver,
    error_text: grapt_provider::ProviderErrorText,
    coordinator: SessionCoordinator<LiveApplication>,
    artifacts: Arc<FilesystemArtifactStore>,
    ids: Arc<OsRandomIds>,
    clock: Arc<SystemClock>,
    hub: Arc<DogfoodEventHub>,
    publication: Arc<PublicationLedger>,
    interrupted: InterruptTruth,
    principals: Arc<PromptPrincipals>,
    active: Arc<LiveActiveExecutions>,
    wake_slots: Arc<wake_custody::WakeSlots>,
    mcp: Arc<grapt_extensions::mcp::McpRegistry>,
    plugins: Arc<crate::plugin_runtime::PluginRuntime>,
    published: PublishedSnapshots,
    dispatch_samples: Mutex<grapt_provider::DispatchSamples>,
    tail_samples: Mutex<timing::TailSamples>,
    provider_errors: crate::providers::errors::ProviderErrors,
    location: Arc<LiveLocation>,
}

#[cfg(test)]
#[path = "execution/published_snapshot_tests.rs"]
mod published_snapshot_tests;

pub(crate) struct LiveDependencies {
    pub(crate) catalog: Arc<crate::application::CatalogProjection>,
    pub(crate) wake_slots: Arc<WakeSlots>,
    pub(crate) gateway: InboxGateway,
    pub(crate) status: Arc<super::session_status::SessionStatusEmitter>,
    pub(crate) ids: Arc<OsRandomIds>,
    pub(crate) clock: Arc<SystemClock>,
    pub(crate) hub: Arc<DogfoodEventHub>,
    pub(crate) permissions: Arc<Mutex<PermissionHttpState>>,
    pub(crate) tool_permissions: Arc<ToolPermissionAuthority>,
    pub(crate) mcp: Arc<grapt_extensions::mcp::McpRegistry>,
    pub(crate) plugins: Arc<crate::plugin_runtime::PluginRuntime>,
    pub(crate) session_capabilities:
        Arc<Mutex<crate::application::session_capabilities::SessionCapabilities>>,
    /// The late-bound route back to the application, for the subagent tool.
    pub(crate) child_seam: crate::application::tool_seam::ChildSeam,
}

impl LiveExecutor {
    pub(crate) fn terminals(&self) -> Arc<crate::tools::TerminalRegistry> {
        self.location.tools.terminals()
    }

    pub(crate) fn close_terminals(&self, session: &SessionId) {
        self.location.tools.close_session(session);
    }

    pub(crate) fn cancel_processes(&self, session: &SessionId) {
        self.location.tools.cancel_processes(session);
    }

    pub(crate) async fn stop_processes(
        &self,
        session: &SessionId,
    ) -> Result<(), super::execution_types::ProcessStopError> {
        self.location.tools.stop_processes(session).await
    }

    pub(crate) fn session_ends(&self) -> Arc<crate::hooks::session_end::SessionEnds> {
        self.location.tools.session_ends()
    }

    /// The target a Session with this selection runs on, resolved exactly as
    /// its Steps resolve it.
    pub(crate) fn session_target(
        &self,
        selected: Option<&serde_json::Value>,
    ) -> Result<ResolvedModelTarget, SessionTargetError> {
        self.location.resolve_target(selected)
    }

    pub fn artifacts(&self) -> &FilesystemArtifactStore {
        &self.artifacts
    }

    pub fn active_executions(&self) -> Vec<(SessionId, ExecutionId)> {
        self.active.projected(self.coordinator.active_sessions())
    }
}

mod helpers;
pub(crate) use helpers::next_step;
use helpers::{dto_string, finite, promoted_turn, wire_event, wire_message, wire_session};

#[cfg(test)]
#[path = "execution/announce_tests.rs"]
mod announce_tests;
#[cfg(test)]
#[path = "execution/interrupt_truth_tests.rs"]
mod interrupt_truth_tests;
#[cfg(test)]
#[path = "execution/latch_tests.rs"]
mod latch_tests;
#[cfg(test)]
#[path = "execution/settlement_order_tests.rs"]
mod settlement_order_tests;

#[cfg(test)]
mod allocation_tests;
