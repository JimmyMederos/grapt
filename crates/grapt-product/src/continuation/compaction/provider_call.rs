//! The provider-side compaction an OpenAI Responses route tries first, its
//! fallback to Grapt's own summary, and how either one's rebuilt request is
//! judged before and after it commits.
use super::*;
use crate::continuation::summary_owner::SummaryOwner;
use grapt_runtime::AttemptReport;

/// How a server-side compaction attempt ended.
pub(super) enum ServerAttempt {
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
                .map(|provider| (prepared, provider))
                .map_err(ServerAttemptError::ProviderRefused),
            Err(error) => Err(ServerAttemptError::PreparationFailed(error)),
        };
        if context.cancellation.signal().borrow().is_some() {
            return Err(failed("provider compaction cancelled before publication"));
        }
        // A valid item can still leave a request that cannot be sent. Judge
        // the whole rebuilt request before it replaces the active context.
        let attempt = match attempt {
            Ok((prepared, provider)) => match self.unusable_rebuilt(&prepared, &provider, budget) {
                Some(reason) => Err(ServerAttemptError::ProviderRefused(reason)),
                None => Ok((prepared, provider)),
            },
            Err(error) => Err(error),
        };
        match attempt {
            Ok((prepared, provider)) => {
                self.commit(CommitInput {
                    id: id.clone(),
                    step: context.step,
                    prepared,
                    summary: CommittedSummary::Provider(provider),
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
            Err(reason) => {
                // An admitted provider request already selected a fitting
                // prefix and its exact coverage. Keep it for the text
                // fallback; newer history stays outside that cut. A failed
                // preparation or authority binding cannot retain that cut.
                if !retained_prefix {
                    self.admission_diagnosis.restore_request(fallback_request);
                }
                if let Some(cause) = self.failure_cause.filter(|cause| cause.blocks_fallback()) {
                    return Err(failed(cause.message()));
                }
                let reason = if self.size_ceiling.is_some() {
                    "too large".to_owned()
                } else {
                    reason.to_string()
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
                    .rebuilt_estimate(&minimum, budget)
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
    ) -> Result<ProviderCompaction, &'static str> {
        let request = self.compaction_request()?;
        let (authority, searching) = self.compaction_authority(&request)?;
        let model = authority.model().model_ref().clone();
        if &model != request.model() {
            return Err("target changed");
        }
        // Only a prefix rebound to the current model and tool authority can
        // survive a failed provider call. Earlier refusals restore the plan.
        let bytes = self
            .wire_bytes(&request)
            .map_err(|_| "request encoding failed")?;
        if self.size_ceiling.is_some_and(|ceiling| bytes >= ceiling) {
            return Err("coding request exceeds provider compaction budget");
        }
        *retained_prefix = true;
        let owner = SummaryOwner::new(
            self.continuation.gateway.as_ref().clone(),
            self.continuation.artifacts.clone(),
            self.continuation.session.clone(),
            self.ids.clone(),
            self.clock.clone(),
            id.clone(),
            context.step,
        );
        let planned = PlannedAttempt {
            operation_mail: None,
            authority,
            request,
            context: None,
        };
        let (owner, report) = self
            .call
            .run(context, planned, owner)
            .await
            .map_err(|_| "refused")?;
        self.record_failure_cause(&report);
        if self.failure_cause == Some(Cause::Context) {
            self.size_ceiling = Some(bytes);
            self.failure_cause = None;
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
        match &mut request {
            ProviderRequest::OpenAiResponses(request) => {
                request.input.extend(task);
                request.input.push(CodexInputItem::CompactionTrigger)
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
        if self.manual_instructions.is_some() {
            let budget = self
                .targets
                .context_tokens()
                .ok_or("unknown context budget")?;
            if self
                .admission_diagnosis
                .warm_summary_overflow(&request, budget)
                .map_err(|_| "compaction instructions accounting failed")?
                .is_some()
            {
                return Err("compaction instructions exceed provider context budget");
            }
        }
        Ok(request)
    }

    /// The issued model with the coding request's tool grants, and whether
    /// hosted search rides along.
    fn compaction_authority(
        &self,
        request: &ProviderRequest,
    ) -> Result<(PhysicalAttemptAuthoritySnapshot, bool), &'static str> {
        let target = self.targets.issue().map_err(|_| "refused")?;
        let mut builder = PhysicalAttemptAuthoritySnapshot::builder();
        builder.model(target).map_err(|_| "refused")?;
        // The request offers the coding request's tools, byte for byte, so the
        // cached prefix holds; it grants them as the coding attempt did, and
        // the summary call's runner fails any call (NoSummaryTools).
        for visibility in
            crate::target_authority::tool_visibilities(request.tools()).map_err(|_| "refused")?
        {
            builder.tool(visibility).map_err(|_| "refused")?;
        }
        // Hosted web search rides along
        // with the coding request's `tool_choice: auto`.
        // Only when the grant cannot be made does it fall
        // back, named and counted.
        let hosted = crate::target_authority::hosted_visibility(request);
        let searching = hosted.is_some();
        if let Some(visibility) = hosted {
            visibility
                .ok()
                .and_then(|visibility| builder.tool(visibility).ok())
                .ok_or("hosted-tool-offered")?;
        }
        let authority = builder.build().map_err(|_| "refused")?;
        Ok((authority, searching))
    }

    /// Why the coding request a provider compaction leaves could not be
    /// sent: its opaque items beside the instructions, tools, retained input
    /// and output reserve exceed the window or the ceiling admission applies,
    /// or reach a body the provider refused for its size. `None` when it fits
    /// or no admitted request exists to rebuild; one that cannot be counted
    /// is not committed either.
    fn unusable_rebuilt(
        &self,
        prepared: &SummaryPreparation,
        provider: &ProviderCompaction,
        budget: u64,
    ) -> Option<&'static str> {
        const UNCOUNTED: &str = "rebuilt request accounting failed";
        let rebuilt = prepared.rebuilt_provider_input(&provider.replays);
        let Ok(estimate) = self.admission_diagnosis.rebuilt_estimate(&rebuilt, budget) else {
            return Some(UNCOUNTED);
        };
        if estimate.is_some_and(|(count, reserve)| !self.rebuilt_fits(count, reserve, budget)) {
            return Some("rebuilt request does not fit");
        }
        match self.refused_body(&rebuilt) {
            Ok(refused) => refused.map(|_| "too large"),
            Err(_) => Some(UNCOUNTED),
        }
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
    ) -> Result<Option<(u64, u64)>, CompactionFailure> {
        let Some(ceiling) = self.continuation.body_limit() else {
            return Ok(None);
        };
        let bytes = self
            .admission_diagnosis
            .rebuilt_wire_bytes(rebuilt)
            .map_err(|failure| {
                CompactionFailure::failed_source(AccountingError::Rebuilt(failure))
            })?;
        Ok(bytes
            .filter(|bytes| *bytes >= ceiling)
            .map(|bytes| (bytes, ceiling)))
    }

    /// Whether the context a committed summary left can be sent: its count
    /// against the window and the proactive ceiling, and its body against a
    /// body the provider refused for its size, whatever its token count.
    pub(super) fn compacted_fit(
        &self,
        rebuilt: Option<(u64, u32)>,
        refused_body: Option<(u64, u64)>,
        budget: u64,
    ) -> Result<(), CompactionFailure> {
        if let Some((estimate, reserve)) = rebuilt {
            if !self.rebuilt_fits(estimate, reserve, budget) {
                return Err(CompactionFailure::DidNotFit {
                    reason: format!(
                        "the compacted context is {estimate} tokens, still at or above the ceiling of a {budget}-token window"
                    ),
                });
            }
        }
        match refused_body {
            Some((bytes, ceiling)) => Err(CompactionFailure::DidNotFit {
                reason: format!(
                    "the compacted request is {bytes} bytes, at or above the {ceiling}-byte body the provider refused"
                ),
            }),
            None => Ok(()),
        }
    }

    fn record_failure_cause(&mut self, report: &AttemptReport) {
        match &report.provider_failure {
            // A 400 may reject the provider-compaction request shape; its text
            // fallback can still work. Every other detail names the cause.
            Some(failure)
                if failure.class != grapt_provider::ProviderFailureClass::InvalidRequest
                    || failure.classification.is_some() =>
            {
                self.failure_cause = Some(Cause::of(Some(failure)));
            }
            Some(_) => {}
            // A watchdog stall carries no detail, only its terminal reason.
            None => {
                if let StepOutcome::Failed { failure } = &report.outcome {
                    self.failure_cause = Some(Cause::of_reason(failure.reason()));
                }
            }
        }
    }
}

/// The provider's compaction items, validated against the bounds a commit
/// can capture.
fn validated_compaction(
    owner: &SummaryOwner,
    outcome: StepOutcome,
    searching: bool,
    model: &grapt_types::ModelRef,
) -> Result<ProviderCompaction, &'static str> {
    // With search on offer the response must be exactly one compaction
    // item; a search call, text or anything extra is discarded.
    let single = |reason: &'static str| {
        if searching {
            NOT_SINGLE_ITEM
        } else {
            reason
        }
    };
    if owner.rejection().is_some() {
        return Err(single(owner.rejection_reason()));
    }
    match outcome {
        StepOutcome::Ended { .. } => {}
        StepOutcome::Failed { failure } => {
            return Err(
                grapt_engine::continuation::compaction_recovery::fallback_reason(failure.reason()),
            )
        }
        // The summary owner refuses a tool effect (nothing runs: the call's
        // runner is NoSummaryTools), more items than one compaction may
        // commit, and text past its bound.
        StepOutcome::OwnerRejected { .. } => {
            return Err(match owner.rejection() {
                Some(_) => single(owner.rejection_reason()),
                None => "rejected",
            })
        }
    }
    if owner.compaction_states().is_empty() {
        return Err(single("no item"));
    }
    if searching
        && (owner.compaction_states().len() != 1
            || owner.other_items() != 0
            || !owner.text().is_empty())
    {
        return Err(NOT_SINGLE_ITEM);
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
            grapt_provider::ReplayError::CompactionOversize => "oversize",
            grapt_provider::ReplayError::Invalid(_) => "malformed",
        })?;
        if !replay.is_responses_compaction() {
            return Err("malformed");
        }
        bytes = bytes.saturating_add(replay.byte_len());
        replays.push(replay);
    }
    if bytes > MAX_COMPACTION_TOTAL_BYTES {
        return Err("oversize");
    }
    // The states are persisted as received, fields the replay ignores
    // included, so the persisted envelope is bounded, not just the
    // normalized items: a commit that could not capture it would fail
    // the compaction instead of falling back.
    let envelope = serde_json::json!({"items": owner.compaction_states()}).to_string();
    if u64::try_from(envelope.len()).map_or(true, |len| len > retained::MAX_PROVIDER_SUMMARY_BYTES)
    {
        return Err("oversize");
    }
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
    #[error("{0}")]
    ProviderRefused(&'static str),
    #[error("{0}")]
    PreparationFailed(#[source] ProviderCutError),
}
