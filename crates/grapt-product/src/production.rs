//! Shared production-provider composition policy.
//!
//! The headless execution path owns endpoint, durable execution, and usage publication. This
//! module owns only the RMH policy that must remain common to that path: explicit
//! provider bounds, the platform target adapter, and exact one-time consumption
//! of the credential-authorized bootstrap target before fresh per-attempt issue.

mod agent_mail {
    use super::*;

    impl ProductPlan {
        pub(super) fn operation_mail(
            &self,
            step: StepNumber,
        ) -> Result<Option<grapt_session::inbox::operation_mail::OperationMailBatch>, PlanRefusal>
        {
            match &self.context {
                PlanContext::Durable(continuation) => continuation.operation_mail(step),
                PlanContext::Transient(_) => Ok(None),
            }
            .map_err(|detail| PlanRefusal::new(detail.to_string(), None))
        }

        /// Agent mail is the request's final, optional suffix.
        pub(super) fn append_mail(
            input: &mut Vec<grapt_provider::CodexInputItem>,
            contents: &[String],
        ) {
            input.extend(contents.iter().map(|content| {
                grapt_provider::CodexInputItem::Message(grapt_provider::InputMessage {
                    role: grapt_provider::MessageRole::User,
                    content: content.clone(),
                })
            }));
        }
    }
}
mod coding_request;
pub(crate) use coding_request::request_authority;
mod context_trim;
mod parking;
pub(crate) use parking::Parking;
mod wire_metrics;
use std::sync::Arc;

use grapt_provider::{
    ChatGptCodexRequest, PhysicalAttemptAuthoritySnapshot, PromptCacheKey, ProtocolFamily,
    ProviderRequest, ToolChoice,
};
use grapt_runtime::provider_source::{ContextAdmissionRefusal, PlanRefusalCause};
use grapt_runtime::{HistoryGeneration, PlanRefusal, PlannedAttempt};
use grapt_types::{ResolvedModelTarget, StepNumber};

use crate::cache_scope::CacheAffinity;
use crate::continuation::DurableContinuation;

mod targets;
use crate::target_authority::{
    tool_visibilities, tool_visibility, OutputLimitError, ProductTargetAuthority,
};
mod thinking;
mod tool_catalog;
pub(crate) use crate::providers::limits::ProductionProviderLimits;

mod context_hook;
mod image_input;
#[cfg(test)]
pub(crate) use context_hook::HookEdit;
use context_hook::{apply_session_context_hook, ContextHook};

enum PlanContext {
    Durable(Box<DurableContinuation>),
    Transient(Vec<grapt_provider::CodexInputItem>),
}

/// Effective instructions, one-shot notices, continuity resume state, and
/// preparation progress broadcast for a `ProductPlan`.
struct InstructionContext {
    instructions: Option<crate::instructions::EffectiveInstructions>,
    notices: Option<Vec<grapt_provider::CodexInputItem>>,
    continuity_resume: Option<crate::application::stateengine_resume::ResumeContext>,
    preparation_progress: tokio::sync::watch::Sender<grapt_runtime::step::ContextPreparationStage>,
}

impl InstructionContext {
    fn new() -> Self {
        Self {
            instructions: None,
            notices: None,
            continuity_resume: None,
            preparation_progress: tokio::sync::watch::channel(
                grapt_runtime::step::ContextPreparationStage::Context,
            )
            .0,
        }
    }

    fn set_continuity_resume(
        &mut self,
        resume: crate::application::stateengine_resume::ResumeContext,
    ) {
        self.continuity_resume =
            Some(resume.with_preparation_progress(self.preparation_progress.clone()));
    }

    fn report_stage(&self, stage: grapt_runtime::step::ContextPreparationStage) {
        self.preparation_progress.send_replace(stage);
    }

    fn subscribe_progress(
        &self,
    ) -> tokio::sync::watch::Receiver<grapt_runtime::step::ContextPreparationStage> {
        self.preparation_progress.subscribe()
    }
}

pub(crate) struct ProductPlan {
    tool_lens: grapt_types::tool_lens::LensSelection,
    ephemeral: bool,
    shell_continuation: bool,
    retry_feedback: Option<super::session_status::RetryFeedback>,
    route: PlanRoute,
    service_tier: Option<grapt_provider::ServiceTier>,
    web_search: Option<grapt_provider::WebSearchSpec>,
    prompt: String,
    cache_affinity: CacheAffinity,
    /// The Session's pinned conversation cache lifetime.
    conversation_cache: grapt_types::PromptCacheTtl,
    offerings: tool_catalog::ToolOfferings,
    context: PlanContext,
    initial_step: StepNumber,
    prompt_context: InstructionContext,
    admission: context_trim::ContextAdmission,
    context_hook: Option<ContextHook>,
    lifecycle: Option<crate::hooks::LifecyclePlan>,
    parking: Option<Parking>,
    /// This execution's Codex sticky-routing token, shared by its requests.
    codex_turn: grapt_provider::CodexTurn,
    output_continuation: output_continuation::State,
    /// Stands in for a context hook in tests.
    #[cfg(test)]
    hook_edit: Option<HookEdit>,
}

/// Where a plan's requests go: the family, the bootstrap target issued before
/// planning, and the authority later attempts are issued from.
pub(crate) struct PlanRoute {
    pub(crate) family: ProtocolFamily,
    pub(crate) first_target: Option<ResolvedModelTarget>,
    pub(crate) targets: Arc<dyn ProductTargetAuthority>,
}

impl PlanRoute {
    fn issue_target(&mut self) -> Result<ResolvedModelTarget, PlanRefusal> {
        match self.first_target.take() {
            Some(target) => Ok(target),
            None => self.targets.issue().map_err(PlanRefusal::from_source),
        }
    }

    fn restore_first_target(&mut self, target: ResolvedModelTarget) {
        self.first_target = Some(target);
    }

    fn request_encoding(
        &self,
        service_tier: Option<grapt_provider::ServiceTier>,
    ) -> grapt_provider::RequestEncoding {
        self.targets
            .request_encoding()
            .with_service_tier(service_tier)
    }
}

#[derive(Clone)]
struct RequestBoundary {
    history_start: usize,
    protected_from: usize,
    turn_end: usize,
    /// Indices of user inputs a generated notice shortened or replaced.
    shortened_retained_users: std::collections::BTreeSet<usize>,
    /// The indices this request's projection may shorten or replace, each
    /// known by origin, never by text: proven failed historical inputs
    /// (`compaction-failed`), retained objectives, history mail and the
    /// recovery reference.
    provenance: crate::context_projection::Provenance,
    /// What this request carries beyond its durable conversation, which the
    /// request a compaction leaves carries again: instruction updates,
    /// notices, turn context, hook annotations and notices, and cues. Also the
    /// update a compaction's new instruction epoch adds, which this one lacks.
    overlay: Vec<grapt_provider::CodexInputItem>,
    /// Unknown-effect notices paired with their durable sequence numbers so
    /// pre-commit rebuilds drop pre-cut notices consolidated into the prefix.
    unknown_notices: Vec<(u64, grapt_provider::CodexInputItem)>,
    /// The operation mail this request carries, which it carries beside its
    /// durable conversation only until it is sent.
    mail: Vec<grapt_provider::CodexInputItem>,
}

impl RequestBoundary {
    fn after_hook(
        &mut self,
        old_prefix: usize,
        new_prefix: usize,
        structural: bool,
        unchanged: impl Fn(usize) -> Option<usize>,
    ) {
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
        // Proven failures keep their positions only in a structural hook;
        // the rest wherever the hook left their own message as it was, so a
        // hook that only appends still has their notices withdrawn.
        let moved = |index: usize| Some(new_prefix + index.saturating_sub(old_prefix));
        let failed = (self.provenance.failed.iter())
            .filter_map(|index| moved(*index).filter(|_| structural))
            .collect();
        self.shortened_retained_users = (self.shortened_retained_users.iter())
            .filter_map(|index| unchanged(*index))
            .collect();
        self.provenance = self.provenance.moved(unchanged);
        self.provenance.failed = failed;
    }

    /// Put `items` in at `turn_end`, moving what follows it.
    fn splice_turn_end(
        &mut self,
        input: &mut Vec<grapt_provider::CodexInputItem>,
        items: Vec<grapt_provider::CodexInputItem>,
    ) {
        let (at, width) = (self.turn_end, items.len());
        self.provenance =
            (self.provenance).moved(|index| Some(index + usize::from(index >= at) * width));
        input.splice(at..at, items);
    }

    /// How many items compaction could remove: the unprotected history, and
    /// every model exchange outside it.
    fn compactable(&self, input: &[grapt_provider::CodexInputItem]) -> usize {
        self.compactable_items(input, false).count()
    }

    /// What an uncalibrated count of `input` charges a unit per byte: the
    /// items [`Self::compactable`] counts and the agent mail `input` ends with.
    fn byte_charge(
        &self,
        input: &[grapt_provider::CodexInputItem],
    ) -> Option<context_trim::ByteCharge> {
        context_trim::ByteCharge::of(self.compactable_items(input, true))
    }

    fn compactable_items<'a>(
        &'a self,
        input: &'a [grapt_provider::CodexInputItem],
        mail: bool,
    ) -> impl Iterator<Item = &'a grapt_provider::CodexInputItem> {
        use grapt_provider::CodexInputItem::EffortUpdate;
        let history = self.history_start..self.protected_from;
        let end = input.len() - usize::from(matches!(input.last(), Some(EffortUpdate(_))));
        let mail = mail.then(|| end.saturating_sub(self.mail.len())..end);
        input.iter().enumerate().filter_map(move |(index, item)| {
            let keep = history.contains(&index)
                || exchange(item)
                || self.provenance.recorded.contains(&index)
                || mail.as_ref().is_some_and(|r| r.contains(&index));
            keep.then_some(item)
        })
    }
}

/// Whether `item` is part of a model exchange: output, replayed reasoning, a
/// tool call or its result. Instructions, user input and effort updates are
/// not; compaction can only remove exchanges.
pub(in crate::production) fn exchange(item: &grapt_provider::CodexInputItem) -> bool {
    use grapt_provider::{CodexInputItem, InputMessage, MessageRole};
    match item {
        CodexInputItem::Message(InputMessage {
            role: MessageRole::System | MessageRole::RuntimeContext | MessageRole::User,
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
        self.route.request_encoding(self.service_tier)
    }

    /// The encoded body of the request this plan last admitted, as sent:
    /// trimmed, it was measured then; otherwise it is its recorded snapshot.
    fn sent_wire_bytes(&self) -> Option<u64> {
        let diagnosis = &self.admission.diagnosis;
        diagnosis
            .send_outcome()
            .wire_bytes()
            .or_else(|| diagnosis.sent_wire_bytes())
            .or_else(|| {
                diagnosis
                    .coding_request()
                    .and_then(|request| self.request_encoding().wire_bytes(&request).ok())
            })
    }

    /// Record the body size the serving target refused the last sent request
    /// for when the chain ends on it. A rebuild records its own before its
    /// compaction replaces the request snapshot; a refusal that ends the chain
    /// (a second overflow) runs no compaction, and its smaller size is the
    /// one to keep. An overflow is a body limit by the same reading the
    /// rebuild's is ([`crate::continuation::admission::DiagnosisSlot::body_limit_refusal`]);
    /// one that names no bound is counted toward a provisional one.
    fn observe_body_refusal(&self) {
        let PlanContext::Durable(continuation) = &self.context else {
            return;
        };
        let diagnosis = &self.admission.diagnosis;
        if !(diagnosis.was_sent() && diagnosis.was_overflow_refused()) {
            return;
        }
        let budget = self.route.targets.context_tokens();
        let Some(bytes) = self.sent_wire_bytes() else {
            return;
        };
        match diagnosis.body_limit_refusal(bytes, budget) {
            Some(bytes) => continuation.body_refused(bytes),
            // Unless the rebuild already counted this refusal.
            None if diagnosis.take_overflow() => continuation.overflow_unexplained(bytes),
            None => {}
        }
    }

    /// Whether this request is sized by its encoding and trimmed to its
    /// bound: a recovery owes it, or its target refused a smaller body than
    /// its window, which a request that merely fits that window can reach.
    fn trim_requested(&self) -> bool {
        self.admission.durable_trim_recovery
            || self.admission.body_limit.is_some()
            || matches!(&self.context, PlanContext::Durable(continuation) if continuation.trim_requested())
    }

    /// The chain ends: a final request its target answered, usage or not,
    /// bounds its body limit as a later admission would.
    fn observe_final_body(&mut self) {
        let Some((_, _, outcome)) = &self.admission.sent_body else {
            return;
        };
        if self.admission.diagnosis.was_overflow_refused() {
            return;
        }
        let confirmed = (!outcome.answered())
            .then(|| self.previous_confirmed_usage().ok().flatten())
            .flatten();
        self.admission.accept_sent_body(&self.context, confirmed);
    }

    fn prepare_request_accounting(&mut self) {
        let encoding = self.request_encoding();
        let recovery = self.trim_requested();
        self.admission.prepare_request(encoding, recovery);
        // A request a compaction rebuilds is sent to this target, which
        // prepares its image input exactly as this request's.
        let supported = self.route.targets.image_input_supported();
        let original = self.route.targets.original_image_detail_supported();
        self.admission
            .diagnosis
            .record_input_normaliser(Arc::new(move |items| {
                image_input::normalise(items, supported, original)
                    .map_err(|_| grapt_types::ContextFailure::CompactionFailed)
            }));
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
        #[cfg(test)]
        if let Some(edit) = self.hook_edit {
            context_hook::apply_edit(edit, input, tools, boundary)?;
        }
        Ok(())
    }

    #[cfg(test)]
    fn trim_context(
        &mut self,
        request: &mut ProviderRequest,
        boundary: &mut RequestBoundary,
    ) -> Result<bool, PlanRefusal> {
        let trim_requested = self.trim_requested();
        let budget = self.route.targets.context_tokens();
        let encoding = self.request_encoding();
        self.admission
            .trim_request(request, boundary, trim_requested, budget, encoding)
    }

    fn finalize_context(
        &mut self,
        request: &mut ProviderRequest,
        boundary: &mut RequestBoundary,
        context: Option<grapt_types::RequestContextIdentity>,
    ) -> Result<Option<grapt_types::RequestContextIdentity>, PlanRefusal> {
        let trim_requested = self.trim_requested();
        let budget = self.route.targets.context_tokens();
        let encoding = self.request_encoding();
        self.admission.finalize_request(
            request,
            boundary,
            context,
            trim_requested,
            budget,
            encoding,
        )
    }

    pub(crate) fn with_execution_mode(mut self, ephemeral: bool, child: bool) -> Self {
        self.shell_continuation = !ephemeral && !child;
        self.ephemeral = ephemeral;
        self
    }

    pub(crate) fn with_trim_feedback(
        mut self,
        feedback: crate::application::context_trim_notice::TrimFeedback,
    ) -> Self {
        self.admission.trim_feedback = Some(feedback);
        self
    }

    pub(crate) fn with_retry_feedback(
        mut self,
        feedback: super::session_status::RetryFeedback,
    ) -> Self {
        self.retry_feedback = Some(feedback);
        self
    }

    /// Stand in for a context hook that makes `edit`.
    #[cfg(test)]
    pub(crate) fn with_hook_edit(mut self, edit: HookEdit) -> Self {
        self.hook_edit = Some(edit);
        self
    }

    pub(crate) fn with_codex_session(mut self, session: grapt_types::SessionId) -> Self {
        self.codex_turn = grapt_provider::CodexTurn::for_session(session);
        self
    }

    pub(crate) fn new(
        route: PlanRoute,
        prompt: String,
        cache_affinity: impl Into<CacheAffinity>,
        published: Arc<grapt_extensions::mcp::PublishedTools>,
        continuation: DurableContinuation,
        initial_step: StepNumber,
    ) -> Self {
        Self {
            ephemeral: false,
            shell_continuation: false,
            tool_lens: Default::default(),
            retry_feedback: None,
            route,
            service_tier: None,
            web_search: None,
            prompt,
            cache_affinity: cache_affinity.into(),
            conversation_cache: grapt_types::PromptCacheTtl::OneHour,
            offerings: tool_catalog::ToolOfferings::new(published),
            context: PlanContext::Durable(Box::new(continuation)),
            initial_step,
            prompt_context: InstructionContext::new(),
            admission: context_trim::ContextAdmission::default(),
            context_hook: None,
            lifecycle: None,
            parking: None,
            codex_turn: grapt_provider::CodexTurn::default(),
            output_continuation: output_continuation::State::default(),
            #[cfg(test)]
            hook_edit: None,
        }
    }

    pub(crate) fn transient(
        route: PlanRoute,
        prompt: String,
        prompt_cache_key: PromptCacheKey,
        published: Arc<grapt_extensions::mcp::PublishedTools>,
        context: Vec<grapt_provider::CodexInputItem>,
        initial_step: StepNumber,
    ) -> Self {
        Self {
            ephemeral: false,
            shell_continuation: false,
            tool_lens: Default::default(),
            retry_feedback: None,
            route,
            service_tier: None,
            web_search: None,
            prompt,
            cache_affinity: prompt_cache_key.into(),
            conversation_cache: grapt_types::PromptCacheTtl::OneHour,
            offerings: tool_catalog::ToolOfferings::new(published),
            context: PlanContext::Transient(context),
            initial_step,
            prompt_context: InstructionContext::new(),
            admission: context_trim::ContextAdmission::default(),
            context_hook: None,
            lifecycle: None,
            parking: None,
            codex_turn: grapt_provider::CodexTurn::default(),
            output_continuation: output_continuation::State::default(),
            #[cfg(test)]
            hook_edit: None,
        }
    }

    /// An ephemeral side question offers no effects, including built-in tools.
    pub(crate) fn text_only(mut self) -> Self {
        self.offerings.text_only = true;
        self
    }

    pub(crate) fn with_tool_lens(
        mut self,
        selection: grapt_types::tool_lens::LensSelection,
    ) -> Self {
        self.tool_lens = selection;
        self
    }

    pub(crate) fn with_conversation_cache(mut self, ttl: grapt_types::PromptCacheTtl) -> Self {
        self.conversation_cache = ttl;
        self
    }

    pub(crate) fn with_web_search(mut self, search: Option<grapt_provider::WebSearchSpec>) -> Self {
        self.web_search = search;
        self
    }

    pub(crate) fn with_admission_diagnosis(
        mut self,
        diagnosis: crate::continuation::admission::DiagnosisSlot,
    ) -> Self {
        self.admission.diagnosis = diagnosis;
        self
    }

    pub(crate) fn with_policy(mut self, policy: crate::permission_preset::ResolvedPolicy) -> Self {
        self.offerings.policy = Some(policy);
        self
    }

    pub(crate) fn with_shell_description(mut self, description: String) -> Self {
        self.offerings.shell_description = Some(description);
        self
    }

    pub(crate) fn with_compaction(
        mut self,
        compaction: grapt_extensions::compaction_config::CompactionSettings,
    ) -> Self {
        self.admission.compaction = compaction;
        self
    }

    /// Carry this Session's confirmed-usage calibration across executions.
    pub(crate) fn with_session_calibration(
        mut self,
        sessions: crate::continuation::admission::SessionCalibrations,
        session: grapt_types::SessionId,
    ) -> Self {
        self.admission.accounting =
            crate::continuation::admission::Accounting::for_session(sessions, session);
        self
    }

    pub(crate) fn with_continuity_resume(
        mut self,
        resume: crate::application::stateengine_resume::ResumeContext,
    ) -> Self {
        self.prompt_context.set_continuity_resume(resume);
        self
    }

    pub(crate) fn with_instructions(
        mut self,
        instructions: crate::instructions::EffectiveInstructions,
    ) -> Self {
        self.prompt_context.instructions = Some(instructions);
        self
    }

    pub(crate) fn with_lifecycle(
        mut self,
        runtime: Arc<crate::hooks::HookRuntime>,
        session: grapt_types::SessionId,
    ) -> Self {
        self.lifecycle = Some(crate::hooks::LifecyclePlan::new(runtime, session));
        self
    }

    pub(crate) fn with_context_hook(
        mut self,
        plugins: Arc<crate::plugin_runtime::PluginRuntime>,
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

impl grapt_runtime::AttemptPlan for ProductPlan {
    fn set_service_tier(&mut self, tier: Option<grapt_provider::ServiceTier>) {
        self.service_tier = tier;
    }

    fn fallback_to(&mut self, target: &grapt_provider::fallback::FallbackTarget) -> bool {
        self.route.switch_fallback(target)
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

    fn supports_stream_recovery(&self) -> bool {
        matches!(self.context, PlanContext::Durable(_))
    }

    fn output_continuation(&mut self, kind: grapt_runtime::OutputContinuation) -> bool {
        let supported = self.supports_stream_recovery();
        self.output_continuation.set(if supported {
            kind
        } else {
            grapt_runtime::OutputContinuation::Disabled
        });
        if kind == grapt_runtime::OutputContinuation::Disabled {
            if let Some(hooks) = &mut self.lifecycle {
                hooks.clear_stop_continuation_cue();
            }
        }
        supported
    }

    fn preparing(&mut self) {
        self.drop_prompt();
    }

    fn sending(&mut self, sent: grapt_runtime::SentRequest) {
        self.hold_prompt(sent);
    }

    fn admitted(&mut self, attempt: &grapt_types::PhysicalAttemptId) {
        self.admission.admitted(attempt);
        // Record every durable admitted request's wire size so an answer
        // teaches the largest accepted body before any refusal, and clears or
        // refines an active body limit afterwards.
        self.admission.sent_body = match &self.context {
            PlanContext::Durable(continuation) => {
                let outcome = self.admission.diagnosis.send_outcome();
                let bytes = self.admission.diagnosis.sent_wire_bytes();
                continuation
                    .serving_target()
                    .map(|target| (target, bytes, outcome))
            }
            PlanContext::Transient(_) => None,
        };
    }

    fn send_outcome_observer(&self) -> Option<grapt_runtime::SendOutcome> {
        Some(self.admission.diagnosis.send_outcome())
    }

    fn context_admission(
        &mut self,
        planned: &PlannedAttempt,
    ) -> Result<Option<grapt_types::CompactionTrigger>, ContextAdmissionRefusal> {
        let budget = self.route.targets.context_tokens();
        self.admission.admit(&self.context, planned, budget)
    }

    fn context_preparation_progress(
        &self,
    ) -> Option<tokio::sync::watch::Receiver<grapt_runtime::step::ContextPreparationStage>> {
        Some(self.prompt_context.subscribe_progress())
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
                self.prompt_context.report_stage(Stage::Lifecycle);
                hooks.prepare().await;
            }
            if let Some(resume) = &mut self.prompt_context.continuity_resume {
                self.prompt_context
                    .preparation_progress
                    .send_replace(Stage::Continuity);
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
        self.observe_body_refusal();
        self.observe_final_body();
        self.leave_prompt();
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
        self.prompt_context
            .report_stage(grapt_runtime::step::ContextPreparationStage::Request);
        self.admission.begin_plan(step);
        // Manual compaction still precedes the first coding dispatch and
        // wins over structural/threshold refusals. Prepare the ordinary request
        // first so the existing warm summary can extend its cached prefix,
        // and its replacement is judged against that request. One whose
        // preparation failed leaves none to judge by: it keeps its history.
        let first = step == self.initial_step && ordinal == 1;
        let (requested, recovery) = match &self.context {
            PlanContext::Durable(continuation) => {
                // A structural refusal before hooks must never inherit the
                // previous attempt's tool grants.
                continuation.select_history_tools(None);
                let opening =
                    continuation.read_for_plan(move |reader| reader.plan_opening(first))?;
                self.admission.diagnosis.record_coverage(opening.coverage);
                (opening.compaction_requested, opening.recovery)
            }
            PlanContext::Transient(_) => (false, Ok(None)),
        };
        let planned = self.coding_request(step, recovery);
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

#[cfg(test)]
#[path = "production/tests.rs"]
pub(crate) mod tests;

pub(crate) mod output_continuation;
