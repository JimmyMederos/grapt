//! Durable reconstruction of one minimum-tool continuation.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use grapt_permission::PermissionEvent;
#[cfg(test)]
use grapt_provider::CodexToolText;
#[cfg(test)]
use grapt_provider::MAX_CODEX_TOOL_TEXT_BYTES;
use grapt_provider::{CodexInputItem, InputMessage, MessageRole, ToolName};
use grapt_session::inbox::{Inbox, InboxGateway, InboxSnapshotSource};
use grapt_session::SessionHistoryStore;
use grapt_store::artifact::{ArtifactStore, FilesystemArtifactStore};
use grapt_store::event::session_tool_terminal::StoredTerminal;
use grapt_store::session_event_queries::{scoped_rows, scoped_terminals, Scope, ScopedTerminal};
use grapt_store::write::EventStore;
use grapt_types::{MessageId, SessionId, ToolCallId, ToolTerminalOutcome};

pub(super) use grapt_engine::continuation::admission;
use grapt_engine::continuation::artifact_reads;
pub(crate) mod background;
mod compaction;
use context_error::ContextError;
pub(super) use grapt_engine::continuation::compaction_recovery;
pub(crate) use grapt_engine::continuation::context_error;
mod history_error;
mod history_tool;
mod nested_terminal;
mod plan_reads;
pub(crate) mod public_recent;
pub(crate) use grapt_engine::continuation::output_recovery;
pub(crate) use public_recent::ProductContinuationHost;
mod queries;
pub(super) use crate::application::orphaned_effects::{
    orphaned_nested, require_resolved_effects, OrphanScan,
};
pub(crate) use grapt_engine::continuation::files;
use queries::effect_withheld;
pub(crate) mod progress;
pub(crate) use grapt_engine::continuation::recent;
use grapt_engine::continuation::repetition;
#[cfg(test)]
use grapt_engine::continuation::request_context::RequestContext;
use grapt_engine::continuation::request_context::{self, RequestContextConfig};
use grapt_engine::continuation::retained;
#[cfg(test)]
use grapt_engine::continuation::retained_facts;
use grapt_engine::continuation::retained_users;
#[cfg(test)]
use grapt_engine::continuation::retained_users::SUMMARY_LABEL;
#[cfg(test)]
use grapt_engine::continuation::rows::MAX_CONTEXT_ITEMS;
use grapt_engine::continuation::shell_preview;
use grapt_engine::continuation::structural;
pub(super) use grapt_engine::continuation::summarization;
use grapt_engine::continuation::summary_owner;
#[cfg(test)]
use grapt_engine::continuation::unknown_effects;
pub(super) use structural::StructuralAdmission;
#[cfg(test)]
mod test_support;
#[cfg(test)]
use crate::tools::{EDIT_TOOL, READ_TOOL, SHELL_TOOL, WRITE_TOOL};
pub(crate) use artifact_reads::{read_text as read_artifact_text, ArtifactReadError};
pub(super) use compaction::{CompactionAuthorities, ProductCompactor, REFUSED_SUMMARY};
#[cfg(test)]
use grapt_engine::continuation::tool_history::tool_name;
#[cfg(test)]
use history_tool::history;
#[cfg(test)]
use history_tool::stored_calls_for_test as stored_calls_for;
#[cfg(test)]
use history_tool::stored_outputs;
#[cfg(test)]
use history_tool::stored_outputs_for_test as stored_outputs_for;
#[cfg(test)]
use history_tool::tool_projection;
pub(crate) use history_tool::{history_snapshot, project_tool, ToolHistoryError};
#[cfg(test)]
use history_tool::{stored_calls, stored_outputs_projected};
#[cfg(test)]
pub(super) use test_support::promote_test_input;
#[cfg(test)]
pub(super) use test_support::TestContinuationScratch;

pub(crate) use grapt_engine::continuation::rows::LocalImageRead;
#[cfg(test)]
use grapt_engine::continuation::rows::StoredOutput;
#[cfg(test)]
pub(super) use grapt_engine::continuation::rows::MAX_CONTEXT_BYTES;
use grapt_engine::continuation::rows::{BoundedWindow, StoredCall, MAX_CONTINUATION_ROWS};

pub(crate) type ToolProjections =
    HashMap<ToolCallId, Result<ToolProjection, history_tool::ToolHistoryError>>;

#[derive(Debug)]
pub(crate) struct ToolProjection {
    pub(crate) execution: grapt_types::ToolExecution,
    pub(crate) name: String,
    pub(crate) permission_tool: Option<ToolName>,
    pub(crate) image_read: Option<LocalImageRead>,
    pub(crate) input: serde_json::Value,
    /// Why the stored arguments could not be read as an object, if they
    /// could not. A diagnostic about the call, never its outcome: `error`
    /// stays the tool's own terminal error.
    pub(crate) input_invalid: Option<String>,
    pub(crate) output: String,
    pub(crate) error: Option<String>,
    pub(crate) failure_reason: Option<grapt_types::ToolFailureReason>,
    pub(crate) settled: bool,
    /// Unsettled, and provably never ran: its permission was asked and never
    /// granted (see `effect_withheld`).
    pub(crate) never_ran: bool,
    pub(crate) progress: Option<grapt_api::wire::ToolProgressMetadata>,
    pub(crate) files: Vec<files::FinalFile>,
}

#[derive(Debug)]
pub(super) struct DurableContinuation {
    snapshots: Result<InboxSnapshotSource, grapt_store::gateway::GatewayError>,
    gateway: Arc<InboxGateway>,
    artifacts: Arc<FilesystemArtifactStore>,
    session: SessionId,
    input: MessageId,
    /// The target this execution plans for, shared with its compactor: a
    /// provider compaction is sent only to the target that produced it.
    redeemer: Arc<Mutex<Option<grapt_provider::CompactionTarget>>>,
    /// What that target's plan selected beside it, shared with its compactor.
    selected: Arc<Mutex<Selected>>,
    compatible_reasoning: Arc<Mutex<grapt_provider::CompatibleReasoningReplay>>,
    lens_diagnostics: Arc<grapt_engine::tool_lens::LensDiagnostics>,
    recovery: Option<compaction_recovery::Session>,
    /// The plans' admission snapshot, whose request bounds a summary of it.
    coverage: Option<admission::DiagnosisSlot>,
    background: Option<String>,
    /// Where a summary window starts when the history since the retained cut
    /// is past the read bounds: the newest bounded window, opening on an input.
    summary_floor: Option<std::num::NonZeroU64>,
    /// Live body limits shared with the tool seam, so `read_history`
    /// during this execution sees refusals before durable settlement.
    live_body_limits: Option<crate::application::tool_seam::LiveBodyLimits>,
}

/// What a plan selected for its target, which its compactor reads too.
#[derive(Debug)]
struct Selected {
    /// The target's context window, which bounds the retained inputs.
    context_tokens: Option<u64>,
    /// The route and model the target serves on, whose body limit applies.
    serving: Option<compaction_recovery::BodyTarget>,
    /// Whether the request offers `read_history`, which a shortened retained
    /// input may name.
    history_tool: bool,
    /// Active ToolLens pin and vocabulary for durable tool-call replay.
    lens: Option<grapt_engine::tool_lens::ActiveReplayLens>,
}

impl Default for Selected {
    fn default() -> Self {
        Self {
            context_tokens: None,
            serving: None,
            history_tool: true,
            lens: None,
        }
    }
}

/// The queries of one continuation running against a single scoped inbox.
#[derive(Debug)]
pub(crate) struct ContinuationRead<'a, 's> {
    continuation: &'a DurableContinuation,
    inbox: &'a grapt_session::inbox::SnapshotInbox<'s>,
}

impl DurableContinuation {
    pub(super) fn new(
        gateway: InboxGateway,
        artifacts: Arc<FilesystemArtifactStore>,
        session: SessionId,
        input: MessageId,
    ) -> Self {
        Self {
            snapshots: gateway.snapshot_source(),
            gateway: Arc::new(gateway),
            artifacts,
            session,
            input,
            redeemer: Arc::default(),
            selected: Arc::default(),
            compatible_reasoning: Arc::new(Mutex::new(Default::default())),
            lens_diagnostics: Arc::new(grapt_engine::tool_lens::LensDiagnostics::default()),
            recovery: None,
            coverage: None,
            background: None,
            summary_floor: None,
            live_body_limits: None,
        }
    }

    /// Share the tool seam's live body-limit registry with this chain.
    pub(super) fn with_live_body_limits(
        mut self,
        limits: crate::application::tool_seam::LiveBodyLimits,
    ) -> Self {
        self.live_body_limits = Some(limits);
        self
    }

    /// The gateway fixtures seed and read the inbox through.
    #[cfg(test)]
    fn test_gateway(&self) -> &InboxGateway {
        &self.gateway
    }

    pub(super) fn with_background_recovery(mut self, notice: Option<String>) -> Self {
        self.background = notice;
        self
    }

    pub(super) fn with_compaction_recovery(
        mut self,
        registry: compaction_recovery::Registry,
    ) -> Self {
        self.recovery = Some(compaction_recovery::Session::new(
            registry,
            self.session.clone(),
            self.input.clone(),
        ));
        self
    }

    /// Read the promoted input before replacing this chain's context coordinate.
    pub(super) fn promote_input(
        &mut self,
        input: &MessageId,
    ) -> Result<String, grapt_runtime::InputContextError> {
        let session = self.session.clone();
        let promoted_input = input.clone();
        let promoted = crate::application::read_projection::blocking(|| {
            self.gateway
                .exclusive_blocking(move |inbox| inbox.promoted_input(&session, &promoted_input))
        })??;
        self.input = input.clone();
        if let Some(recovery) = &mut self.recovery {
            recovery.promote_input(input);
        }
        Ok(promoted.text)
    }

    pub(crate) fn trim_requested(&self) -> bool {
        self.recovery
            .as_ref()
            .is_some_and(|recovery| recovery.trim_requested())
    }

    /// The smallest body the serving target refused this Session for size.
    pub(crate) fn body_limit(&self) -> Option<u64> {
        let serving = self.serving_target()?;
        self.recovery.as_ref()?.body_limit(&serving)
    }

    /// The body a request to the serving target is trimmed below, while it
    /// holds a body limit.
    pub(crate) fn body_target(&self) -> Option<u64> {
        let serving = self.serving_target()?;
        self.recovery.as_ref()?.body_target(&serving)
    }

    /// The target the last plan selected, which serves its request.
    pub(crate) fn serving_target(&self) -> Option<compaction_recovery::BodyTarget> {
        lock(&self.selected).serving.clone()
    }

    /// The serving target refused a request of `bytes` for its size.
    pub(crate) fn body_refused(&self, bytes: u64) {
        if let (Some(serving), Some(recovery)) = (self.serving_target(), &self.recovery) {
            recovery.body_refused(&serving, bytes);
            // Publish the active target's limit immediately, before
            // durable settlement persists it, for this execution's tools.
            if let (Some(limits), Some(target)) =
                (&self.live_body_limits, serving.calibration_target())
            {
                if let Ok(mut limits) = limits.lock() {
                    limits
                        .entry(self.session.clone())
                        .or_default()
                        .record_refusal(target, bytes);
                }
            }
        }
    }

    /// The serving target refused a request of `bytes` as an overflow that
    /// names no bound ([`compaction_recovery::Session::overflow_unexplained`]).
    pub(crate) fn overflow_unexplained(&self, bytes: u64) {
        if let (Some(serving), Some(recovery)) = (self.serving_target(), &self.recovery) {
            recovery.overflow_unexplained(&serving, bytes);
        }
    }

    /// `target` answered a request of `bytes`.
    pub(crate) fn body_accepted(&self, target: &compaction_recovery::BodyTarget, bytes: u64) {
        if let Some(recovery) = &self.recovery {
            recovery.body_accepted(target, bytes);
        }
        if let (Some(limits), Some(cal_target)) =
            (&self.live_body_limits, target.calibration_target())
        {
            if let Ok(mut limits) = limits.lock() {
                if let Some(entry) = limits.get_mut(&self.session) {
                    entry.record_acceptance(&cal_target, bytes);
                }
            }
        }
    }

    /// The same continuation, sharing its selected target, for the compactor.
    pub(super) fn share(&self) -> Self {
        Self {
            snapshots: self.snapshots.clone(),
            gateway: self.gateway.clone(),
            artifacts: Arc::clone(&self.artifacts),
            session: self.session.clone(),
            input: self.input.clone(),
            redeemer: Arc::clone(&self.redeemer),
            selected: Arc::clone(&self.selected),
            compatible_reasoning: Arc::clone(&self.compatible_reasoning),
            lens_diagnostics: Arc::clone(&self.lens_diagnostics),
            recovery: self.recovery.clone(),
            coverage: self.coverage.clone(),
            background: self.background.clone(),
            summary_floor: self.summary_floor,
            live_body_limits: self.live_body_limits.clone(),
        }
    }

    #[cfg(test)]
    pub(super) fn request_input(
        &self,
        prompt: &str,
        continuation_required: bool,
    ) -> Result<Vec<CodexInputItem>, String> {
        let input = self
            .request_context(prompt, continuation_required, None, true)?
            .into_positioned_input()
            .into_iter()
            .map(|(_, item)| item)
            .collect();
        Ok(input)
    }

    pub(crate) fn operation_mail(
        &self,
        step: grapt_types::StepNumber,
    ) -> Result<
        Option<grapt_session::inbox::operation_mail::OperationMailBatch>,
        crate::stateengine::agent_mail::AgentMailError,
    > {
        crate::stateengine::agent_mail::prepare(&self.gateway, &self.session, step)
    }
}

pub(crate) use retained::{provider_compaction_notice, se_summary_notice};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// How one projection carrier records a reader-pool failure. Every carrier
/// states it: exhausted reader capacity is a wait where the carrier has one,
/// never a detail string that later reads as a terminal refusal.
pub(crate) trait ReadFailure {
    fn read_failed(error: grapt_store::gateway::GatewayError) -> Self;
}

fn planning_read_failure<E: From<String>>(
    error: grapt_store::gateway::GatewayError,
    capacity_busy: impl FnOnce() -> E,
) -> E {
    use grapt_store::gateway::GatewayError;
    match error {
        GatewayError::Busy | GatewayError::StorageStalled => capacity_busy(),
        GatewayError::Closed
        | GatewayError::WriterReentry
        | GatewayError::Panicked
        | GatewayError::ExclusivePanicked
        | GatewayError::LeftOpen
        | GatewayError::OutcomeUnknown
        | GatewayError::Storage(_)
        | GatewayError::SqliteStorage(_)
        | GatewayError::WriterStopped(_)
        | GatewayError::Close(_)
        | GatewayError::Read(_)
        | GatewayError::Start(_) => E::from(error.to_string()),
    }
}

impl ReadFailure for grapt_runtime::PlanRefusal {
    fn read_failed(error: grapt_store::gateway::GatewayError) -> Self {
        planning_read_failure(error, Self::capacity_busy)
    }
}

impl ReadFailure for grapt_runtime::provider_source::ContextAdmissionRefusal {
    fn read_failed(error: grapt_store::gateway::GatewayError) -> Self {
        planning_read_failure(error, || Self::CapacityBusy)
    }
}

#[cfg(test)]
impl ReadFailure for String {
    fn read_failed(error: grapt_store::gateway::GatewayError) -> Self {
        error.to_string()
    }
}

impl ReadFailure for ContextError {
    fn read_failed(error: grapt_store::gateway::GatewayError) -> Self {
        Self::GatewayFailed(error)
    }
}

impl DurableContinuation {
    /// The projection may run on the writer for a memory store, so it owns
    /// a shared copy of this continuation.
    pub(crate) fn read_projection<T, E>(
        &self,
        project: impl FnOnce(&ContinuationRead<'_, '_>) -> Result<T, E> + Send + 'static,
    ) -> Result<T, E>
    where
        T: Send + 'static,
        E: ReadFailure + Send + 'static,
    {
        let continuation = self.share();
        crate::application::read_projection::blocking(|| {
            self.snapshots
                .as_ref()
                .map_err(Clone::clone)?
                .project(move |inbox| {
                    project(&ContinuationRead {
                        continuation: &continuation,
                        inbox,
                    })
                })
        })
        .map_err(E::read_failed)?
    }

    /// Retain typed capacity refusals for one finite planning projection.
    pub(crate) fn read_for_plan<T: Send + 'static>(
        &self,
        project: impl FnOnce(&ContinuationRead<'_, '_>) -> Result<T, grapt_runtime::PlanRefusal>
            + Send
            + 'static,
    ) -> Result<T, grapt_runtime::PlanRefusal> {
        self.read_projection(project)
    }

    /// Context admission is read-only and shares one finite snapshot.
    pub(crate) fn read_for_context_admission<T: Send + 'static>(
        &self,
        project: impl FnOnce(&ContinuationRead<'_, '_>) -> Result<T, grapt_types::ContextFailure>
            + Send
            + 'static,
    ) -> Result<T, grapt_runtime::provider_source::ContextAdmissionRefusal> {
        use grapt_runtime::provider_source::ContextAdmissionRefusal;
        self.read_projection(move |reader| project(reader).map_err(ContextAdmissionRefusal::from))
    }
}

pub(crate) mod evidence_host;
#[cfg(test)]
pub(crate) mod tests;

impl DurableContinuation {
    pub(crate) fn select_target_with_effort(
        &self,
        target: &grapt_types::ResolvedModelTarget,
        family: grapt_provider::ProtocolFamily,
        effort: grapt_provider::EffortPolicy,
    ) {
        *lock(&self.redeemer) =
            Some(grapt_provider::CompactionTarget::of(target, family).with_effort_policy(effort));
        let serving = compaction_recovery::BodyTarget::of(target);
        if let Some(limits) = &self.live_body_limits {
            if let Ok(mut limits) = limits.lock() {
                limits
                    .entry(self.session.clone())
                    .or_default()
                    .select_target(serving.calibration_target());
            }
        }
        lock(&self.selected).serving = Some(serving);
    }

    /// Whether this request offers `read_history`, shared with its compactor.
    pub(crate) fn select_history_tool(&self, offered: bool) {
        lock(&self.selected).history_tool = offered;
    }

    pub(crate) fn select_tool_lens(
        &self,
        pin: grapt_types::tool_lens::LensPin,
        vocabulary: grapt_engine::tool_lens::LensVocabulary,
    ) {
        lock(&self.selected).lens =
            Some(grapt_engine::tool_lens::ActiveReplayLens { pin, vocabulary });
    }

    /// Live pre-commit `CallProjector` reading this execution's active lens and
    /// recording `CallProjected` into its atomic diagnostics when triggered.
    pub(crate) fn call_projector(&self) -> grapt_runtime::CallProjector {
        let selected = Arc::clone(&self.selected);
        let diagnostics = Arc::clone(&self.lens_diagnostics);
        grapt_runtime::CallProjector::dynamic(
            Arc::new(move || {
                lock(&selected).lens.as_ref().map_or_else(
                    || {
                        (
                            grapt_types::tool_lens::LensPin::canonical_current(
                                grapt_types::tool_lens::HostShell::current_default(),
                            ),
                            std::collections::BTreeMap::new(),
                        )
                    },
                    |active| (active.pin, active.vocabulary.wire_to_canonical_map()),
                )
            }),
            Some(Arc::new(move || {
                diagnostics.record(grapt_types::tool_lens::LensDiagnosticKind::CallProjected);
            })),
        )
    }

    /// Shared reader for this execution's active `LensVocabulary`, keeping
    /// tool-call screening aligned with request planning and pre-commit projection.
    pub(crate) fn lens_vocabulary_handle(
        &self,
    ) -> Arc<dyn Fn() -> grapt_engine::tool_lens::LensVocabulary + Send + Sync> {
        let selected = Arc::clone(&self.selected);
        Arc::new(move || {
            lock(&selected).lens.as_ref().map_or_else(
                grapt_engine::tool_lens::LensVocabulary::canonical,
                |active| {
                    active
                        .vocabulary
                        .clone()
                        .with_closed(active.pin.id != grapt_types::tool_lens::LensId::Canonical)
                },
            )
        })
    }

    /// Whether the last plan's final tool list offered `read_history`.
    #[cfg(test)]
    pub(crate) fn history_tool_selected(&self) -> bool {
        lock(&self.selected).history_tool
    }

    /// The selected target's context window, shared with its compactor.
    pub(crate) fn select_context_tokens(&self, tokens: Option<u64>) {
        lock(&self.selected).context_tokens = tokens;
    }

    pub(crate) fn repeated_since_compaction(
        &self,
    ) -> Result<Option<String>, repetition::RepetitionReadError> {
        self.read_projection(|reader| reader.repeated_since_compaction())
    }

    #[cfg(test)]
    pub(crate) fn structural_admission(
        &self,
    ) -> Result<Option<StructuralAdmission>, structural::StructuralReadError> {
        self.read_projection(|reader| reader.structural_admission())
    }

    pub(crate) fn floor_for_trim(
        &mut self,
    ) -> Result<Option<grapt_types::EventSeq>, grapt_runtime::PlanRefusal> {
        let floor = self.read_for_plan(|reader| {
            reader
                .summary_window_floor_at()
                .map_err(grapt_runtime::PlanRefusal::from)
        })?;
        if floor.is_some() {
            self.set_summary_floor(floor);
        }
        Ok(floor)
    }

    pub(super) fn summary_floor(&self) -> Option<grapt_types::EventSeq> {
        self.summary_floor
            .map(|floor| grapt_types::EventSeq::new(floor.get()))
    }

    pub(super) fn set_summary_floor(&mut self, floor: Option<grapt_types::EventSeq>) {
        self.summary_floor = floor.and_then(|floor| std::num::NonZeroU64::new(floor.value()));
    }

    pub(crate) fn summary_window_floor(
        &self,
    ) -> Result<Option<grapt_types::EventSeq>, structural::StructuralReadError> {
        self.read_projection(|reader| reader.summary_window_floor_at())
    }

    #[cfg(test)]
    pub(crate) fn confirmed_usage(
        &self,
        attempt: &grapt_types::PhysicalAttemptId,
    ) -> Result<admission::ConfirmedUsage, admission::ConfirmedUsageError> {
        let attempt = attempt.clone();
        self.read_projection(move |reader| reader.confirmed_usage(&attempt))
    }
}

impl ContinuationRead<'_, '_> {
    pub(crate) fn compactable_since_compaction(
        &self,
    ) -> Result<bool, repetition::RepetitionReadError> {
        repetition::compactable_since_compaction(
            self.inbox,
            &self.continuation.artifacts,
            &self.continuation.session,
            &self.continuation.input,
        )
    }

    pub(crate) fn repeated_since_compaction(
        &self,
    ) -> Result<Option<String>, repetition::RepetitionReadError> {
        repetition::repeated_since_compaction(
            self.inbox,
            &self.continuation.artifacts,
            &ProductContinuationHost,
            &self.continuation.session,
            &self.continuation.input,
        )
    }

    fn summary_window_floor_at(
        &self,
    ) -> Result<Option<grapt_types::EventSeq>, structural::StructuralReadError> {
        let unpreviewed =
            shell_preview::unpreviewed_builtin_tools(crate::tools::BUILTIN_TOOL_NAMES);
        structural::summary_window_floor_at(
            self.inbox,
            &self.continuation.artifacts,
            &self.continuation.session,
            &self.continuation.input,
            Some(shell_preview::preview_budget(&unpreviewed)),
        )
    }

    pub(crate) fn structural_admission(
        &self,
    ) -> Result<Option<StructuralAdmission>, structural::StructuralReadError> {
        let unpreviewed =
            shell_preview::unpreviewed_builtin_tools(crate::tools::BUILTIN_TOOL_NAMES);
        structural::structural_admission(
            self.inbox,
            &self.continuation.artifacts,
            &self.continuation.session,
            &self.continuation.input,
            self.continuation.summary_floor(),
            Some(shell_preview::preview_budget(&unpreviewed)),
        )
    }

    pub(crate) fn compaction_requested(&self) -> Result<bool, grapt_types::ContextFailure> {
        self.inbox
            .pending_compaction(&self.continuation.session)
            .map(|pending| pending.is_some())
            .map_err(|_| grapt_types::ContextFailure::CompactionFailed)
    }

    pub(crate) fn confirmed_usage(
        &self,
        attempt: &grapt_types::PhysicalAttemptId,
    ) -> Result<admission::ConfirmedUsage, admission::ConfirmedUsageError> {
        admission::confirmed_usage_in(
            self.inbox,
            &self.continuation.session,
            attempt,
            |omissions| {
                let _ =
                    crate::history_notices::log_omissions(&self.continuation.session, omissions);
            },
        )
    }
}

impl ReadFailure for repetition::RepetitionReadError {
    fn read_failed(error: grapt_store::gateway::GatewayError) -> Self {
        Self::ReadFailed(error)
    }
}

impl ReadFailure for structural::StructuralReadError {
    fn read_failed(error: grapt_store::gateway::GatewayError) -> Self {
        Self::ReadFailed(error)
    }
}

#[cfg(test)]
impl ReadFailure for admission::ConfirmedUsageError {
    fn read_failed(error: grapt_store::gateway::GatewayError) -> Self {
        Self::GatewayFailed(error)
    }
}

pub(crate) fn confirmed_usage_in<S: grapt_session::inbox::ExposedStore>(
    inbox: &Inbox<S>,
    session: &SessionId,
    attempt: &grapt_types::PhysicalAttemptId,
) -> Result<admission::ConfirmedUsage, admission::ConfirmedUsageError> {
    admission::confirmed_usage_in(inbox, session, attempt, |omissions| {
        let _ = crate::history_notices::log_omissions(session, omissions);
    })
}

impl ReadFailure for summarization::PreparationError {
    fn read_failed(error: grapt_store::gateway::GatewayError) -> Self {
        Self::Failed(summarization::SummaryReadError::GatewayFailed(error))
    }
}

impl DurableContinuation {
    pub(crate) fn select_compatible_reasoning(
        &self,
        policy: grapt_provider::CompatibleReasoningReplay,
    ) {
        *lock(&self.compatible_reasoning) = policy;
    }

    #[cfg(test)]
    pub(super) fn request_context(
        &self,
        prompt: &str,
        continuation_required: bool,
        until: Option<grapt_types::EventSeq>,
        provider_summaries: bool,
    ) -> Result<RequestContext, ContextError> {
        let prompt = prompt.to_owned();
        self.read_projection(move |reader| {
            reader.request_context(&prompt, continuation_required, until, provider_summaries)
        })
    }

    pub(crate) fn request_with_instructions(
        &self,
        prompt: &str,
        continuation_required: bool,
        updates: &[grapt_session::instruction::InstructionUpdate],
    ) -> Result<
        (
            Vec<CodexInputItem>,
            Option<grapt_types::RequestContextIdentity>,
            usize,
        ),
        ContextError,
    > {
        let (prompt, updates) = (prompt.to_owned(), updates.to_vec());
        self.read_projection(move |reader| {
            reader.request_with_instructions(&prompt, continuation_required, &updates)
        })
    }

    #[cfg(test)]
    pub(super) fn prepare_summary(
        &self,
        prompt: &str,
        compaction: &grapt_types::CompactionId,
        context_tokens: u64,
    ) -> Result<summarization::SummaryPreparation, summarization::PreparationError> {
        self.prepare_summary_within(
            prompt,
            compaction,
            context_tokens
                .saturating_sub(admission::DiagnosisSlot::summary_reserve(context_tokens)),
        )
    }

    pub(crate) fn with_coverage(mut self, slot: admission::DiagnosisSlot) -> Self {
        self.coverage = Some(slot);
        self
    }

    pub(super) fn prepare_summary_within(
        &self,
        prompt: &str,
        compaction: &grapt_types::CompactionId,
        history_bytes: u64,
    ) -> Result<summarization::SummaryPreparation, summarization::PreparationError> {
        self.prepare_summary_with_coverage(
            prompt,
            compaction,
            history_bytes,
            summarization::Coverage::Text,
        )
    }

    pub(super) fn prepare_provider_summary(
        &self,
        prompt: &str,
        compaction: &grapt_types::CompactionId,
        context_tokens: u64,
    ) -> Result<summarization::SummaryPreparation, summarization::PreparationError> {
        self.prepare_summary_with_coverage(
            prompt,
            compaction,
            context_tokens
                .saturating_sub(admission::DiagnosisSlot::summary_reserve(context_tokens)),
            summarization::Coverage::Provider,
        )
    }

    fn prepare_summary_with_coverage(
        &self,
        prompt: &str,
        compaction: &grapt_types::CompactionId,
        history_bytes: u64,
        coverage: summarization::Coverage,
    ) -> Result<summarization::SummaryPreparation, summarization::PreparationError> {
        let (prompt, compaction) = (prompt.to_owned(), compaction.clone());
        self.read_projection(move |reader| {
            let redeemer = lock(&reader.continuation.redeemer).clone();
            let active_lens = lock(&reader.continuation.selected).lens.clone();
            let config = reader
                .continuation
                .context_config(redeemer.as_ref(), active_lens.as_ref());
            summarization::prepare_at(
                &config,
                reader.continuation.coverage.as_ref(),
                &ProductContinuationHost,
                reader.inbox,
                summarization::PrepareSummaryRequest {
                    prompt: &prompt,
                    compaction: &compaction,
                    history_bytes,
                    coverage,
                },
            )
        })
    }

    fn context_config<'a>(
        &'a self,
        redeemer: Option<&'a grapt_provider::CompactionTarget>,
        active_lens: Option<&'a grapt_engine::tool_lens::ActiveReplayLens>,
    ) -> RequestContextConfig<'a> {
        RequestContextConfig {
            artifacts: &self.artifacts,
            session: &self.session,
            input: &self.input,
            redeemer,
            compatible_reasoning: *lock(&self.compatible_reasoning),
            summary_floor: self.summary_floor(),
            background: self.background.as_deref(),
            retained_users: {
                let selected = lock(&self.selected);
                retained_users::RetainedBudget::for_window(
                    selected.context_tokens,
                    selected.history_tool,
                )
            },
            active_lens,
            lens_diagnostics: Some(self.lens_diagnostics.as_ref()),
        }
    }
}

impl ContinuationRead<'_, '_> {
    #[cfg(test)]
    pub(super) fn request_context(
        &self,
        prompt: &str,
        continuation_required: bool,
        until: Option<grapt_types::EventSeq>,
        provider_summaries: bool,
    ) -> Result<RequestContext, ContextError> {
        let redeemer = lock(&self.continuation.redeemer).clone();
        let active_lens = lock(&self.continuation.selected).lens.clone();
        let config = self
            .continuation
            .context_config(redeemer.as_ref(), active_lens.as_ref());
        request_context::assemble(
            &config,
            &ProductContinuationHost,
            self.inbox,
            prompt,
            continuation_required,
            until,
            provider_summaries,
        )
    }

    /// The trimmed retry this input owes a failure before it, if any.
    pub(crate) fn durable_recovery(
        &self,
    ) -> Result<Option<grapt_engine::continuation::user_input::DurableRecovery>, ContextError> {
        grapt_engine::continuation::user_input::durable_recovery(
            self.inbox,
            &self.continuation.session,
            &self.continuation.input,
        )
        .map_err(ContextError::from)
    }

    pub(crate) fn request_with_instructions_recovery(
        &self,
        prompt: &str,
        continuation_required: bool,
        updates: &[grapt_session::instruction::InstructionUpdate],
    ) -> Result<request_context::PlannedRecoveryContext, ContextError> {
        let redeemer = lock(&self.continuation.redeemer).clone();
        let active_lens = lock(&self.continuation.selected).lens.clone();
        let config = self
            .continuation
            .context_config(redeemer.as_ref(), active_lens.as_ref());
        let rendered_updates: Vec<_> = updates
            .iter()
            .map(|update| (update.seq, crate::instructions::epoch_update(update)))
            .collect();
        request_context::request_with_instructions_recovery(
            &config,
            &ProductContinuationHost,
            self.inbox,
            prompt,
            continuation_required,
            &rendered_updates,
        )
    }

    pub(crate) fn request_with_instructions(
        &self,
        prompt: &str,
        continuation_required: bool,
        updates: &[grapt_session::instruction::InstructionUpdate],
    ) -> Result<
        (
            Vec<CodexInputItem>,
            Option<grapt_types::RequestContextIdentity>,
            usize,
        ),
        ContextError,
    > {
        let (input, identity, protected_from, _, _) =
            self.request_with_instructions_recovery(prompt, continuation_required, updates)?;
        Ok((input, identity, protected_from))
    }

    pub(crate) fn planned_coverage(
        &self,
    ) -> Result<Option<admission::PlannedCoverage>, summarization::CoverageReadError> {
        summarization::planned_coverage(
            self.inbox,
            &self.continuation.session,
            &self.continuation.input,
        )
    }
}
