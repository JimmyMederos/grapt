//! Shared production-provider composition policy.
//!
//! LIVE-HEADLESS owns endpoint, durable execution, and usage publication. This
//! module owns only the RMH policy that must remain common to that path: explicit
//! provider bounds, the platform target adapter, and exact one-time consumption
//! of the credential-authorized bootstrap target before fresh per-attempt issue.

mod agent_mail;
mod coding_request;
mod context_trim;
use std::sync::Arc;

use grapt_provider::{
    ChatGptCodexRequest, PhysicalAttemptAuthoritySnapshot, PromptCacheKey, ProtocolFamily,
    ProviderRequest, ToolChoice, ToolName, ToolVisibility,
};
use grapt_runtime::provider_source::{ContextAdmissionRefusal, PlanRefusalCause};
use grapt_runtime::{HistoryGeneration, PlanRefusal, PlannedAttempt};
use grapt_types::{
    CapabilityId, EffectClass, EgressAuthority, FilesystemAuthority, RealizedEnforcement,
    ResolvedCapability, ResolvedModelTarget, StepNumber,
};

use super::cache_scope::CacheAffinity;
use super::continuation::DurableContinuation;

mod targets;
pub(in crate::dogfood) use targets::TargetError;
pub(in crate::dogfood) use thinking::OutputLimitError;
mod thinking;
mod tool_catalog;
pub(crate) use crate::providers::limits::ProductionProviderLimits;

mod context_hook;
mod image_input;
use context_hook::{apply_session_context_hook, ContextHook};

enum PlanContext {
    Durable(DurableContinuation),
    Transient(Vec<grapt_provider::CodexInputItem>),
}

/// The platform-owned issuer is adapted to this consumer port. It remains the
/// sole authority able to mint a fresh linear target for every attempt.
pub(in crate::dogfood) trait ProductTargetAuthority:
    Send + Sync + 'static
{
    fn protocol_family(&self) -> ProtocolFamily;
    fn issue(&self) -> Result<ResolvedModelTarget, TargetError>;
    fn fallback_target(
        &self,
        _target: &grapt_provider::fallback::FallbackTarget,
    ) -> Result<Arc<dyn ProductTargetAuthority>, TargetError> {
        Err(TargetError::Connection)
    }
    fn context_tokens(&self) -> Option<u64> {
        None
    }
    fn effort_policy(&self) -> grapt_provider::EffortPolicy {
        Default::default()
    }
    /// The selected model's total output ceiling, including thinking tokens.
    fn anthropic_max_tokens(&self) -> Result<grapt_provider::MaxOutputTokens, OutputLimitError> {
        Err(OutputLimitError::MissingLimit)
    }
    /// A requested output budget, capped by the selected model's reported ceiling.
    fn output_bound(
        &self,
        requested: u32,
    ) -> Result<grapt_provider::MaxOutputTokens, OutputLimitError> {
        grapt_provider::MaxOutputTokens::new(requested).ok_or(OutputLimitError::ZeroBudget)
    }
    fn anthropic_thinking(&self) -> Option<grapt_provider::ThinkingConfig> {
        None
    }
    fn request_encoding(&self) -> grapt_provider::RequestEncoding {
        Default::default()
    }
    fn image_input_supported(&self) -> bool {
        false
    }
    fn original_image_detail_supported(&self) -> bool {
        false
    }
    /// Required reasoning metadata declared by the compatible integration.
    fn compatible_reasoning_replay(&self) -> grapt_provider::CompatibleReasoningReplay {
        Default::default()
    }
    /// Whether a self-hosted compatible server bounds output itself, so the
    /// request carries no `max_tokens`.
    fn compatible_output_is_server_bounded(&self) -> bool {
        false
    }
    /// Whether the selected model's account catalog marks it Responses Lite.
    /// The reasoning the selected model's account catalog asks for.
    fn codex_reasoning(&self) -> grapt_provider::CodexReasoning {
        grapt_provider::CodexReasoning::default()
    }
}

#[derive(Debug, thiserror::Error)]
#[error("product tool definition has an invalid name")]
pub(super) struct ToolVisibilityError;

/// The visibility a coding attempt grants each tool it offers. A provider
/// compaction call offers the same tools, so it grants the same.
pub(super) fn tool_visibilities(
    tools: &[grapt_provider::ToolDefinition],
) -> Result<Vec<ToolVisibility>, ToolVisibilityError> {
    tools
        .iter()
        .map(|definition| tool_visibility(&definition.name))
        .collect()
}

/// The visibility a coding attempt grants provider-hosted web search, when
/// its request offers it. A summary or provider compaction that extends that
/// request offers the same search, so it grants the same; `None` when the
/// request offers no hosted search.
pub(super) fn hosted_visibility(
    request: &ProviderRequest,
) -> Option<Result<ToolVisibility, ToolVisibilityError>> {
    let offered = match request {
        ProviderRequest::OpenAiResponses(request) => request.web_search.is_some(),
        ProviderRequest::ChatGptCodex(request) => request.web_search.is_some(),
        ProviderRequest::OpenAiCompatible(_)
        | ProviderRequest::AnthropicMessages(_)
        | ProviderRequest::VertexAnthropic(_)
        | ProviderRequest::GoogleGemini(_)
        | ProviderRequest::VertexGemini(_)
        | ProviderRequest::BedrockConverse(_)
        | ProviderRequest::WatsonxChat(_)
        | ProviderRequest::CohereChat(_) => false,
    };
    offered.then(|| tool_visibility("web_search"))
}

fn tool_visibility(name: &str) -> Result<ToolVisibility, ToolVisibilityError> {
    let required = CapabilityId::derive(&ResolvedCapability::new(
        EffectClass::ToolInvoke,
        None,
        FilesystemAuthority::default(),
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    ));
    Ok(ToolVisibility {
        tool: ToolName::new(name.to_owned()).ok_or(ToolVisibilityError)?,
        required,
        visible: true,
    })
}

pub(super) struct ProductPlan {
    ephemeral: bool,
    retry_feedback: Option<super::session_status::RetryFeedback>,
    family: ProtocolFamily,
    service_tier: Option<grapt_provider::ServiceTier>,
    web_search: Option<grapt_provider::WebSearchSpec>,
    prompt: String,
    cache_affinity: CacheAffinity,
    first_target: Option<ResolvedModelTarget>,
    targets: Arc<dyn ProductTargetAuthority>,
    /// What this execution's configured MCP servers publish, snapshotted once
    /// before planning began. Held rather than re-read so every attempt in one
    /// execution offers the model the same catalog.
    published: Arc<crate::mcp::PublishedTools>,
    context: PlanContext,
    text_only: bool,
    initial_step: StepNumber,
    instructions: Option<super::instructions::EffectiveInstructions>,
    instruction_notices: Option<Vec<grapt_provider::CodexInputItem>>,
    continuity_resume: Option<super::stateengine_resume::ResumeContext>,
    preparation_progress: tokio::sync::watch::Sender<grapt_runtime::step::ContextPreparationStage>,
    accounting: super::continuation::admission::Accounting,
    admission_diagnosis: super::continuation::admission::DiagnosisSlot,
    trim_feedback: Option<super::context_trim_notice::TrimFeedback>,
    trimmed_request: bool,
    /// How many items this request carries that compaction could remove:
    /// earlier inputs before the current one, and model outputs, replays and
    /// tool results from any turn or step. With none, it has nothing to do.
    compactable_items: usize,
    /// Where this request's history starts when a trimmed retry reads from
    /// the newest window the read bounds serve; what lies before is omitted.
    window_floor: Option<grapt_types::EventSeq>,
    context_hook: Option<ContextHook>,
    lifecycle: Option<crate::hooks::plan::LifecyclePlan>,
    /// The Session's `compaction` config: threshold on/off and headroom.
    compaction: super::compaction_config::CompactionSettings,
    /// This execution's Codex sticky-routing token, shared by its requests.
    codex_turn: grapt_provider::CodexTurn,
    /// The Session's permission policy: a tool it withholds is never offered.
    policy: Option<super::permission_preset::ResolvedPolicy>,
    shell_description: Option<String>,
    output_continuation: output_continuation::State,
}

struct RequestBoundary {
    history_start: usize,
    protected_from: usize,
    turn_end: usize,
}

impl RequestBoundary {
    fn after_hook(&mut self, old_prefix: usize, new_prefix: usize, structural: bool) {
        self.history_start = if structural {
            new_prefix + self.history_start.saturating_sub(old_prefix)
        } else {
            new_prefix
        };
        self.protected_from = if structural {
            new_prefix + self.protected_from.saturating_sub(old_prefix)
        } else {
            // A hook may replace an unstructured conversation wholesale; its
            // new messages have no durable origin and stay protected together.
            new_prefix
        };
    }

    /// How many items compaction could remove: the unprotected history, and
    /// every model exchange outside it.
    fn compactable(&self, input: &[grapt_provider::CodexInputItem]) -> usize {
        let history = self.history_start..self.protected_from;
        let outside = input
            .iter()
            .enumerate()
            .filter(|(index, item)| !history.contains(index) && exchange(item))
            .count();
        history.len() + outside
    }
}

/// Whether `item` is part of a model exchange: output, replayed reasoning, a
/// tool call or its result. Instructions, user input and effort updates are
/// not; compaction can only remove exchanges.
fn exchange(item: &grapt_provider::CodexInputItem) -> bool {
    use grapt_provider::{CodexInputItem, InputMessage, MessageRole};
    match item {
        CodexInputItem::Message(InputMessage {
            role: MessageRole::System | MessageRole::User,
            ..
        })
        | CodexInputItem::ImageUser { .. }
        | CodexInputItem::EffortUpdate(_) => false,
        CodexInputItem::Message(InputMessage {
            role: MessageRole::Assistant,
            ..
        })
        | CodexInputItem::AssistantResponseStart
        | CodexInputItem::UserTurnStart
        | CodexInputItem::ProviderReplay(_)
        | CodexInputItem::CompatibleReasoning(_)
        | CodexInputItem::ToolCall { .. }
        | CodexInputItem::TextToolCall { .. }
        | CodexInputItem::ToolOutput { .. }
        | CodexInputItem::ImageToolOutput { .. }
        | CodexInputItem::CompactionTrigger => true,
    }
}

impl ProductPlan {
    fn request_encoding(&self) -> grapt_provider::RequestEncoding {
        self.targets
            .request_encoding()
            .with_service_tier(self.service_tier)
    }

    fn prepare_request_accounting(&mut self) {
        let encoding = self.request_encoding();
        // Ordinary admission retains its conservative byte charge. Encoded
        // sizing belongs to the explicit recovery after unusable compaction.
        let recovery = matches!(&self.context, PlanContext::Durable(continuation) if continuation.trim_requested());
        self.accounting
            .set_recovery_encoding(recovery.then(|| encoding.clone()));
        self.admission_diagnosis.record_encoding(encoding);
    }

    fn prepare_context_hook(
        &self,
        target: &ResolvedModelTarget,
        input: &mut Vec<grapt_provider::CodexInputItem>,
        tools: &mut Vec<grapt_provider::ToolDefinition>,
        boundary: &mut RequestBoundary,
    ) -> Result<(), PlanRefusal> {
        if let Some(hook) = &self.context_hook {
            apply_session_context_hook(hook, target, input, tools, boundary)?;
        }
        Ok(())
    }

    fn finalize_context(
        &mut self,
        request: &mut ProviderRequest,
        boundary: &mut RequestBoundary,
        context: Option<grapt_types::RequestContextIdentity>,
    ) -> Result<Option<grapt_types::RequestContextIdentity>, PlanRefusal> {
        if self.trim_context(request, boundary)? {
            self.admission_diagnosis.discard_partial_projection();
            return Ok(None);
        }
        self.admission_diagnosis
            .record_request(request, boundary.history_start)
            .map_err(|failure| {
                context_trim::refusal(format!(
                    "coding request admission snapshot failed: {failure:?}"
                ))
            })?;
        Ok(context)
    }

    pub(super) fn with_ephemeral(mut self, ephemeral: bool) -> Self {
        self.ephemeral = ephemeral;
        self
    }

    pub(super) fn with_trim_feedback(
        mut self,
        feedback: super::context_trim_notice::TrimFeedback,
    ) -> Self {
        self.trim_feedback = Some(feedback);
        self
    }

    pub(super) fn with_retry_feedback(
        mut self,
        feedback: super::session_status::RetryFeedback,
    ) -> Self {
        self.retry_feedback = Some(feedback);
        self
    }

    pub(super) fn with_codex_session(mut self, session: grapt_types::SessionId) -> Self {
        self.codex_turn = grapt_provider::CodexTurn::for_session(session);
        self
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "every argument is a distinct plan input with no natural grouping;                   bundling them into a struct would only move the same list"
    )]
    pub(super) fn new(
        family: ProtocolFamily,
        prompt: String,
        cache_affinity: impl Into<CacheAffinity>,
        first_target: Option<ResolvedModelTarget>,
        targets: Arc<dyn ProductTargetAuthority>,
        published: Arc<crate::mcp::PublishedTools>,
        continuation: DurableContinuation,
        initial_step: StepNumber,
    ) -> Self {
        Self {
            ephemeral: false,
            retry_feedback: None,
            family,
            service_tier: None,
            web_search: None,
            prompt,
            cache_affinity: cache_affinity.into(),
            first_target,
            targets,
            published,
            text_only: false,
            context: PlanContext::Durable(continuation),
            initial_step,
            instructions: None,
            instruction_notices: None,
            continuity_resume: None,
            preparation_progress: tokio::sync::watch::channel(
                grapt_runtime::step::ContextPreparationStage::Context,
            )
            .0,
            accounting: super::continuation::admission::Accounting::default(),
            codex_turn: grapt_provider::CodexTurn::default(),
            admission_diagnosis: super::continuation::admission::DiagnosisSlot::default(),
            trim_feedback: None,
            trimmed_request: false,
            compactable_items: 0,
            window_floor: None,
            context_hook: None,
            lifecycle: None,
            compaction: super::compaction_config::CompactionSettings::default(),
            policy: None,
            shell_description: None,
            output_continuation: output_continuation::State::default(),
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the transient constructor mirrors the ordinary plan coordinates"
    )]
    pub(super) fn transient(
        family: ProtocolFamily,
        prompt: String,
        prompt_cache_key: PromptCacheKey,
        first_target: ResolvedModelTarget,
        targets: Arc<dyn ProductTargetAuthority>,
        published: Arc<crate::mcp::PublishedTools>,
        context: Vec<grapt_provider::CodexInputItem>,
        initial_step: StepNumber,
    ) -> Self {
        Self {
            ephemeral: false,
            retry_feedback: None,
            family,
            service_tier: None,
            web_search: None,
            prompt,
            cache_affinity: prompt_cache_key.into(),
            first_target: Some(first_target),
            targets,
            published,
            text_only: false,
            context: PlanContext::Transient(context),
            initial_step,
            instructions: None,
            instruction_notices: None,
            continuity_resume: None,
            preparation_progress: tokio::sync::watch::channel(
                grapt_runtime::step::ContextPreparationStage::Context,
            )
            .0,
            accounting: super::continuation::admission::Accounting::default(),
            codex_turn: grapt_provider::CodexTurn::default(),
            admission_diagnosis: super::continuation::admission::DiagnosisSlot::default(),
            trim_feedback: None,
            trimmed_request: false,
            compactable_items: 0,
            window_floor: None,
            context_hook: None,
            lifecycle: None,
            compaction: super::compaction_config::CompactionSettings::default(),
            policy: None,
            shell_description: None,
            output_continuation: output_continuation::State::default(),
        }
    }

    /// An ephemeral side question offers no effects, including built-in tools.
    pub(super) fn text_only(mut self) -> Self {
        self.text_only = true;
        self
    }

    pub(super) fn with_web_search(mut self, search: Option<grapt_provider::WebSearchSpec>) -> Self {
        self.web_search = search;
        self
    }

    pub(super) fn with_admission_diagnosis(
        mut self,
        diagnosis: super::continuation::admission::DiagnosisSlot,
    ) -> Self {
        self.admission_diagnosis = diagnosis;
        self
    }

    pub(super) fn with_policy(mut self, policy: super::permission_preset::ResolvedPolicy) -> Self {
        self.policy = Some(policy);
        self
    }

    pub(super) fn with_shell_description(mut self, description: String) -> Self {
        self.shell_description = Some(description);
        self
    }

    pub(super) fn with_compaction(
        mut self,
        compaction: super::compaction_config::CompactionSettings,
    ) -> Self {
        self.compaction = compaction;
        self
    }

    /// Carry this Session's confirmed-usage calibration across executions.
    pub(super) fn with_session_calibration(
        mut self,
        sessions: super::continuation::admission::SessionCalibrations,
        session: grapt_types::SessionId,
    ) -> Self {
        self.accounting =
            super::continuation::admission::Accounting::for_session(sessions, session);
        self
    }

    pub(super) fn with_continuity_resume(
        mut self,
        resume: super::stateengine_resume::ResumeContext,
    ) -> Self {
        self.continuity_resume =
            Some(resume.with_preparation_progress(self.preparation_progress.clone()));
        self
    }

    pub(super) fn with_instructions(
        mut self,
        instructions: super::instructions::EffectiveInstructions,
    ) -> Self {
        self.instructions = Some(instructions);
        self
    }

    pub(super) fn with_lifecycle(
        mut self,
        runtime: Arc<crate::hooks::HookRuntime>,
        session: grapt_types::SessionId,
    ) -> Self {
        self.lifecycle = Some(crate::hooks::plan::LifecyclePlan::new(runtime, session));
        self
    }

    pub(super) fn with_context_hook(
        mut self,
        plugins: Arc<super::plugins::PluginRuntime>,
        generation: Arc<grapt_plugin::PluginGeneration>,
        session: grapt_types::SessionId,
        agent: grapt_types::AgentId,
        principal: grapt_api::SealedPrincipal,
    ) -> Self {
        self.context_hook = Some(ContextHook {
            plugins,
            generation,
            session,
            agent,
            principal,
        });
        self
    }
}

impl ProductPlan {
    fn admit_context(
        &mut self,
        planned: &PlannedAttempt,
    ) -> Result<Option<grapt_types::CompactionTrigger>, ContextAdmissionRefusal> {
        // Admission's durable reads share one snapshot; the rest judges this
        // plan's own request.
        let durable = match &self.context {
            PlanContext::Durable(continuation) => {
                let attempt = self.accounting.previous_attempt().cloned();
                continuation.read_for_context_admission(move |reader| {
                    Ok(DurableAdmission {
                        confirmed: attempt
                            .map(|attempt| reader.confirmed_usage(&attempt))
                            .transpose(),
                        compactable: compactable_at(reader),
                    })
                })?
            }
            PlanContext::Transient(_) => DurableAdmission {
                confirmed: Ok(None),
                compactable: Ok(true),
            },
        };
        self.context_admission_at(planned, durable)
    }

    fn context_admission_at(
        &mut self,
        planned: &PlannedAttempt,
        durable: DurableAdmission,
    ) -> Result<Option<grapt_types::CompactionTrigger>, ContextAdmissionRefusal> {
        use crate::dogfood::continuation::admission;
        let budget = self
            .targets
            .context_tokens()
            .ok_or(grapt_types::ContextFailure::CompactionFailed)?;
        let confirmed = durable
            .confirmed
            .map_err(ContextAdmissionRefusal::confirmed_usage_unavailable)?;
        // A compacted/rebuilt context no longer contains the old request;
        // its pre-compaction usage must not trigger another compaction.
        let context_usage = confirmed
            .filter(|_| !self.trimmed_request)
            .filter(|_| self.accounting.previous_context_is_retained(planned))
            .and_then(|usage| usage.context);
        let mut estimate = self.accounting.estimate(
            &planned.request,
            planned.authority.model(),
            confirmed.and_then(|usage| usage.input),
        )?;
        if self.trimmed_request {
            estimate.tokens = self
                .request_encoding()
                .estimate(&planned.request)
                .map_err(|_| grapt_types::ContextFailure::CompactionFailed)?;
            estimate.basis = admission::EstimateBasis::Estimated;
        }
        // Both the ceiling and the window judge this one size.
        let judged = self.judged_size(&planned.request, estimate)?;
        self.accounting.record_context(planned.context.as_ref());
        self.admission_diagnosis
            .record_calibration(self.accounting.calibration_for(planned.authority.model()));
        self.admission_diagnosis
            .record_tokens(estimate.tokens, confirmed.and_then(|usage| usage.input));
        let trigger = grapt_types::CompactionTrigger::PolicyThreshold;
        self.admission_diagnosis
            .record(admission::AdmissionDiagnosis {
                trigger,
                estimate_basis: estimate.basis,
                // The number the threshold was judged on.
                estimate: judged,
                budget,
            });
        // Universal ceiling: old auto/suppression settings cannot admit more
        // work past it. The compactor reports repetition/recovery refusals.
        //
        // When the previous request's context is retained but its provider
        // reported no usage, judge the ceiling on this request's local estimate:
        // otherwise a provider that omits usage leaves 90% of the window
        // unreachable and the Session runs until the provider overflows.
        if self.compaction.auto
            && admission::auto_compact_reached(
                admission::ceiling_size(context_usage, judged.into()),
                budget,
                self.compaction.model_auto_compact_token_limit,
            )
        {
            return Ok(Some(trigger));
        }
        let reserve = admission::output_reserve(&planned.request, budget);
        // Compacting again with nothing new since the last compaction would
        // only re-summarize its summary, and so would compacting history whose
        // every call repeats what the last compaction summarized (the reread
        // loop of CONTEXT-QUALITY-01 J04). The threshold then only decides
        // when to compact, as the oracle's is: the request goes out while it
        // fits the model's window, and only a request that does not still
        // asks to compact, which then fails as no progress.
        if !durable.compactable? {
            return Ok((!admission::fits(judged, reserve, budget)).then_some(trigger));
        }
        // `compaction.auto: false` turns off the proactive ceiling above; a
        // request that cannot fit the window still compacts, as the provider's
        // own overflow would make it, and so do a structural bound and a
        // requested compaction.
        //
        // One honest size guards the window: the request at this target's
        // observed ratio, the count the provider charges for the same bytes. A
        // margin here compacted a Session at about half its real usage and
        // refused a summary that fit. An under-count instead reaches the
        // provider's own overflow classification, which the Step recovers with
        // its single bounded rebuild.
        Ok((!admission::fits(judged, reserve, budget)).then_some(trigger))
    }
}

impl ProductPlan {
    /// Compaction cannot shrink a request with nothing compactable, so
    /// refusing it is final. Until this target reports its own usage, a byte
    /// bound, or another target's ratio, only proves it too large when even
    /// the densest tokenizer could not fit it; otherwise the provider's own
    /// count decides, and its usage calibrates the next one.
    fn judged_size(
        &self,
        request: &grapt_provider::ProviderRequest,
        estimate: super::continuation::admission::Estimate,
    ) -> Result<u64, grapt_types::ContextFailure> {
        use super::continuation::admission::{self, EstimateBasis};
        if self.compactable_items != 0 {
            return Ok(estimate.tokens);
        }
        Ok(match estimate.basis {
            EstimateBasis::Estimated => admission::densest(request, estimate.tokens),
            EstimateBasis::Provisional => {
                admission::densest(request, admission::estimate(request)?)
            }
            EstimateBasis::ConfirmedPrefix
            | EstimateBasis::Calibrated
            | EstimateBasis::StructuralWindow => estimate.tokens,
        })
    }
}

/// What context admission reads from the Session's durable history.
struct DurableAdmission {
    confirmed: Result<
        Option<super::continuation::admission::ConfirmedUsage>,
        super::continuation::admission::ConfirmedUsageError,
    >,
    /// Whether anything new since the last compaction could be compacted;
    /// its read failure counts only where admission asks.
    compactable: Result<bool, grapt_types::ContextFailure>,
}

fn compactable_at(
    continuation: &super::continuation::ContinuationRead<'_, '_>,
) -> Result<bool, grapt_types::ContextFailure> {
    Ok(continuation
        .compactable_since_compaction()
        .map_err(|_| grapt_types::ContextFailure::CompactionFailed)?
        && continuation
            .repeated_since_compaction()
            .map_err(|_| grapt_types::ContextFailure::CompactionFailed)?
            .is_none())
}

impl grapt_runtime::AttemptPlan for ProductPlan {
    fn set_service_tier(&mut self, tier: Option<grapt_provider::ServiceTier>) {
        self.service_tier = tier;
    }

    fn fallback_to(&mut self, target: &grapt_provider::fallback::FallbackTarget) -> bool {
        self.switch_fallback(target)
    }

    fn retrying(&mut self, notice: Option<grapt_runtime::step::RetryNotice>) {
        if let Some(feedback) = &self.retry_feedback {
            feedback.observe(notice);
        }
    }

    fn promote_input(
        &mut self,
        input: &grapt_types::MessageId,
    ) -> Result<(), grapt_runtime::InputContextError> {
        if let Some(hooks) = &mut self.lifecycle {
            hooks.promoted();
        }
        if let PlanContext::Durable(continuation) = &mut self.context {
            self.prompt = continuation.promote_input(input)?;
        }
        Ok(())
    }

    fn output_continuation(&mut self, enabled: bool) -> bool {
        let supported = matches!(&self.context, PlanContext::Durable(_));
        self.output_continuation.set(enabled && supported);
        if !enabled {
            if let Some(hooks) = &mut self.lifecycle {
                hooks.clear_stop_continuation_cue();
            }
        }
        supported
    }

    fn admitted(&mut self, attempt: &grapt_types::PhysicalAttemptId) {
        self.accounting.admitted(attempt);
        self.admission_diagnosis.sent();
    }

    fn context_admission(
        &mut self,
        planned: &PlannedAttempt,
    ) -> Result<Option<grapt_types::CompactionTrigger>, ContextAdmissionRefusal> {
        self.admit_context(planned)
    }

    fn context_preparation_progress(
        &self,
    ) -> Option<tokio::sync::watch::Receiver<grapt_runtime::step::ContextPreparationStage>> {
        Some(self.preparation_progress.subscribe())
    }

    fn refresh_context(
        &mut self,
        _step: StepNumber,
        _generation: HistoryGeneration,
    ) -> grapt_runtime::BoxFuture<
        '_,
        Result<(), grapt_runtime::provider_source::ContextPreparationFailure>,
    > {
        Box::pin(async move {
            use grapt_runtime::step::ContextPreparationStage as Stage;
            if let Some(hooks) = &mut self.lifecycle {
                self.preparation_progress.send_replace(Stage::Lifecycle);
                hooks.prepare().await;
            }
            if let Some(resume) = &mut self.continuity_resume {
                self.preparation_progress.send_replace(Stage::Continuity);
                match resume.refresh().await {
                    Ok(()) => {}
                    // An outage never fails the turn; it proceeds and says why.
                    Err(failure) if resume.degrades(failure) => resume.degrade(failure).await,
                    Err(failure) => {
                        crate::diagnostics::report(format!(
                            "stateengine-continuity stage=resume failure={failure:?}"
                        ));
                        return Err(
                            grapt_runtime::provider_source::ContextPreparationFailure::Continuity(
                                failure,
                            ),
                        );
                    }
                }
            }
            Ok(())
        })
    }

    fn continue_on_idle(
        &mut self,
    ) -> grapt_runtime::BoxFuture<'_, Result<bool, grapt_runtime::ContextCleanupError>> {
        let durable = matches!(&self.context, PlanContext::Durable(_));
        Box::pin(async move {
            if !durable {
                return Ok(false);
            }
            match &mut self.lifecycle {
                Some(hooks) => hooks
                    .evaluate_stop()
                    .await
                    .map_err(|error| grapt_runtime::ContextCleanupError::Owner(Box::new(error))),
                None => Ok(false),
            }
        })
    }

    fn shutdown(
        &mut self,
    ) -> grapt_runtime::BoxFuture<'_, Result<(), grapt_runtime::ContextCleanupError>> {
        Box::pin(async move {
            match &mut self.lifecycle {
                Some(hooks) => hooks
                    .stop()
                    .await
                    .map_err(|error| grapt_runtime::ContextCleanupError::Owner(Box::new(error))),
                None => Ok(()),
            }
        })
    }

    fn plan(
        &mut self,
        step: StepNumber,
        ordinal: u32,
        _generation: HistoryGeneration,
    ) -> Result<PlannedAttempt, PlanRefusal> {
        if let Some(hooks) = &self.lifecycle {
            hooks.check().map_err(PlanRefusal::from_source)?;
        }
        self.preparation_progress
            .send_replace(grapt_runtime::step::ContextPreparationStage::Request);
        self.admission_diagnosis.clear();
        // Read before the history, so the request carries nothing past it.
        if let PlanContext::Durable(continuation) = &self.context {
            let coverage = continuation
                .read_for_plan(|reader| reader.planned_coverage().map_err(PlanRefusal::from))?;
            self.admission_diagnosis.record_coverage(coverage);
        }
        // Manual compaction still precedes the first coding dispatch and
        // wins over structural/threshold refusals. Prepare the ordinary request
        // first so the existing warm summary can extend its cached prefix.
        // A failed preparation leaves that owner its bounded cold fallback.
        let requested = if step == self.initial_step && ordinal == 1 {
            match &self.context {
                PlanContext::Durable(continuation) => continuation.read_for_plan(|reader| {
                    reader.compaction_requested().map_err(|failure| {
                        PlanRefusal::new(
                            format!("requested compaction is unreadable: {failure:?}"),
                            None,
                        )
                    })
                })?,
                PlanContext::Transient(_) => false,
            }
        } else {
            false
        };
        let planned = self.coding_request(step);
        if planned
            .as_ref()
            .is_err_and(|refusal| refusal.cause == PlanRefusalCause::CapacityBusy)
        {
            return planned;
        }
        if requested {
            return Err(PlanRefusal::new(
                "a requested compaction runs before this input".to_owned(),
                Some(grapt_types::CompactionTrigger::UserRequested),
            ));
        }
        planned
    }
}

/// The oracle's rule for which models get explicit cache breakpoints
/// (`ProviderTransform`): an Anthropic provider, or a model whose id names
/// Anthropic or Claude, as OpenRouter's `anthropic/claude-*` ids do.
fn compatible_prompt_cache(model: &grapt_types::ModelRef) -> grapt_provider::CompatiblePromptCache {
    let id = model.model().as_str();
    if model.provider().as_str() == "anthropic" || id.contains("anthropic") || id.contains("claude")
    {
        grapt_provider::CompatiblePromptCache::AnthropicBreakpoints
    } else {
        grapt_provider::CompatiblePromptCache::Off
    }
}

#[cfg(test)]
#[path = "production/tests.rs"]
pub(crate) mod tests;

pub(in crate::dogfood) mod output_continuation;
