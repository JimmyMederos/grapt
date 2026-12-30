//! The provider-side compaction an OpenAI Responses route tries first, its
//! fallback to Grapt's own summary, and how either one's rebuilt request is
//! judged before and after it commits.
use super::*;
use crate::continuation::summary_owner::SummaryOwner;

/// How a server-side compaction attempt ended.
pub(super) enum ServerAttempt {
    Skipped,
    Held,
    /// The provider's compaction is committed.
    Committed,
    /// Grapt's own summary follows, with the recorded fallback reason.
    Fallback(retained::ServerOutcome),
}

impl ProductCompactor {
    /// Grapt uses a single trigger policy. When it decides to compact, an OpenAI Responses route
    /// may do it on the provider. Non-blocking provider refusals fall back to Grapt's own
    /// summary in this run, with the reason recorded beside it. The
    /// provider's item covers the whole request it compacted, so it
    /// retains from its own cut, not the one Grapt's summary could carry.
    pub(super) async fn server_compaction(
        &mut self,
        context: &CompactionContext,
        id: &CompactionId,
        budget: u64,
    ) -> Result<ServerAttempt, CompactionFailure> {
        // No new history past the prior cut and a refused provider are
        // one fallback, recorded the same way.
        let fallback_request = self.admission_diagnosis.request_snapshot();
        let provider_cut = self.provider_cut(id, budget);
        let mut retained_prefix = false;
        let attempt = match provider_cut {
            Ok(prepared) => self
                .provider_compaction(context.clone(), id, &mut retained_prefix)
                .await
                .map(|provider| (prepared, provider)),
            Err(ProviderCutError::SummaryPreparationFailed(
                error @ super::summarization::PreparationError::Failed(_),
            )) => return Err(error.into_failure()),
            Err(error @ ProviderCutError::RetentionAccountingFailed { .. }) => {
                return Err(CompactionFailure::failed_source(error))
            }
            Err(error) => Err(ServerAttemptError::PreparationFailed(error)),
        };
        if context.cancellation.signal().borrow().is_some() {
            return Err(failed("provider compaction cancelled before publication"));
        }
        // A valid item can still leave a request that cannot be sent. Judge
        // the whole rebuilt request before it replaces the active context.
        let attempt = match attempt {
            Ok((prepared, provider)) => {
                let nominations = evidence_rehydration::extract_fallback_nominations(
                    &prepared.replaced,
                    evidence_rehydration::MAX_NOMINATIONS,
                );
                let mut verified_evidence = if nominations.is_empty() {
                    None
                } else {
                    let existing = prepared.rebuilt_provider_input(&provider.replays);
                    self.verify_evidence(nominations, existing).await
                };
                if context.cancellation.signal().borrow().is_some() {
                    return Err(failed("provider compaction cancelled before publication"));
                }
                let mut unusable = self.unusable_rebuilt(
                    context.trigger,
                    &prepared,
                    &provider,
                    verified_evidence.as_ref(),
                    budget,
                )?;
                if unusable.is_some() && verified_evidence.is_some() {
                    verified_evidence = None;
                    unusable =
                        self.unusable_rebuilt(context.trigger, &prepared, &provider, None, budget)?;
                }
                match unusable {
                    Some(reason) => Err(ServerAttemptError::ProviderRefused(reason)),
                    None => Ok((prepared, provider, verified_evidence)),
                }
            }
            Err(error) => Err(error),
        };
        match attempt {
            Ok((prepared, provider, verified_evidence)) => {
                self.commit(CommitInput {
                    id: id.clone(),
                    step: context.step,
                    prepared,
                    summary: CommittedSummary::Provider(provider),
                    verified_evidence,
                    trigger: context.trigger,
                    rebuilt_estimate: None,
                    server: None,
                })?;
                crate::diagnostics::report(format!(
                    "session {}: compaction: path: openai-server",
                    self.continuation.session
                ));
                Ok(ServerAttempt::Committed)
            }
            Err(ServerAttemptError::Terminal(failure)) => Err(failure),
            Err(ServerAttemptError::Held) => Ok(ServerAttempt::Held),
            Err(reason) => {
                // An admitted provider request already selected a fitting
                // prefix and its exact coverage. Keep it for the text
                // fallback; newer history stays outside that cut. A failed
                // preparation or authority binding cannot retain that cut.
                if !retained_prefix {
                    self.admission_diagnosis.restore_request(fallback_request);
                }
                let reason = match reason {
                    ServerAttemptError::Oversize(_) => reason.to_string(),
                    _ if self.size_ceiling.is_some() => "too large".to_owned(),
                    _ => reason.to_string(),
                };
                crate::diagnostics::report(format!(
                    "session {}: compaction: path: se-summary; provider fallback: {reason}",
                    self.continuation.session
                ));
                Ok(ServerAttempt::Fallback(retained::ServerOutcome::Fallback {
                    reason,
                }))
            }
        }
    }

    /// The fitting request admission planned, and the summary preparation
    /// for the cut a provider compaction of it retains from.
    fn provider_cut(
        &self,
        id: &CompactionId,
        budget: u64,
    ) -> Result<SummaryPreparation, ProviderCutError> {
        let fallback_coverage = self.admission_diagnosis.covered();
        self.admission_diagnosis
            .retain_fitting_request(budget)
            .map_err(ProviderCutError::CodingRequestRefused)
            .and_then(|()| {
                self.continuation
                    .prepare_provider_summary(&self.prompt, id, budget)
                    .map_err(ProviderCutError::SummaryPreparationFailed)
            })
            .and_then(|prepared| {
                if self.admission_diagnosis.covered() == fallback_coverage {
                    return Ok(prepared);
                }
                // A cached prefix cannot help if the untouched tail alone
                // exceeds the next coding request's budget. Restore the
                // larger cut and summarize that bounded history instead.
                let minimum = prepared.rebuilt_input("");
                let estimate = self
                    .admission_diagnosis
                    .rebuilt_estimate_at(&minimum, Some(prepared.selection.from), budget)
                    .map_err(|_failure| ProviderCutError::RetentionAccountingFailed { _failure })?;
                if estimate
                    .is_some_and(|(count, reserve)| !super::admission::fits(count, reserve, budget))
                {
                    return Err(ProviderCutError::RetainedTailTooLarge);
                }
                Ok(prepared)
            })
    }

    /// Ask the route to compact the request admission last planned, with a
    /// trailing compaction_trigger, and validate what comes back. The `Err`
    /// is the recorded fallback reason.
    async fn provider_compaction(
        &mut self,
        context: CompactionContext,
        id: &CompactionId,
        retained_prefix: &mut bool,
    ) -> Result<ProviderCompaction, ServerAttemptError> {
        let request = self
            .compaction_request()
            .map_err(ServerAttemptError::ProviderRefused)?;
        let (authority, searching) = self.compaction_authority(&request)?;
        let model = authority.model().model_ref().clone();
        if &model != request.model() {
            return Err(failed("provider compaction target changed").into());
        }
        // Only a prefix rebound to the current model and tool authority can
        // survive a failed provider call. Earlier refusals restore the plan.
        let bytes = self.wire_bytes(&request)?;
        if self.size_ceiling.is_some_and(|ceiling| bytes >= ceiling) {
            return Err(ServerAttemptError::ProviderRefused(
                "coding request exceeds provider compaction budget",
            ));
        }
        *retained_prefix = true;
        let owner = self.summary_owner(id, context.step, &model);
        let planned = PlannedAttempt {
            operation_mail: None,
            authority,
            request,
            context: None,
        };
        let automatic = context.trigger != CompactionTrigger::UserRequested
            && self.compiler_mode == grapt_types::request_cache::ContextCompilerMode::Compiler;
        let (owner, report) = Box::pin(self.call.run(context, planned, owner))
            .await
            .map_err(|refusal| {
                self.failure_cause = Cause::of_refusal(&refusal);
                if refusal.is_saturated() {
                    *retained_prefix = false;
                    ServerAttemptError::ProviderRefused("adapter saturated")
                } else {
                    CompactionFailure::failed_source(refusal).into()
                }
            })?;
        if !matches!(report.outcome, StepOutcome::Ended { .. }) {
            let cause = summary_call::unfinished_cause(&report);
            let origin = summary_call::Origin::from_report(&report, owner.drain_bound_exceeded());
            if origin == summary_call::Origin::Terminal
                || (!automatic && cause.blocks_fallback() && !owner.drain_bound_exceeded())
            {
                self.failure_cause = Some(cause);
                return Err(failed(cause.message()).into());
            }
            if report.held_too_long() {
                self.failure_cause = Some(cause);
                return Err(if automatic {
                    ServerAttemptError::Held
                } else {
                    failed(summary_call::HELD_TOO_LONG).into()
                });
            }
            if origin == summary_call::Origin::Overflow {
                self.size_ceiling = Some(bytes);
            }
        }
        validated_compaction(&owner, report.outcome, searching, &model)
    }

    /// The coding request admission last planned, with any manual
    /// instructions and a trailing compaction_trigger.
    fn compaction_request(&self) -> Result<ProviderRequest, &'static str> {
        let mut request = self
            .admission_diagnosis
            .coding_request()
            .ok_or("no coding request")?;
        let task = self.manual_instructions.as_ref().map(|text| {
            CodexInputItem::Message(InputMessage {
                role: MessageRole::User,
                content: format!("Instructions for this compaction:\n{text}"),
            })
        });
        let budget = self
            .targets
            .context_tokens()
            .ok_or("unknown context budget")?;
        let output_limit = super::admission::summary_output_reserve(budget);
        match &mut request {
            ProviderRequest::OpenAiResponses(request) => {
                request.input.extend(task);
                request.input.push(CodexInputItem::CompactionTrigger);
                request.max_output_tokens = grapt_provider::MaxOutputTokens::new(
                    request
                        .max_output_tokens
                        .map_or(output_limit, |current| current.value().min(output_limit)),
                );
            }
            ProviderRequest::ChatGptCodex(request) => {
                request.input.extend(task);
                request.input.push(CodexInputItem::CompactionTrigger)
            }
            ProviderRequest::AnthropicMessages(_)
            | ProviderRequest::VertexAnthropic(_)
            | ProviderRequest::OpenAiCompatible(_)
            | ProviderRequest::BedrockConverse(_)
            | ProviderRequest::GoogleGemini(_)
            | ProviderRequest::CohereChat(_)
            | ProviderRequest::WatsonxChat(_)
            | ProviderRequest::VertexGemini(_) => return Err("unsupported protocol"),
        }
        if self.manual_instructions.is_some()
            && self
                .admission_diagnosis
                .warm_summary_overflow(&request, budget)
                .map_err(|_| "compaction instructions accounting failed")?
                .is_some()
        {
            return Err("compaction instructions exceed provider context budget");
        }
        Ok(request)
    }

    /// The issued model with the coding request's tool grants, and whether
    /// hosted search rides along.
    fn compaction_authority(
        &self,
        request: &ProviderRequest,
    ) -> Result<(PhysicalAttemptAuthoritySnapshot, bool), ServerAttemptError> {
        let target = self
            .targets
            .issue()
            .map_err(CompactionFailure::failed_source)?;
        let mut builder = PhysicalAttemptAuthoritySnapshot::builder();
        builder
            .model(target)
            .map_err(CompactionFailure::failed_source)?;
        // The request offers the coding request's tools, byte for byte, so the
        // cached prefix holds; it grants them as the coding attempt did, and
        // the summary call's runner fails any call (NoSummaryTools).
        for visibility in crate::target_authority::tool_visibilities(request.tools())
            .map_err(CompactionFailure::failed_source)?
        {
            builder
                .tool(visibility)
                .map_err(CompactionFailure::failed_source)?;
        }
        // Hosted web search rides along
        // with the coding request's `tool_choice: auto`.
        let hosted = crate::target_authority::hosted_visibility(request);
        let searching = hosted.is_some();
        if let Some(visibility) = hosted {
            visibility
                .ok()
                .and_then(|tool| builder.tool(tool).ok())
                .ok_or(ServerAttemptError::ProviderRefused("hosted-tool-offered"))?;
        }
        let authority = builder.build().map_err(CompactionFailure::failed_source)?;
        Ok((authority, searching))
    }

    /// Why the coding request a provider compaction leaves could not be
    /// sent: its opaque items beside the instructions, tools, retained input
    /// and output reserve exceed the window or the ceiling admission applies,
    /// or reach a body the provider refused for its size, or, answering an
    /// overflow, would not shrink it. `None` when it fits or no admitted
    /// request exists to rebuild; one that cannot be counted is not
    /// committed either.
    fn unusable_rebuilt(
        &self,
        trigger: CompactionTrigger,
        prepared: &SummaryPreparation,
        provider: &ProviderCompaction,
        evidence: Option<&VerifiedEvidenceSnapshot>,
        budget: u64,
    ) -> Result<Option<&'static str>, CompactionFailure> {
        if self
            .rebuilt_tail_exceeds_structural_bound(prepared, &provider.replays, evidence)
            .map_err(CompactionFailure::failed_source)?
        {
            return Ok(Some("rebuilt tail exceeds structural bound"));
        }
        let rebuilt = prepared.rebuilt_provider_input_with_evidence(&provider.replays, evidence);
        let cut = Some(prepared.selection.from);
        let estimate = self
            .admission_diagnosis
            .rebuilt_estimate_at(&rebuilt, cut, budget)
            .map_err(|failure| {
                CompactionFailure::failed_source(AccountingError::Rebuilt(failure))
            })?;
        if estimate.is_some_and(|(count, reserve)| !self.rebuilt_fits(count, reserve, budget)) {
            return Ok(Some("rebuilt request does not fit"));
        }
        if self.refused_body(&rebuilt, cut)?.is_some() {
            return Ok(Some("too large"));
        }
        // Its opaque items can encode larger than the history they replace.
        Ok(self
            .unshrinking(trigger, prepared, &rebuilt, budget)?
            .map(|_| "rebuilt request would not shrink"))
    }

    /// Whether a rebuilt request of `estimate` fits the window with its
    /// reserve and stays below the proactive ceiling.
    pub(super) fn rebuilt_fits(&self, estimate: u64, reserve: u32, budget: u64) -> bool {
        super::admission::fits(estimate, reserve, budget)
            && !self.ceiling.is_some_and(|limit| {
                super::admission::auto_compact_reached(Some(estimate), budget, limit)
            })
    }

    /// The rebuilt request's body bytes beside the smallest coding request
    /// body the provider refused for its size, when they reach it. A summary
    /// refused as an overflow names no body limit: its output reserve differs.
    pub(super) fn refused_body(
        &self,
        rebuilt: &[CodexInputItem],
        cut: Option<u64>,
    ) -> Result<Option<(u64, u64)>, CompactionFailure> {
        let Some(ceiling) = self.continuation.body_limit() else {
            return Ok(None);
        };
        let bytes = self
            .admission_diagnosis
            .rebuilt_wire_bytes_at(rebuilt, cut)
            .map_err(|failure| {
                CompactionFailure::failed_source(AccountingError::Rebuilt(failure))
            })?;
        Ok(bytes
            .filter(|bytes| *bytes >= ceiling)
            .map(|bytes| (bytes, ceiling)))
    }

    /// The encoded body of the coding request the provider just refused as a
    /// context overflow, where that refusal is a body limit: a body-size code
    /// or status, or a request whose token count fits the window, by the
    /// reading the plan's own refusal record uses
    /// ([`super::admission::DiagnosisSlot::body_limit_refusal`]). A refusal
    /// that names no bound is recorded as such, so a second one in a row
    /// still bounds the next request
    /// ([`super::compaction_recovery::Session::overflow_unexplained`]).
    pub(super) fn overflow_body(&self) -> Option<u64> {
        let bytes = self
            .admission_diagnosis
            .sent_request()
            .and_then(|request| self.wire_bytes(&request).ok())
            .or_else(|| self.admission_diagnosis.sent_wire_bytes())?;
        let body = self
            .admission_diagnosis
            .body_limit_refusal(bytes, self.targets.context_tokens());
        if body.is_none() && self.admission_diagnosis.take_overflow() {
            self.continuation.overflow_unexplained(bytes);
        }
        body
    }

    /// A summary that would not shrink the request is not committed. After a
    /// refused body, the step's rebuild needs no summary: the next request
    /// is trimmed below that body, so the rebuild ends there uncommitted.
    /// Otherwise the compaction made no progress, and a `/compact` settles
    /// as failed with its history intact.
    pub(super) fn keep_prior(
        &mut self,
        trigger: CompactionTrigger,
        why: &str,
    ) -> Result<(), CompactionFailure> {
        crate::diagnostics::report(format!(
            "session {}: compaction kept the prior context: {why}",
            self.continuation.session
        ));
        if trigger == CompactionTrigger::ContextOverflow && self.continuation.body_limit().is_some()
        {
            self.kept_prior = true;
            return Ok(());
        }
        Err(CompactionFailure::NoProgress {
            reason: format!("{why}, so the history it would replace was kept"),
        })
    }

    /// Rebuild the boundary delta and fit accounting at the next shorter cut.
    pub(super) fn try_step_down_prefix(
        &self,
        prepared: SummaryPreparation,
    ) -> Result<SummaryPreparation, CompactionFailure> {
        self.continuation
            .step_down_preserved_prefix(prepared)
            .map(|(updated, _)| updated)
            .map_err(CompactionFailure::failed_source)
    }

    /// What a summary of `prepared` as `text` leaves, judged before it
    /// commits: the token estimate of the coding request it rebuilds, beside
    /// its reserve, or why it is not committed ([`Self::unshrinking`]). A
    /// `/compact` replaces usable history: one whose replacement would not
    /// fit is refused before it publishes, its history intact.
    pub(super) fn judged_summary(
        &self,
        trigger: CompactionTrigger,
        prepared: &SummaryPreparation,
        text: &str,
        evidence: Option<&VerifiedEvidenceSnapshot>,
        budget: u64,
    ) -> Result<Judged, CompactionFailure> {
        if text.len() >= prepared.removed_bytes {
            return Ok(Judged::Keep(
                "summary does not reduce retained context".to_owned(),
            ));
        }
        let rebuilt_input = prepared.rebuilt_input_with_evidence(text, evidence);
        if let Some(why) = self.unshrinking(trigger, prepared, &rebuilt_input, budget)? {
            return Ok(Judged::Keep(why));
        }
        let rebuilt = self.rebuilt_estimate(prepared, text, evidence, trigger, budget)?;
        Ok(
            match self.compacted_fit_pre_commit(prepared, rebuilt, budget) {
                Ok(()) => Judged::Commit(rebuilt),
                Err(unfit) if trigger == CompactionTrigger::UserRequested => {
                    Judged::Keep(unfit.detail().into_owned())
                }
                Err(unfit) => Judged::Unfit(unfit),
            },
        )
    }

    /// Pre-commit fit validation for the compiled next request.
    ///
    /// Fails before any descriptor commit when the rebuilt request exceeds the
    /// context window + output headroom (or proactive ceiling). Probes only the
    /// strictly mandatory protected minimum (envelope/instructions/tools,
    /// governing objective, active current input, live current-turn tool pairs,
    /// and required replays — excluding optional working-set exchanges,
    /// secondary retained users, ledger, reference, summary, and pending mail)
    /// to classify [`CompactionFailure::Unfittable`] vs [`CompactionFailure::DidNotFit`].
    pub(super) fn compacted_fit_pre_commit(
        &self,
        prepared: &SummaryPreparation,
        rebuilt: Option<(u64, u32)>,
        budget: u64,
    ) -> Result<(), CompactionFailure> {
        match rebuilt {
            Some((estimate, reserve)) if !self.rebuilt_fits(estimate, reserve, budget) => {
                if let Ok(Some((min_estimate, min_reserve))) =
                    self.admission_diagnosis.protected_minimum_estimate(
                        &prepared.protected_minimum,
                        Some(prepared.selection.from),
                        budget,
                    )
                {
                    if !super::admission::fits(min_estimate, min_reserve, budget) {
                        return Err(CompactionFailure::Unfittable {
                            reason: format!(
                                "the protected minimum context alone is {min_estimate} tokens (with {min_reserve}-token output reserve), exceeding the {budget}-token window; prior state is preserved — switch to a larger-context model, shorten current input or instructions, or start a fresh session"
                            ),
                        });
                    }
                }
                Err(CompactionFailure::DidNotFit {
                    reason: format!(
                        "the compacted context is {estimate} tokens, still at or above the ceiling of a {budget}-token window; prior state is preserved"
                    ),
                })
            }
            _ => Ok(()),
        }
    }

    /// Why the replacement `rebuilt` of `prepared` is not committed, if it
    /// is not. The history a summary replaces is the last state the provider
    /// accepted, or was asked to accept. Where a refusal owes a smaller
    /// request ([`Self::shrink_owed`]), a summary whose rebuilt request,
    /// retained originals and recovery reference included, is no smaller on
    /// the wire only grows toward the bound the provider showed. A `/compact`
    /// replaces history that was usable: one that grows the request on the
    /// wire, escapes included, past what the window holds at a token per
    /// encoded byte could leave nothing sendable. Nor is one committed that
    /// reaches a body the provider refused, whatever its trigger. The prior
    /// state stands instead.
    pub(super) fn unshrinking(
        &self,
        trigger: CompactionTrigger,
        prepared: &SummaryPreparation,
        rebuilt: &[CodexInputItem],
        budget: u64,
    ) -> Result<Option<String>, CompactionFailure> {
        let manual = trigger == CompactionTrigger::UserRequested && !self.shrink_owed(trigger);
        if self.shrink_owed(trigger) || manual {
            if let Some((after, before, reserve)) = self.wire(prepared, rebuilt, budget)? {
                if after >= before && !manual {
                    return Ok(Some("the summary would not shrink the request".to_owned()));
                }
                if after >= before && !super::admission::fits(after, reserve, budget) {
                    return Ok(Some(format!(
                        "the compacted request encodes to {after} bytes, more than the {before} it replaces and past a {budget}-token window"
                    )));
                }
            }
        }
        Ok(self
            .refused_body(rebuilt, Some(prepared.selection.from))?
            .map(|(bytes, ceiling)| {
                format!("the compacted request is {bytes} bytes, at or above the {ceiling}-byte body the provider refused")
            }))
    }

    /// Whether this run, for `trigger`, must leave a request smaller on the
    /// wire than the one it replaces: one answering a request the provider
    /// refused as an overflow, a refused body among them, or one whose own
    /// request the provider refused for its size ([`Self::size_ceiling`]).
    /// Either refusal shows a bound below what Grapt sends, and a summary that
    /// grows the request it replaces only moves toward it. A `/compact`, a
    /// threshold or a structural bound that met no refusal replaces a request
    /// nothing refused: its summary commits where its rebuilt request fits the
    /// window and stays below any body the provider refused.
    fn shrink_owed(&self, trigger: CompactionTrigger) -> bool {
        trigger == CompactionTrigger::ContextOverflow || self.size_ceiling.is_some()
    }

    /// The request `rebuilt` leaves and the one it replaces, measured as
    /// encoded: JSON escaping and image bodies included, which local units
    /// leave out; with the output reserve a `budget`-token window keeps
    /// beside them. The request as sent, where one stands, is the request
    /// replaced; otherwise (a `/compact` whose request was refused before it
    /// was built) the history replaced and `rebuilt` are measured in that
    /// request's instructions and tools, or failing those in one summary
    /// request's envelope. `None` where neither can be measured.
    fn wire(
        &self,
        prepared: &SummaryPreparation,
        rebuilt: &[CodexInputItem],
        budget: u64,
    ) -> Result<Option<(u64, u64, u32)>, CompactionFailure> {
        let accounting =
            |failure| CompactionFailure::failed_source(AccountingError::Rebuilt(failure));
        let cut = Some(prepared.selection.from);
        if let (Some(prior), Some(sent)) =
            (self.replaced_wire, self.admission_diagnosis.sent_request())
        {
            let after = self
                .admission_diagnosis
                .rebuilt_wire_bytes_at(rebuilt, cut)
                .map_err(accounting)?;
            if let Some(after) = after {
                return Ok(Some((
                    after,
                    prior,
                    super::admission::output_reserve(&sent, budget),
                )));
            }
        }
        if prepared.replaced.is_empty() {
            return Ok(None);
        }
        // A plan refused before its request was built left its instructions
        // and tools: both are measured in them, as that request sends them.
        if self.admission_diagnosis.sent_request().is_none() {
            let diagnosis = &self.admission_diagnosis;
            let reserve = diagnosis
                .rebuilt_estimate(&[], budget)
                .map_err(accounting)?;
            let after = diagnosis
                .rebuilt_wire_bytes_at(rebuilt, cut)
                .map_err(accounting)?;
            let before = diagnosis
                .rebuilt_wire_bytes(&prepared.replaced)
                .map_err(accounting)?;
            if let (Some(after), Some(before), Some((_, reserve))) = (after, before, reserve) {
                return Ok(Some((after, before, reserve)));
            }
        }
        let target = self
            .targets
            .issue()
            .map_err(CompactionFailure::failed_source)?;
        let envelope = self
            .cold_request(target.model_ref().clone(), Vec::new(), budget)
            .map_err(CompactionFailure::failed_source)?;
        let encoding = (self.admission_diagnosis.request_encoding())
            .unwrap_or_else(|| self.targets.request_encoding());
        let (after, before) = wire_sizes(&encoding, &envelope, &prepared.replaced, rebuilt)
            .map_err(CompactionFailure::failed_source)?;
        let reserve = super::admission::output_reserve(&envelope, budget);
        Ok(Some((after, before, reserve)))
    }
}

/// The provider's compaction items, validated against the bounds a commit
/// can capture.
fn validated_compaction(
    owner: &SummaryOwner,
    outcome: StepOutcome,
    searching: bool,
    model: &grapt_types::ModelRef,
) -> Result<ProviderCompaction, ServerAttemptError> {
    use grapt_provider::{CompactionBound, CompactionOversize, ReplayError};
    let refused = ServerAttemptError::ProviderRefused;
    // With search on offer the response must be exactly one compaction
    // item; a search call, text or anything extra is discarded.
    let single = |reason: &'static str| {
        if searching {
            refused(NOT_SINGLE_ITEM)
        } else {
            refused(reason)
        }
    };
    if owner.rejection().is_some() {
        if !searching {
            let (items, limit) = (owner.compaction_items(), retained::MAX_COMPACTION_ITEMS);
            CompactionOversize::check(CompactionBound::Count, items, limit)?;
        }
        return Err(single(owner.rejection_reason()));
    }
    match outcome {
        StepOutcome::Ended { .. } => {}
        StepOutcome::Failed { failure } => {
            return Err(refused(
                grapt_engine::continuation::compaction_recovery::fallback_reason(failure.reason()),
            ))
        }
        StepOutcome::OwnerRejected { .. } => return Err(refused("rejected")),
    }
    if owner.compaction_states().is_empty() {
        return Err(single("no item"));
    }
    if searching
        && (owner.compaction_states().len() != 1
            || owner.other_items() != 0
            || !owner.text().is_empty())
    {
        return Err(refused(NOT_SINGLE_ITEM));
    }
    let mut bytes = 0usize;
    let mut replays = Vec::new();
    for state in owner.compaction_states() {
        let replay = grapt_provider::ProviderReplay::restore(
            model.provider().clone(),
            model.model().clone(),
            model.variant().cloned(),
            state,
        )
        .map_err(|reason| match reason {
            ReplayError::CompactionOversize(oversize) => oversize.into(),
            ReplayError::Invalid(_) => refused("malformed"),
        })?;
        if !replay.is_responses_compaction() {
            return Err(refused("malformed"));
        }
        bytes = bytes.saturating_add(replay.byte_len());
        replays.push(replay);
    }
    CompactionOversize::check(CompactionBound::Total, bytes, MAX_COMPACTION_TOTAL_BYTES)?;
    // The states are persisted as received, fields the replay ignores
    // included, so the persisted envelope is bounded, not just the
    // normalized items: a commit that could not capture it would fail
    // the compaction instead of falling back.
    let envelope = serde_json::json!({"items": owner.compaction_states()}).to_string();
    let limit = usize::try_from(retained::MAX_PROVIDER_SUMMARY_BYTES).unwrap_or(usize::MAX);
    CompactionOversize::check(CompactionBound::Envelope, envelope.len(), limit)?;
    Ok(ProviderCompaction {
        items: owner.compaction_states().len(),
        envelope,
        bytes,
        compatibility: grapt_types::SummaryCompatibility::bind(model),
        tokens: owner.tokens().unwrap_or((None, None)),
        ignored_text_bytes: owner.text().len(),
        replays,
    })
}

/// Try each warm prefix with and then without verified evidence. Only the
/// final decision can discard evidence, since a shorter prefix may fit it.
pub(super) fn judge_text_with_optional_evidence(
    mut prepared: SummaryPreparation,
    evidence: &mut Option<VerifiedEvidenceSnapshot>,
    mut judge: impl FnMut(
        &SummaryPreparation,
        Option<&VerifiedEvidenceSnapshot>,
    ) -> Result<Judged, CompactionFailure>,
    step_down: impl Fn(SummaryPreparation) -> Result<SummaryPreparation, CompactionFailure>,
) -> Result<(SummaryPreparation, Judged), CompactionFailure> {
    loop {
        let mut candidate_ev = evidence.clone();
        let judged = judge_optional_evidence(&mut candidate_ev, |ev| judge(&prepared, ev))?;
        if matches!(judged, Judged::Commit(_))
            || prepared.selection.preserved_prefix_until.is_none()
        {
            *evidence = candidate_ev;
            return Ok((prepared, judged));
        }
        prepared = step_down(prepared)?;
    }
}

/// Judge a candidate summary with optional verified evidence, clearing the
/// optional evidence and retrying once when tight fit refuses the combined form.
pub(super) fn judge_optional_evidence<F>(
    evidence: &mut Option<VerifiedEvidenceSnapshot>,
    mut judge: F,
) -> Result<Judged, CompactionFailure>
where
    F: FnMut(Option<&VerifiedEvidenceSnapshot>) -> Result<Judged, CompactionFailure>,
{
    match judge(evidence.as_ref())? {
        Judged::Commit(rebuilt) => Ok(Judged::Commit(rebuilt)),
        _ if evidence.is_some() => {
            *evidence = None;
            judge(None)
        }
        other => Ok(other),
    }
}

/// What judging a summary before it commits decided.
pub(super) enum Judged {
    /// It commits: the rebuilt request's estimate and reserve, where one is
    /// rebuilt to judge.
    Commit(Option<(u64, u32)>),
    /// It is not committed, for this reason; the prior context stands.
    Keep(String),
    /// Pre-commit validation refused to commit an unfit or unfittable epoch.
    Unfit(CompactionFailure),
}

/// Whether `failure`, a summary that could not be made with `cause` its
/// transport's, failed for its size: refused as an overflow, no request
/// fitting, or no progress made. An authentication, quota or usage limit, a
/// refused shape, a source, commit or settlement failure is not, and is
/// reported as it is.
pub(super) fn size_bound(failure: &CompactionFailure, cause: Option<Cause>) -> bool {
    let context = cause == Some(Cause::Context);
    match failure {
        CompactionFailure::NoProgress { .. }
        | CompactionFailure::Repeated { .. }
        | CompactionFailure::DidNotFit { .. } => cause.is_none() || context,
        CompactionFailure::Failed(_) => context,
        CompactionFailure::SourceFailed(_)
        | CompactionFailure::CommitFailed(_)
        | CompactionFailure::SettlementFailed { .. }
        | CompactionFailure::NoProgressSource(_)
        | CompactionFailure::Unfittable { .. } => false,
    }
}

/// The encoded bodies of `rebuilt` and of `replaced`, each as the input of
/// `envelope`, the one request both are measured in.
pub(super) fn wire_sizes(
    encoding: &grapt_provider::RequestEncoding,
    envelope: &ProviderRequest,
    replaced: &[CodexInputItem],
    rebuilt: &[CodexInputItem],
) -> Result<(u64, u64), grapt_provider::RequestEncodingError> {
    let wire = |items: &[CodexInputItem]| {
        let mut request = envelope.clone();
        let input = super::admission::input_mut(&mut request);
        input.clear();
        input.extend_from_slice(items);
        encoding.wire_bytes(&request)
    };
    Ok((wire(rebuilt)?, wire(replaced)?))
}

#[derive(Debug, thiserror::Error)]
enum ProviderCutError {
    #[error("{0}")]
    CodingRequestRefused(&'static str),
    #[error("{0}")]
    SummaryPreparationFailed(#[source] crate::continuation::summarization::PreparationError),
    #[error("retained context accounting failed")]
    RetentionAccountingFailed {
        _failure: grapt_types::ContextFailure,
    },
    #[error("retained tail exceeds provider compaction budget")]
    RetainedTailTooLarge,
}

#[derive(Debug, thiserror::Error)]
enum ServerAttemptError {
    #[error("provider compaction held open past its deadline")]
    Held,
    #[error("{0}")]
    Terminal(#[from] CompactionFailure),
    #[error("{0}")]
    ProviderRefused(&'static str),
    /// Its items were refused for their size or number: which check, and by how much.
    #[error("{0}")]
    Oversize(#[from] grapt_provider::CompactionOversize),
    #[error("{0}")]
    PreparationFailed(#[source] ProviderCutError),
}
