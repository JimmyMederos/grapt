pub(crate) mod application_read;
pub(crate) mod carry;
pub(crate) mod compaction_lineage;
pub(crate) mod context;
pub(crate) mod context_sizes;
pub(crate) mod context_trim_notice;
mod erasure;
pub(crate) mod generation_patch;
pub(crate) use crate::input_events;
pub(crate) mod launch_mode;
pub(crate) mod list;
mod list_metadata;
pub(crate) mod metadata_bound;
pub(crate) use grapt_engine::continuation::orphaned_effects;
mod pending_list;
pub(crate) mod projects;
pub(crate) mod public_content {
    //! Bound the text projected to the public API.

    /// Public wire string ceiling. This is deliberately separate from the durable
    /// capture bound: the public projection may compact, but never narrow truth.
    pub(crate) const PUBLIC_CONTENT_BYTES: usize = 256 * 1_024;

    pub(crate) fn public_content(value: &str) -> &str {
        let mut end = value.len().min(PUBLIC_CONTENT_BYTES);
        while end > 0 && !value.is_char_boundary(end) {
            end -= 1;
        }
        &value[..end]
    }
}
pub(crate) mod read_projection;
pub(crate) mod schemas;
pub(crate) mod selection;
pub(crate) mod session_capabilities {
    //! The capability store configured to retain authenticated resume checkpoints.
    pub(crate) use super::stateengine_resume::SessionCapabilities;
    pub(crate) use crate::session_capability_store::call_metadata;
}
pub(crate) mod session_catalog;
pub(crate) mod session_config;
mod session_cost;
pub(crate) use session_cost::{attempt_cost, catalog_estimate, pooled_accounting};
pub(crate) mod session_info;
pub(crate) mod session_title;
mod side_route;
pub(crate) mod synthetic_input;
#[cfg(test)]
pub(crate) mod test_provider;
pub(crate) mod tool_seam;
pub(crate) mod usage_days;
#[cfg(test)]
pub(crate) fn open_production_providers_for_test(
    targets: &grapt_platform::ProviderTargetAuthority,
    credential: grapt_platform::CredentialAuthority,
    secondary: Vec<(grapt_types::ProviderId, grapt_platform::CredentialAuthority)>,
    limits: crate::providers::limits::ProductionProviderLimits,
    dispatch: grapt_provider::DispatchObserver,
) -> Result<
    (
        grapt_types::ResolvedModelTarget,
        std::collections::BTreeMap<
            grapt_types::ProviderId,
            std::sync::Arc<grapt_provider::AttemptOpener>,
        >,
    ),
    String,
> {
    crate::execution::providers::open(
        &crate::execution::providers::Opening {
            targets,
            endpoint: &crate::providers::endpoint::LiveEndpoint::Production(
                grapt_provider::EndpointConfig::new(),
            ),
            limits,
            dispatch,
            error_text: grapt_provider::ProviderErrorText::disabled(),
            https_proxy: None,
            clock: std::sync::Arc::new(grapt_store::SystemClock),
            ephemeral: false,
        },
        credential,
        secondary,
        &mut Default::default(),
    )
    .map_err(|error| error.to_string())
}
#[cfg(test)]
pub(crate) mod test_readers;
pub(crate) mod writer_observation;
// Existing route imports use this path for wire DTOs.
pub(crate) use crate::wire_dto as support;

#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub(crate) use crate::writer_refusal::WriterRefusal;
#[cfg(test)]
use grapt_api::wire::SessionListQueryDto;
use grapt_api::wire::{
    InvalidRequestErrorDto, ServerConnectedEvent, SessionResponseDto, SseLimits, WireId,
};
pub(crate) use grapt_api::DogfoodEventHub;
use grapt_permission::{PermissionHttpState, ToolPermissionAuthority};
use grapt_runtime::SessionPorts;
use grapt_session::inbox::{Inbox, InboxGateway, InboxGatewayOwner};
#[cfg(test)]
use grapt_session::AssistantMessage;
#[cfg(test)]
use grapt_session::SessionSeed;
use grapt_store::artifact::{ArtifactStore, ReadBudget};
use grapt_store::{AggregateId, OsRandomIds, SystemClock, WriteError};
#[cfg(test)]
use grapt_types::ResolvedModelTarget;
use grapt_types::{DeterministicAuthorities, EventId, ExecutionId, IdAuthority, SessionId};
use serde_json::json;

pub(crate) use self::public_content::PUBLIC_CONTENT_BYTES;
pub(crate) use crate::connections;
use crate::execution_port::ExecutionPort;
pub(crate) use crate::providers::catalog as provider_catalog;
pub(crate) use crate::providers::catalog::CatalogProjection;
pub(crate) use crate::providers::model_inventory;
pub(crate) use crate::stateengine::resume as stateengine_resume;
use crate::usage::CompleteUsage;
pub(crate) use crate::wire_dto::decode;
use crate::wire_dto::{self, invalid, not_found};

/// Durable/runtime capture ceiling: one bounded provider block may be 1 MiB.
pub(crate) const ARTIFACT_READ_BYTES: u64 = grapt_runtime::MAX_BLOCK_CAPTURE_BYTES;
#[cfg(test)]
pub(crate) use crate::production_backing::PRODUCTION_ARTIFACT_KEY;

#[derive(Debug, thiserror::Error)]
pub(crate) enum EventHubError {
    #[error("{0}")]
    IdSeed(#[from] grapt_store::InstanceSeedError),
    #[error("server-connected event id was invalid")]
    InvalidConnectedEventId,
    #[error("server-connected wire id was invalid")]
    InvalidConnectedWireId,
    #[error("{0}")]
    Sse(#[from] grapt_api::wire::SseError),
}

impl From<EventHubError> for String {
    fn from(error: EventHubError) -> Self {
        error.to_string()
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum IdentityMintError {
    #[error("execution identity was invalid")]
    Execution,
    #[error("event identity was invalid")]
    Event(#[source] grapt_types::IdError),
    #[error("form identity was invalid")]
    Form(#[source] grapt_types::IdError),
}

impl From<IdentityMintError> for String {
    fn from(error: IdentityMintError) -> Self {
        error.to_string()
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ArtifactReadError {
    #[error("artifact read budget is zero")]
    ZeroBudget,
    #[error("{0}")]
    Fetch(#[from] grapt_store::artifact::FetchError),
    #[error("artifact read exceeded its 1 MiB durable bound")]
    ExceedsDurableBound,
    #[error("artifact is not UTF-8")]
    InvalidUtf8(#[from] std::string::FromUtf8Error),
}

impl From<ArtifactReadError> for String {
    fn from(error: ArtifactReadError) -> Self {
        error.to_string()
    }
}

pub(crate) fn event_hub() -> Result<Arc<DogfoodEventHub>, EventHubError> {
    event_hub_with_grace(grapt_api::wire::DEFAULT_CLOSE_GRACE)
}

/// The same hub with a service deployment's own silent-loss grace.
pub(crate) fn event_hub_with_grace(
    close_grace: std::time::Duration,
) -> Result<Arc<DogfoodEventHub>, EventHubError> {
    let ids = OsRandomIds::seed()?;
    let connected_id: EventId = format!("evt_{}", ids.mint().as_str())
        .parse()
        .map_err(|_| EventHubError::InvalidConnectedEventId)?;
    let connected = WireId::parse(connected_id.as_str().to_owned())
        .ok_or(EventHubError::InvalidConnectedWireId)?;
    let limits = SseLimits::production()?;
    Ok(Arc::new(DogfoodEventHub::with_close_grace(
        limits,
        ServerConnectedEvent::new(connected),
        close_grace,
    )?))
}

#[derive(Debug, thiserror::Error)]
pub enum ServerRefusal {
    #[error("application composition refused: {0}")]
    Compose(String),
    #[error("application composition refused: {0}")]
    Mcp(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("application composition refused: {0}")]
    StartupRecovery(#[source] Box<dyn std::error::Error + Send + Sync>),
}

/// Writer-owned inbox gateway, optional admitted read pool, carry
/// verification cache, and bounded writer observation ledger.
#[derive(Clone)]
pub(crate) struct SessionStoreGateway {
    pub(crate) readers: Option<grapt_store::gateway::AdmittedReaders>,
    /// The one writer thread and its readers; shared so they outlive every
    /// clone of the application and stop once the last one drops.
    _owner: Arc<InboxGatewayOwner>,
    gateway: InboxGateway,
    verified_carries: Arc<carry::VerifiedSessions>,
    pub(crate) compaction_lineage: Arc<compaction_lineage::LineageCache>,
    observations: writer_observation::WriterObservations,
}

impl SessionStoreGateway {
    pub(crate) fn new(
        gateway: InboxGateway,
        owner: Arc<InboxGatewayOwner>,
        readers: Option<grapt_store::gateway::AdmittedReaders>,
    ) -> Self {
        Self {
            readers,
            _owner: owner,
            gateway,
            verified_carries: Arc::new(carry::VerifiedSessions::default()),
            compaction_lineage: Arc::new(compaction_lineage::LineageCache::default()),
            observations: writer_observation::WriterObservations::new(),
        }
    }

    fn inbox_gateway(&self) -> InboxGateway {
        self.gateway.clone()
    }

    /// Run `work` on the writer thread and wait for it, off async workers.
    fn on_writer<R: Send + 'static>(
        &self,
        work: impl FnOnce(&mut grapt_session::inbox::LentInbox<'_>) -> R + Send + 'static,
    ) -> Result<R, WriterRefusal> {
        read_projection::blocking(|| self.gateway.exclusive_blocking(work))
            .map_err(WriterRefusal::Gateway)
    }

    pub(crate) async fn observe<T: Send + 'static, E: Send + 'static>(
        &self,
        limit: &writer_observation::ObservationLimit,
        work: impl FnOnce(&mut grapt_session::inbox::LentInbox<'_>, &dyn Fn() -> bool) -> Result<T, E>
            + Send
            + 'static,
    ) -> Result<writer_observation::Observation<T>, writer_observation::WriterObservationError<E>>
    {
        self.observations.observe(&self.gateway, limit, work).await
    }

    /// Writer admission: every carried object is re-digested.
    fn verify_session_carry(
        &self,
        session: &SessionId,
        artifacts: &grapt_store::artifact::FilesystemArtifactStore,
    ) -> Result<(), WriterRefusal> {
        self.verified_carries.check(
            |bounds| {
                let session = session.clone();
                self.on_writer(move |inbox| {
                    grapt_store::session_content_refs(inbox.store().connection(), &session, &bounds)
                        .map_err(|error| error.to_string())
                })?
                .map_err(WriterRefusal::Refused)
            },
            artifacts,
            session,
            carry::Depth::Digest,
        )
    }

    fn ensure_session_writer(
        &self,
        session: &SessionId,
        artifacts: &grapt_store::artifact::FilesystemArtifactStore,
    ) -> Result<(), WriterRefusal> {
        self.verify_session_carry(session, artifacts)?;
        let aggregate = AggregateId::Session(session.clone());
        self.on_writer(move |inbox| match inbox.store().fencing_token(&aggregate) {
            Ok(_) => Ok(()),
            Err(WriteError::NotElected { .. }) => inbox
                .store_mut()
                .elect_writer(&aggregate)
                .map(|_| ())
                .map_err(|error| {
                    crate::writer_refusal::job_refusal(
                        &error,
                        format!("session writer election refused: {error}"),
                    )
                }),
            Err(error) => Err(crate::writer_refusal::job_refusal(
                &error,
                format!("session writer authority is unreadable: {error}"),
            )),
        })?
    }
}

/// Process-scoped permission HTTP state, read projection view, tool
/// authorization authority, and per-session capability custody.
#[derive(Clone)]
pub(crate) struct PermissionGovernance {
    pub(crate) state: Arc<Mutex<PermissionHttpState>>,
    pub(crate) view: Arc<crate::permission_view::PermissionView>,
    pub(crate) authority: Arc<ToolPermissionAuthority>,
    pub(crate) capabilities: Arc<Mutex<session_capabilities::SessionCapabilities>>,
}

impl PermissionGovernance {
    pub(crate) fn new(
        state: Arc<Mutex<PermissionHttpState>>,
        view: Arc<crate::permission_view::PermissionView>,
        authority: Arc<ToolPermissionAuthority>,
        capabilities: Arc<Mutex<session_capabilities::SessionCapabilities>>,
    ) -> Self {
        Self {
            state,
            view,
            authority,
            capabilities,
        }
    }

    pub(crate) fn cancel_tool_permission(
        &self,
        committed: grapt_permission::CommittedPermissionCancellation,
    ) {
        self.authority.cancel(committed);
    }
}

/// Cross-session scheduling custody: wake slots, prompt mailbox, live agent
/// activity broadcast, process runtime generation, and observed launch modes.
#[derive(Clone)]
pub(crate) struct SessionCoordination {
    pub(crate) wake_slots: Arc<grapt_engine::wake_custody::WakeSlots>,
    pub(crate) prompt_mailbox: crate::prompt_mailbox::PromptMailbox,
    pub(crate) agent_activity: tokio::sync::watch::Sender<()>,
    /// This process's subagent runtime generation, taken once at composition.
    /// It separates the operations this runtime owns from those a dead one
    /// left behind; see [`crate::subagent::adopt_runtime`].
    pub(crate) runtime_generation: grapt_types::RuntimeGeneration,
    /// The launch modes this process has observed, so the close-grace deadline
    /// loop can honour a headless launch without a store read; see
    /// [`launch_mode::Launches`]. Shared across clones: every clone of one
    /// application answers the stop question from the same observations.
    pub(crate) launches: std::sync::Arc<launch_mode::Launches>,
    pub(crate) eraser: std::sync::Arc<erasure::Eraser>,
    /// The Sessions waiting for a command they left running.
    pub(crate) parked_shells: Arc<crate::background_shell::ParkedShells>,
}

impl SessionCoordination {
    pub(crate) fn new(
        wake_slots: Arc<grapt_engine::wake_custody::WakeSlots>,
        prompt_mailbox: crate::prompt_mailbox::PromptMailbox,
        runtime_generation: grapt_types::RuntimeGeneration,
        parked_shells: Arc<crate::background_shell::ParkedShells>,
    ) -> Self {
        Self {
            wake_slots,
            prompt_mailbox,
            agent_activity: tokio::sync::watch::channel(()).0,
            runtime_generation,
            launches: std::sync::Arc::new(launch_mode::Launches::default()),
            eraser: std::sync::Arc::default(),
            parked_shells,
        }
    }

    pub(crate) fn notify_activity(&self) {
        self.agent_activity.send_replace(());
    }

    pub(crate) fn subscribe_activity(&self) -> tokio::sync::watch::Receiver<()> {
        self.agent_activity.subscribe()
    }

    fn remember_launch(&self, session: &SessionId, launch: grapt_types::SessionLaunch) {
        self.launches.remember(session, launch);
    }
}

#[derive(Clone)]
pub struct ServerApplication {
    #[cfg(test)]
    pub(crate) _test_provider: Arc<std::sync::OnceLock<test_provider::Server>>,
    pub(crate) external_host: bool,
    pub(crate) service_root: PathBuf,
    pub(crate) store: SessionStoreGateway,
    pub(crate) coordination: SessionCoordination,
    pub(crate) hub: Arc<DogfoodEventHub>,
    pub(crate) sandbox_worktree_notices: crate::sandbox_worktree_notices::SandboxWorktreeNotices,
    pub(crate) ids: Arc<OsRandomIds>,
    pub(crate) clock: Arc<SystemClock>,
    pub(crate) providers: crate::providers::generation::Publication,
    pub(crate) skills_watch: Arc<crate::skills_watch::Watch>,
    pub(crate) executor: Arc<dyn ExecutionPort>,
    pub(crate) permissions: PermissionGovernance,
    /// Configured MCP servers, started at most once and then HELD. It is on
    /// the application rather than on a request so a status poll reports a
    /// live session instead of forking a process per call.
    pub(crate) mcp: Arc<grapt_extensions::mcp::McpRegistry>,
    pub(crate) plugins: Arc<crate::plugin_runtime::PluginRuntime>,
    /// Bounds of the lifetime metrics read behind every Session row.
    pub(crate) metrics_bound: MetricsBound,
}

/// A Session row's lifetime metrics take the accounting read's producer-day
/// bounds, not the transcript page's `MAX_HISTORY_ROWS` (SC-HIST-01).
#[derive(Debug, Clone, Copy)]
pub(crate) struct MetricsBound {
    rows: usize,
    bytes: usize,
}

impl MetricsBound {
    pub(crate) const PRODUCTION: Self = Self {
        rows: grapt_session::history::accounting::MAX_ACCOUNTING_ROWS,
        bytes: grapt_session::history::accounting::MAX_ACCOUNTING_BYTES,
    };
}

enum SessionMetrics {
    Known {
        usage: Option<CompleteUsage>,
        updated_ms: i64,
        accounting: Option<grapt_session::history::accounting::AccountingSnapshot>,
    },
    /// The lifetime read refused at its bound. The row still exists; its
    /// totals are an honest unknown, never a truncated sum.
    ExceedsBound { updated_ms: i64 },
}

impl ServerApplication {
    pub(crate) fn mint_execution(&self) -> Result<ExecutionId, IdentityMintError> {
        self.mint_execution_id().ok_or(IdentityMintError::Execution)
    }

    pub(crate) fn mint_execution_id(&self) -> Option<ExecutionId> {
        ExecutionId::new(format!("exe_{}", self.ids.mint().as_str()))
    }

    pub(crate) fn prepare_provider_generation(
        &self,
        inputs: grapt_platform::PreparedProviderInputs,
        endpoint: &crate::providers::endpoint::LiveEndpoint,
        limits: crate::providers::limits::ProductionProviderLimits,
    ) -> Result<crate::providers::generation::Generation, crate::execution_port::ExecutionPortError>
    {
        self.executor
            .prepare_provider_generation(inputs, endpoint, limits)
    }

    #[cfg(test)]
    pub(crate) fn reserve_prompt_slot(&self) -> Option<Box<dyn std::any::Any + Send>> {
        self.coordination
            .prompt_mailbox
            .reserve()
            .ok()
            .map(|reservation| Box::new(reservation) as Box<dyn std::any::Any + Send>)
    }

    #[cfg(test)]
    pub(crate) fn reserve_wake_slot_for_workspace(
        &self,
        session: &SessionId,
        workspace: &Path,
    ) -> Result<Box<dyn std::any::Any + Send>, String> {
        self.coordination
            .wake_slots
            .reserve_for_workspace(session, workspace)
            .map(|reservation| Box::new(reservation) as Box<dyn std::any::Any + Send>)
            .map_err(|error| error.to_string())
    }

    pub(crate) fn mint_event(&self) -> Result<EventId, IdentityMintError> {
        self.mint_event_checked().map_err(IdentityMintError::Event)
    }

    pub(crate) fn mint_event_checked(&self) -> Result<EventId, grapt_types::IdError> {
        format!("evt_{}", self.ids.mint().as_str()).parse()
    }

    pub(crate) fn inbox_gateway(&self) -> InboxGateway {
        self.store.inbox_gateway()
    }

    /// Run `work` on the writer thread and wait for it, off async workers.
    pub(crate) fn on_writer<R: Send + 'static>(
        &self,
        work: impl FnOnce(&mut grapt_session::inbox::LentInbox<'_>) -> R + Send + 'static,
    ) -> Result<R, WriterRefusal> {
        self.store.on_writer(work)
    }

    pub(crate) fn catalog_snapshot(&self) -> Arc<CatalogProjection> {
        Arc::clone(&self.providers.snapshot().catalog)
    }

    pub(crate) fn plugins_runtime(&self) -> Arc<crate::plugin_runtime::PluginRuntime> {
        Arc::clone(&self.plugins)
    }

    #[cfg(test)]
    pub(crate) fn create_session_record(
        &self,
        seed: &grapt_session::SessionSeed,
    ) -> Result<SessionId, WriterRefusal> {
        self.create_session(seed, None)
            .map(|created| created.record.session)
    }

    /// Create a Session and project its answer in the same writer job, so a
    /// committed create is never answered with a later queue refusal.
    /// `requested` is the client-chosen id the seed carries, if any.
    pub(crate) fn create_session(
        &self,
        seed: &grapt_session::SessionSeed,
        requested: Option<SessionId>,
    ) -> Result<session_info::CommittedSession, WriterRefusal> {
        let (application, seed) = (self.clone(), seed.clone());
        let created = self.on_writer(move |inbox| {
            let created = {
                let authorities =
                    DeterministicAuthorities::new(&*application.clock, &*application.ids);
                let created = SessionPorts::new(&mut *inbox, &authorities).create(&seed);
                match created {
                    Ok(created) => created.session,
                    // A requested id is claimed in its own commit before the
                    // seed. Once claimed, repeating the request cannot succeed,
                    // so the refusal must not invite a retry.
                    Err(error) if requested_claimed(inbox, requested.as_ref()) => {
                        return Err(WriterRefusal::SessionCreate(Box::new(error)));
                    }
                    Err(error) if crate::writer_refusal::job_is_busy(&error) => {
                        return Err(WriterRefusal::SessionCreateBusy(Box::new(error)));
                    }
                    Err(error) => return Err(WriterRefusal::SessionCreate(Box::new(error))),
                }
            };
            application
                .committed_session(inbox, &created)
                .map_err(|error| WriterRefusal::CommittedSession(Box::new(error)))
        })??;
        self.remember_launch(&created.record);
        Ok(created)
    }

    /// Every recorded read of a Session is the moment the launch mode is
    /// cheap to observe. Caching it here means the close-grace loop never
    /// has to touch the store to honour a headless launch.
    pub(crate) fn remember_launch(&self, record: &grapt_session::SessionRecord) {
        if let Some(launch) = record.launch {
            self.coordination.remember_launch(&record.session, launch);
        }
    }

    /// Writer admission: every carried object is re-digested.
    pub(super) fn verify_session_carry(&self, session: &SessionId) -> Result<(), WriterRefusal> {
        self.store
            .verify_session_carry(session, self.executor.artifacts())
    }

    pub(crate) fn ensure_session_writer(&self, session: &SessionId) -> Result<(), WriterRefusal> {
        self.store
            .ensure_session_writer(session, self.executor.artifacts())
    }

    pub(crate) fn session_response(
        &self,
        record: &grapt_session::SessionRecord,
    ) -> Result<SessionResponseDto, InvalidRequestErrorDto> {
        decode(json!({"data": self.session_info(record).map_err(invalid)?})).map_err(invalid)
    }

    pub(crate) fn get_record(
        &self,
        session: &SessionId,
    ) -> Result<grapt_session::SessionRecord, WriterRefusal> {
        use read_projection::WriterSessionRecordError;
        self.session_record_on_writer(session)
            .map_err(|error| match error {
                WriterSessionRecordError::Gateway(source) => WriterRefusal::Gateway(source),
                WriterSessionRecordError::Record(source) => {
                    WriterRefusal::SessionRecord(Box::new(source))
                }
            })
    }

    #[cfg(test)]
    pub(crate) fn message_history(
        &self,
        session: &SessionId,
    ) -> Result<Vec<AssistantMessage>, String> {
        let (clock, ids, session) = (
            Arc::clone(&self.clock),
            Arc::clone(&self.ids),
            session.clone(),
        );
        self.on_writer(move |inbox| {
            let authorities = DeterministicAuthorities::new(&*clock, &*ids);
            SessionPorts::new(inbox, &authorities)
                .history(&session)
                .map_err(|error| error.to_string())
        })
        .map_err(String::from)?
    }

    pub(crate) fn read_artifact(
        &self,
        reference: &grapt_types::ArtifactRef,
    ) -> Result<String, ArtifactReadError> {
        let budget = ReadBudget::new(ARTIFACT_READ_BYTES).ok_or(ArtifactReadError::ZeroBudget)?;
        let mut offset = 0u64;
        let mut bytes = Vec::with_capacity(reference.length() as usize);
        loop {
            let page = self.executor.artifacts().fetch(reference, offset, budget)?;
            if bytes.len().saturating_add(page.bytes().len()) > ARTIFACT_READ_BYTES as usize {
                return Err(ArtifactReadError::ExceedsDurableBound);
            }
            bytes.extend_from_slice(page.bytes());
            match page.next_offset() {
                Some(next) => offset = next,
                None => break,
            }
        }
        Ok(String::from_utf8(bytes)?)
    }
}

/// Whether a client-requested Session id already has a recorded writer: an
/// unreadable authority counts as claimed, because only a clean "not elected"
/// proves a retry is safe.
fn requested_claimed(
    inbox: &grapt_session::inbox::LentInbox<'_>,
    requested: Option<&SessionId>,
) -> bool {
    requested.is_some_and(|session| {
        !matches!(
            inbox
                .store()
                .fencing_token(&AggregateId::Session(session.clone())),
            Err(WriteError::NotElected { .. })
        )
    })
}

#[cfg(test)]
pub(crate) mod test_gateway;

#[cfg(test)]
mod basic_tests;

#[cfg(test)]
mod committed_projection_tests;

#[cfg(test)]
mod session_metrics_tests;
