mod agent_definitions;
mod application_read;
pub(crate) mod assembly;
mod authority_path;
mod backend_result;
mod background_child;
mod cache_scope;
mod capture;
mod carry;
pub(crate) mod catalog_config;
mod catalog_markdown;
mod catalog_mcp;
mod catalog_origin;
pub(crate) mod catalogs;
pub(crate) mod claude_plugins;
pub(crate) mod command_catalog_route;
mod compact_route;
mod compaction_config;
pub(crate) mod connection_mcp_port;
pub(crate) mod context;
mod context_projection;
mod context_trim_notice;
mod continuation;
pub(crate) mod continuity_attention;
pub(crate) mod continuity_packet;
pub(crate) mod continuity_principal;
mod elicitation;
#[cfg(test)]
mod elicitation_registry_tests;
mod execution;
mod execution_port;
mod execution_started;
mod execution_types;
mod followup;
mod fork_route;
pub(crate) mod form;
pub(crate) mod form_catalog;
mod generation_patch;
pub(crate) mod global_form;
mod global_form_events;
pub(crate) mod history;
mod history_compaction;
mod history_coordinates;
mod history_json;
mod history_notices;
pub(crate) mod hook_import;
mod hooks;
pub(crate) mod host_control;
pub(crate) mod host_registration;
mod host_resume;
mod human_input;
pub(crate) mod input_events;
mod input_metadata;
mod instructions;
pub(crate) mod integration_catalog;
pub(crate) mod integration_catalog_port;
mod interrupt_pending;
mod launch_mode;
pub(crate) mod legacy_names;
pub(crate) mod lifecycle;
pub(crate) mod list;
mod list_metadata;
pub(crate) mod locations;
pub(crate) mod mcp;
pub(crate) mod mcp_auth_route;
pub(crate) mod mcp_config;
pub(crate) mod mcp_content;
mod metadata_bound;
mod orphaned_effects;
mod path_display;
mod pending_list;
pub(crate) mod permission;
mod permission_preset;
mod permission_view;
#[cfg(feature = "loopback-provider-testkit")]
mod permission_view_fault;
pub(crate) mod plugins;
mod process_control;
pub(crate) mod production;
pub(crate) mod projects;
pub(crate) mod prompt_driver;
mod prompt_extensions;
mod prompt_images;
mod prompt_submission;
mod public_content;
mod public_terminal;
pub(crate) mod read_projection;
mod read_refusal;
mod reconcile_route;
mod rewind_route;
pub(crate) mod sandbox_worktree_config;
mod sandbox_worktree_notices;
pub(crate) mod saved_location;
mod schemas;
pub(crate) mod selection;
mod session_capabilities;
pub(crate) mod session_capability_store;
pub(crate) mod session_catalog;
mod session_config;
mod session_cost;
mod session_create;
mod session_info;
mod session_snapshot;
mod session_status;
pub(crate) mod session_title;
mod shell_environment;
mod shell_route;
mod side_route;
mod skills_watch;
mod source_cache;
mod source_file;
#[cfg(feature = "loopback-provider-testkit")]
mod startup_fixture;
mod startup_recovery;
mod step_events;
pub(crate) mod stream_diagnostics;
mod subagent;
pub(crate) mod synthetic_input;
#[cfg(test)]
pub(crate) mod test_provider;
#[cfg(test)]
pub(crate) use self::session_status::SessionStatusEmitter;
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
    self::execution::providers::open(
        targets,
        credential,
        secondary,
        &crate::providers::endpoint::LiveEndpoint::Production(
            grapt_provider::EndpointConfig::new(),
        ),
        limits,
        dispatch,
        grapt_provider::ProviderErrorText::disabled(),
        std::sync::Arc::new(grapt_store::SystemClock),
    )
    .map_err(|error| error.to_string())
}
#[cfg(test)]
mod test_readers;
pub(crate) mod tool_entry;
pub(crate) mod tools;
mod undo_route;
mod usage;
mod wake_admission;
pub(crate) mod wake_custody;
pub(crate) mod wire_dto;
mod writer_observation;
pub(crate) mod writer_refusal;
// Existing route imports use this path for wire DTOs.
pub(crate) use wire_dto as support;
mod web_search;
pub(crate) mod workspace_diff;
pub(crate) mod workspace_worktree;

#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[cfg(test)]
use grapt_api::wire::SessionListQueryDto;
use grapt_api::wire::{
    InvalidRequestErrorDto, ServerConnectedEvent, SessionLookupApplicationError,
    SessionResponseDto, SseLimits, WireId,
};
use grapt_api::DogfoodEventHub;
use grapt_permission::{PermissionHttpState, ToolPermissionAuthority};
use grapt_runtime::SessionPorts;
use grapt_session::inbox::{Inbox, InboxGateway, InboxGatewayOwner};
use grapt_session::{AssistantMessage, SessionSeed};
use grapt_store::artifact::{ArtifactStore, ReadBudget};
use grapt_store::{AggregateId, OsRandomIds, SystemClock, WriteError};
#[cfg(test)]
use grapt_types::ResolvedModelTarget;
use grapt_types::{DeterministicAuthorities, EventId, ExecutionId, IdAuthority, SessionId};
use serde_json::{json, Value};
use writer_refusal::WriterRefusal;

use self::execution_port::ExecutionPort;
use self::public_content::PUBLIC_CONTENT_BYTES;
use self::usage::CompleteUsage;
pub(crate) use self::wire_dto::decode;
use self::wire_dto::{invalid, not_found, ready, static_dto, unknown};
pub(crate) use crate::connections;
pub(crate) use crate::providers::catalog as provider_catalog;
pub(crate) use crate::providers::catalog::CatalogProjection;
pub(crate) use crate::providers::endpoint::LiveEndpoint;
pub(crate) use crate::providers::model_inventory;
pub(crate) use crate::stateengine::resume as stateengine_resume;

/// Durable/runtime capture ceiling: one bounded provider block may be 1 MiB.
const ARTIFACT_READ_BYTES: u64 = grapt_runtime::MAX_BLOCK_CAPTURE_BYTES;
/// Artifact key of the live production execution backend.
pub(crate) const PRODUCTION_ARTIFACT_KEY: &[u8] = b"secode-live-headless1-artifacts-v1";

pub(crate) fn event_hub() -> Result<Arc<DogfoodEventHub>, String> {
    event_hub_with_grace(grapt_api::wire::DEFAULT_CLOSE_GRACE)
}

/// The same hub with a service deployment's own silent-loss grace.
pub(crate) fn event_hub_with_grace(
    close_grace: std::time::Duration,
) -> Result<Arc<DogfoodEventHub>, String> {
    let ids = OsRandomIds::seed().map_err(|error| error.to_string())?;
    let connected_id: EventId = format!("evt_{}", ids.mint().as_str())
        .parse()
        .map_err(|_| "server-connected event id was invalid".to_owned())?;
    let connected = WireId::parse(connected_id.as_str().to_owned())
        .ok_or_else(|| "server-connected wire id was invalid".to_owned())?;
    let limits = SseLimits::production().map_err(|error| error.to_string())?;
    Ok(Arc::new(
        DogfoodEventHub::with_close_grace(
            limits,
            ServerConnectedEvent::new(connected),
            close_grace,
        )
        .map_err(|error| error.to_string())?,
    ))
}

#[derive(Debug, thiserror::Error)]
pub enum ServerRefusal {
    #[error("dogfood composition refused: {0}")]
    Compose(String),
    #[error("dogfood composition refused: {0}")]
    Mcp(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("dogfood composition refused: {0}")]
    StartupRecovery(#[source] Box<dyn std::error::Error + Send + Sync>),
}

#[derive(Clone)]
pub struct ServerApplication {
    readers: Option<grapt_store::gateway::AdmittedReaders>,
    #[cfg(test)]
    _test_provider: Arc<std::sync::OnceLock<test_provider::Server>>,
    external_host: bool,
    service_root: PathBuf,
    wake_slots: Arc<wake_custody::WakeSlots>,
    verified_carries: Arc<carry::VerifiedSessions>,
    prompt_mailbox: prompt_driver::PromptMailbox,
    agent_activity: tokio::sync::watch::Sender<()>,
    writer_observations: writer_observation::WriterObservations,
    hub: Arc<DogfoodEventHub>,
    /// The one writer thread and its readers; shared so they outlive every
    /// clone of the application and stop once the last one drops.
    _gateway_owner: Arc<InboxGatewayOwner>,
    gateway: InboxGateway,
    sandbox_worktree_notices: sandbox_worktree_notices::SandboxWorktreeNotices,
    ids: Arc<OsRandomIds>,
    clock: Arc<SystemClock>,
    pub(crate) providers: crate::providers::generation::Publication,
    skills_watch: Arc<skills_watch::Watch>,
    executor: Arc<dyn ExecutionPort>,
    permissions: Arc<Mutex<PermissionHttpState>>,
    permission_view: Arc<permission_view::PermissionView>,
    tool_permissions: Arc<ToolPermissionAuthority>,
    session_capabilities: Arc<Mutex<session_capabilities::SessionCapabilities>>,
    /// Configured MCP servers, started at most once and then HELD. It is on
    /// the application rather than on a request so a status poll reports a
    /// live session instead of forking a process per call.
    pub(crate) mcp: Arc<mcp::McpRegistry>,
    pub(crate) plugins: Arc<plugins::PluginRuntime>,
    /// This process's subagent runtime generation, taken once at composition.
    /// It separates the operations this runtime owns from those a dead one
    /// left behind; see [`subagent::adopt_runtime`].
    runtime_generation: grapt_types::RuntimeGeneration,
    /// Bounds of the lifetime metrics read behind every Session row.
    metrics_bound: MetricsBound,
    /// The launch modes this process has observed, so the close-grace deadline
    /// loop can honour a headless launch without a store read; see
    /// [`launch_mode::Launches`]. Shared across clones: every clone of one
    /// application answers the stop question from the same observations.
    launches: std::sync::Arc<launch_mode::Launches>,
}

/// A Session row's lifetime metrics take the accounting read's producer-day
/// bounds, not the transcript page's `MAX_HISTORY_ROWS` (SC-HIST-01).
#[derive(Debug, Clone, Copy)]
struct MetricsBound {
    rows: usize,
    bytes: usize,
}

impl MetricsBound {
    const PRODUCTION: Self = Self {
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
    pub(crate) fn mint_execution(&self) -> Result<ExecutionId, String> {
        self.mint_execution_id()
            .ok_or_else(|| "execution identity was invalid".to_owned())
    }

    fn mint_execution_id(&self) -> Option<ExecutionId> {
        ExecutionId::new(format!("exe_{}", self.ids.mint().as_str()))
    }

    pub(crate) fn prepare_provider_generation(
        &self,
        inputs: grapt_platform::PreparedProviderInputs,
        endpoint: &crate::providers::endpoint::LiveEndpoint,
        limits: crate::providers::limits::ProductionProviderLimits,
    ) -> Result<crate::providers::generation::Generation, String> {
        self.executor
            .prepare_provider_generation(inputs, endpoint, limits)
    }

    #[cfg(test)]
    pub(crate) fn reserve_prompt_slot(&self) -> Option<Box<dyn std::any::Any + Send>> {
        self.prompt_mailbox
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
        self.wake_slots
            .reserve_for_workspace(session, workspace)
            .map(|reservation| Box::new(reservation) as Box<dyn std::any::Any + Send>)
            .map_err(|error| error.to_string())
    }

    pub(crate) fn mint_event(&self) -> Result<EventId, String> {
        self.mint_event_checked()
            .map_err(|_| "event identity was invalid".to_owned())
    }

    fn mint_event_checked(&self) -> Result<EventId, grapt_types::IdError> {
        format!("evt_{}", self.ids.mint().as_str()).parse()
    }

    pub(crate) fn inbox_gateway(&self) -> InboxGateway {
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

    pub(crate) fn catalog_snapshot(&self) -> Arc<CatalogProjection> {
        Arc::clone(&self.providers.snapshot().catalog)
    }

    pub(crate) fn plugins_runtime(&self) -> Arc<plugins::PluginRuntime> {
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
                    Err(error) if writer_refusal::job_is_busy(&error) => {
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
            self.launches.remember(&record.session, launch);
        }
    }

    /// Writer admission: every carried object is re-digested.
    pub(super) fn verify_session_carry(&self, session: &SessionId) -> Result<(), WriterRefusal> {
        self.verified_carries.check(
            |bounds| {
                let session = session.clone();
                self.on_writer(move |inbox| {
                    grapt_store::session_content_refs(inbox.store().connection(), &session, &bounds)
                        .map_err(|error| error.to_string())
                })?
                .map_err(WriterRefusal::Refused)
            },
            self.executor.artifacts(),
            session,
            carry::Depth::Digest,
        )
    }

    fn ensure_session_writer(&self, session: &SessionId) -> Result<(), WriterRefusal> {
        self.verify_session_carry(session)?;
        let aggregate = AggregateId::Session(session.clone());
        self.on_writer(move |inbox| match inbox.store().fencing_token(&aggregate) {
            Ok(_) => Ok(()),
            Err(WriteError::NotElected { .. }) => inbox
                .store_mut()
                .elect_writer(&aggregate)
                .map(|_| ())
                .map_err(|error| {
                    writer_refusal::job_refusal(
                        &error,
                        format!("session writer election refused: {error}"),
                    )
                }),
            Err(error) => Err(writer_refusal::job_refusal(
                &error,
                format!("session writer authority is unreadable: {error}"),
            )),
        })?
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

    fn message_history(&self, session: &SessionId) -> Result<Vec<AssistantMessage>, String> {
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

    fn read_artifact(&self, reference: &grapt_types::ArtifactRef) -> Result<String, String> {
        let budget = ReadBudget::new(ARTIFACT_READ_BYTES)
            .ok_or_else(|| "artifact read budget is zero".to_owned())?;
        let mut offset = 0u64;
        let mut bytes = Vec::with_capacity(reference.length() as usize);
        loop {
            let page = self
                .executor
                .artifacts()
                .fetch(reference, offset, budget)
                .map_err(|error| error.to_string())?;
            if bytes.len().saturating_add(page.bytes().len()) > ARTIFACT_READ_BYTES as usize {
                return Err("artifact read exceeded its 1 MiB durable bound".to_owned());
            }
            bytes.extend_from_slice(page.bytes());
            match page.next_offset() {
                Some(next) => offset = next,
                None => break,
            }
        }
        String::from_utf8(bytes).map_err(|_| "artifact is not UTF-8".to_owned())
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
