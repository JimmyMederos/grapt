//! In-turn deterministic compaction fallback when model summarization fails
//! under `ContextCompilerMode::Compiler`.

use grapt_engine::continuation::deterministic_fallback::{
    build_checkpoint, DeterministicFallbackError, MAX_CHECKPOINT_BYTES,
    MAX_MINIMAL_CHECKPOINT_BYTES,
};
use grapt_types::request_cache::ContextCompilerMode;
use grapt_types::EventSeq;

use super::*;

#[derive(Debug, thiserror::Error)]
enum FallbackBuildError {
    #[error("{0}")]
    Gateway(#[source] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    Build(#[from] DeterministicFallbackError),
}

impl crate::continuation::ReadFailure for FallbackBuildError {
    fn read_failed(error: grapt_store::gateway::GatewayError) -> Self {
        Self::Gateway(error)
    }
}

/// Whether an automatic compaction failure should be rescued in-turn with a
/// deterministic checkpoint derived from durable history.
pub(super) fn should_activate(
    mode: ContextCompilerMode,
    trigger: CompactionTrigger,
    failure: &CompactionFailure,
    cause: Option<Cause>,
) -> bool {
    if mode != ContextCompilerMode::Compiler || trigger == CompactionTrigger::UserRequested {
        return false;
    }
    if let Some(cause) = cause {
        match cause {
            Cause::Authentication | Cause::Quota | Cause::UsageLimit { .. } => return false,
            Cause::Context
            | Cause::Transient
            | Cause::Other
            | Cause::NoProgress
            | Cause::DidNotFit
            | Cause::PayloadDidNotFit
            | Cause::Unfittable => {}
        }
    }
    match failure {
        CompactionFailure::Failed(_)
        | CompactionFailure::SourceFailed(_)
        | CompactionFailure::NoProgress { .. }
        | CompactionFailure::NoProgressSource(_)
        | CompactionFailure::DidNotFit { .. } => true,
        CompactionFailure::Repeated { .. }
        | CompactionFailure::CommitFailed(_)
        | CompactionFailure::SettlementFailed { .. }
        | CompactionFailure::Unfittable { .. } => false,
    }
}

/// Whether a `Judged::Keep` refusal should attempt an in-turn deterministic
/// fallback checkpoint instead of keeping prior context directly.
pub(super) fn should_fallback_on_keep(
    mode: ContextCompilerMode,
    trigger: CompactionTrigger,
    body_overflow: bool,
) -> bool {
    !body_overflow
        && mode == ContextCompilerMode::Compiler
        && trigger != CompactionTrigger::UserRequested
}

/// Whether a `NoProgress` / `DidNotFit` failure from the deterministic
/// fallback itself should fall back to `keep_prior` to preserve Baseline's
/// trimmed-request recovery under a recorded body limit.
pub(super) fn should_recover_keep_prior(
    trigger: CompactionTrigger,
    has_body_limit: bool,
    failure: &CompactionFailure,
) -> bool {
    trigger == CompactionTrigger::ContextOverflow
        && has_body_limit
        && matches!(
            failure,
            CompactionFailure::NoProgress { .. } | CompactionFailure::DidNotFit { .. }
        )
}

pub(super) type CancelSignal = tokio::sync::watch::Receiver<Option<InterruptionSource>>;

pub(super) struct TextSummaryCompletion<'a> {
    pub(super) id: CompactionId,
    pub(super) step: grapt_types::StepNumber,
    pub(super) trigger: CompactionTrigger,
    pub(super) budget: u64,
    pub(super) server: Option<retained::ServerOutcome>,
    pub(super) summarized: Result<
        (
            SummaryPreparation,
            super::summary_owner::SummaryOwner,
            retained::SummaryPlan,
        ),
        CompactionFailure,
    >,
    pub(super) cancel: &'a CancelSignal,
}

pub(super) struct FallbackCommitRequest<'a> {
    pub(super) id: CompactionId,
    pub(super) step: grapt_types::StepNumber,
    pub(super) trigger: CompactionTrigger,
    pub(super) budget: u64,
    pub(super) server: Option<retained::ServerOutcome>,
    pub(super) prepared: Option<SummaryPreparation>,
    pub(super) original_failure: &'a CompactionFailure,
    pub(super) cancel: &'a CancelSignal,
}

fn server_fallback_reason(failure: &CompactionFailure) -> String {
    if failure.detail() == provider_call::HELD_TOO_LONG {
        "held-too-long".to_owned()
    } else {
        "server-compaction-failed".to_owned()
    }
}

impl ProductCompactor {
    /// Attempt OpenAI/ChatGPT server-side compaction when configured, routing
    /// terminal server failures (`HELD_TOO_LONG`, `Cause::Other`) through the
    /// compiler deterministic-fallback gate. Returns `Ok(None)` when committed
    /// (by server compaction or deterministic fallback) and `Ok(Some(outcome))`
    /// to proceed to Grapt's text summarizer.
    pub(super) async fn try_server_compaction(
        &mut self,
        context: &CompactionContext,
        id: &CompactionId,
        budget: u64,
        cancel: &CancelSignal,
    ) -> Result<Option<Option<retained::ServerOutcome>>, CompactionFailure> {
        if !(self.server_side
            && matches!(
                self.targets.protocol_family(),
                ProtocolFamily::OpenAiResponses | ProtocolFamily::ChatGptCodex
            ))
        {
            return Ok(Some(None));
        }
        match self.server_compaction(context, id, budget).await {
            Ok(provider_call::ServerAttempt::Committed) => Ok(None),
            Ok(provider_call::ServerAttempt::Fallback(outcome)) => Ok(Some(Some(outcome))),
            Err(failure) => {
                self.fallback_after_server_failure(
                    id.clone(),
                    context.step,
                    context.trigger,
                    budget,
                    failure,
                    cancel,
                )?;
                Ok(None)
            }
        }
    }

    /// Route terminal provider-compaction failures (`HELD_TOO_LONG`,
    /// `Cause::Other`) through the same compiler deterministic-fallback gate.
    pub(super) fn fallback_after_server_failure(
        &mut self,
        id: CompactionId,
        step: grapt_types::StepNumber,
        trigger: CompactionTrigger,
        budget: u64,
        failure: CompactionFailure,
        cancel: &CancelSignal,
    ) -> Result<(), CompactionFailure> {
        if cancel.borrow().is_some()
            || !should_activate(self.compiler_mode, trigger, &failure, self.failure_cause)
        {
            return Err(failure);
        }
        let reason = server_fallback_reason(&failure);
        self.deterministic_fallback_commit(FallbackCommitRequest {
            id,
            step,
            trigger,
            budget,
            server: Some(retained::ServerOutcome::Fallback { reason }),
            prepared: None,
            original_failure: &failure,
            cancel,
        })
    }

    async fn parse_and_verify_evidence(
        &self,
        raw_text: &str,
        prepared: &SummaryPreparation,
    ) -> (String, Option<VerifiedEvidenceSnapshot>) {
        let parsed = evidence_rehydration::parse_nominations(raw_text);
        let evidence = if parsed.nominations.is_empty() {
            None
        } else {
            self.verify_evidence(
                parsed.nominations,
                prepared.rebuilt_input(&parsed.cleaned_summary),
            )
            .await
        };
        (parsed.cleaned_summary, evidence)
    }

    /// Judge a text summary attempt, invoking the deterministic fallback
    /// checkpoint in `ContextCompilerMode::Compiler` when automatic
    /// summarization fails, fails to shrink on non-body overflow, or produces
    /// an over-budget summary.
    pub(super) async fn finish_text_summary(
        &mut self,
        completion: TextSummaryCompletion<'_>,
    ) -> Result<(), CompactionFailure> {
        let TextSummaryCompletion {
            id,
            step,
            trigger,
            budget,
            server,
            summarized,
            cancel,
        } = completion;
        let (prepared, owner, plan) = match summarized {
            Err(failure)
                if self.body_overflow
                    && provider_call::size_bound(&failure, self.failure_cause) =>
            {
                return self.keep_prior(trigger, &format!("no summary was made ({failure})"));
            }
            Err(failure)
                if should_activate(self.compiler_mode, trigger, &failure, self.failure_cause) =>
            {
                return self.deterministic_fallback_commit(FallbackCommitRequest {
                    id,
                    step,
                    trigger,
                    budget,
                    server,
                    prepared: None,
                    original_failure: &failure,
                    cancel,
                });
            }
            summarized => summarized?,
        };
        let (cleaned_summary, mut evidence) = self
            .parse_and_verify_evidence(owner.text(), &prepared)
            .await;
        if cancel.borrow().is_some() {
            return Err(failed("summary cancelled before publication"));
        }
        let (mut prepared, judged) = provider_call::judge_text_with_optional_evidence(
            prepared,
            &mut evidence,
            |cut, ev| self.judged_summary(trigger, cut, &cleaned_summary, ev, budget),
            |cut| self.try_step_down_prefix(cut),
        )?;
        let rebuilt = match judged {
            provider_call::Judged::Commit(rebuilt) => rebuilt,
            provider_call::Judged::Keep(why)
                if should_fallback_on_keep(self.compiler_mode, trigger, self.body_overflow) =>
            {
                let failure = CompactionFailure::NoProgress { reason: why };
                return self.deterministic_fallback_commit(FallbackCommitRequest {
                    id,
                    step,
                    trigger,
                    budget,
                    server,
                    prepared: Some(prepared),
                    original_failure: &failure,
                    cancel,
                });
            }
            provider_call::Judged::Keep(why) => return self.keep_prior(trigger, &why),
            provider_call::Judged::Unfit(failure)
                if matches!(failure, CompactionFailure::DidNotFit { .. })
                    && self.compiler_mode == ContextCompilerMode::Compiler
                    && trigger != CompactionTrigger::UserRequested =>
            {
                return self.deterministic_fallback_commit(FallbackCommitRequest {
                    id,
                    step,
                    trigger,
                    budget,
                    server,
                    prepared: Some(prepared),
                    original_failure: &failure,
                    cancel,
                });
            }
            provider_call::Judged::Unfit(failure) => return Err(failure),
        };
        prepared.selection.summary_plan = Some(plan);
        self.commit(CommitInput {
            id,
            step,
            prepared,
            summary: CommittedSummary::Text(&cleaned_summary),
            verified_evidence: evidence,
            trigger,
            rebuilt_estimate: rebuilt.map(|(estimate, _)| estimate),
            server,
        })?;
        Ok(())
    }

    /// Build a bounded deterministic checkpoint from durable history, verify
    /// pre-commit fit and shrink (returning `CompactionFailure::Unfittable`
    /// when the protected minimum alone overflows), and commit via the normal
    /// durable descriptor path so the turn continues seamlessly.
    pub(super) fn deterministic_fallback_commit(
        &mut self,
        request: FallbackCommitRequest<'_>,
    ) -> Result<(), CompactionFailure> {
        let FallbackCommitRequest {
            id,
            step,
            trigger,
            budget,
            server,
            prepared,
            original_failure,
            cancel,
        } = request;
        crate::diagnostics::report(format!(
            "session {}: compaction {id}: summary failed before deterministic fallback; trigger: {trigger:?}; error: {original_failure}",
            self.continuation.session
        ));
        if cancel.borrow().is_some() {
            return Err(failed(
                "deterministic fallback cancelled before publication",
            ));
        }
        let mut prepared = match prepared {
            Some(prepared) => prepared,
            None => self.prepare_for_deterministic_fallback(&id, budget)?,
        };
        // Fallback covers the entire cut. Rebuild all boundary facts before
        // removing the ledger so the fitted checkpoint matches durable replay.
        if prepared.selection.preserved_prefix_until.is_some() {
            prepared.preserved_plan = Default::default();
            prepared = self.try_step_down_prefix(prepared)?;
        }
        // Omit the redundant settled-tool ledger from `prefix` because the
        // deterministic checkpoint already carries decayed receipts and
        // `RetainedContext::load` omits it durably on replay too.
        prepared.drop_tool_ledger();
        let until = EventSeq::new(prepared.selection.from);
        let (checkpoint, rebuilt) = match self.fit_checkpoint(&prepared, until, trigger, budget) {
            Ok(fitted) => fitted,
            Err(failure)
                if cancel.borrow().is_none()
                    && should_recover_keep_prior(
                        trigger,
                        self.continuation.body_limit().is_some(),
                        &failure,
                    ) =>
            {
                let why = failure.detail().into_owned();
                return self.keep_prior(trigger, &why);
            }
            Err(failure) => return Err(failure),
        };
        prepared.selection.summary_plan = Some(retained::SummaryPlan::DeterministicFallback);
        if cancel.borrow().is_some() {
            return Err(failed(
                "deterministic fallback cancelled before publication",
            ));
        }
        crate::diagnostics::report(format!(
            "session {}: compaction {id}: path: deterministic-fallback; trigger: {trigger:?}; recovered from: {original_failure}",
            self.continuation.session
        ));
        self.commit(CommitInput {
            id,
            step,
            prepared,
            summary: CommittedSummary::Text(&checkpoint),
            verified_evidence: None,
            trigger,
            rebuilt_estimate: rebuilt.map(|(estimate, _)| estimate),
            server,
        })?;
        Ok(())
    }

    fn prepare_for_deterministic_fallback(
        &self,
        id: &CompactionId,
        budget: u64,
    ) -> Result<SummaryPreparation, CompactionFailure> {
        let history = self
            .summary_history(budget)
            .max(SUMMARY_INSTRUCTION.len() as u64 + 1024);
        match self
            .continuation
            .prepare_summary_within(&self.prompt, id, history)
        {
            Ok(prepared) => Ok(prepared),
            Err(error) => {
                let current_only = [CodexInputItem::Message(InputMessage {
                    role: MessageRole::User,
                    content: self.prompt.clone(),
                })];
                if let Ok(Some((min_estimate, min_reserve))) = self
                    .admission_diagnosis
                    .protected_minimum_estimate(&current_only, None, budget)
                {
                    if !super::admission::fits(min_estimate, min_reserve, budget) {
                        return Err(CompactionFailure::Unfittable {
                            reason: format!(
                                "the protected minimum context alone is {min_estimate} tokens (with {min_reserve}-token output reserve), exceeding the {budget}-token window; prior state is preserved — switch to a larger-context model, shorten current input or instructions, or start a fresh session"
                            ),
                        });
                    }
                }
                Err(error.into_failure())
            }
        }
    }

    fn build_checkpoint_within(
        &self,
        until: EventSeq,
        max_bytes: usize,
    ) -> Result<String, CompactionFailure> {
        self.continuation
            .read_projection(move |reader| {
                build_checkpoint(
                    reader.inbox,
                    &reader.continuation.artifacts,
                    &crate::continuation::ProductContinuationHost,
                    &reader.continuation.session,
                    &reader.continuation.input,
                    until,
                    max_bytes,
                )
                .map_err(FallbackBuildError::from)
            })
            .map_err(CompactionFailure::failed_source)
    }

    fn fit_checkpoint(
        &self,
        prepared: &SummaryPreparation,
        until: EventSeq,
        trigger: CompactionTrigger,
        budget: u64,
    ) -> Result<(String, Option<(u64, u32)>), CompactionFailure> {
        for max_bytes in [MAX_CHECKPOINT_BYTES, MAX_MINIMAL_CHECKPOINT_BYTES] {
            let checkpoint = self.build_checkpoint_within(until, max_bytes)?;
            let rebuilt_input = prepared.rebuilt_input(&checkpoint);
            let rebuilt = self.rebuilt_estimate(prepared, &checkpoint, None, trigger, budget)?;
            let fit = self.compacted_fit_pre_commit(prepared, rebuilt, budget);
            if let Err(unfit @ CompactionFailure::Unfittable { .. }) = fit {
                return Err(unfit);
            }
            let shrinks_removed = checkpoint.len() < prepared.removed_bytes;
            let unshrinking = self.unshrinking(trigger, prepared, &rebuilt_input, budget)?;
            match (fit, shrinks_removed, unshrinking) {
                (Ok(()), true, None) => return Ok((checkpoint, rebuilt)),
                _ if max_bytes > MAX_MINIMAL_CHECKPOINT_BYTES => continue,
                (Err(failure), _, _) => return Err(failure),
                (Ok(()), false, _) => {
                    return Err(CompactionFailure::NoProgress {
                        reason: format!(
                            "deterministic compaction checkpoint ({} bytes) does not shrink removed history ({} bytes); prior state is preserved",
                            checkpoint.len(),
                            prepared.removed_bytes
                        ),
                    });
                }
                (Ok(()), true, Some(why)) => {
                    return Err(CompactionFailure::NoProgress {
                        reason: format!(
                            "deterministic compaction checkpoint rejected ({why}); prior state is preserved"
                        ),
                    });
                }
            }
        }
        Err(CompactionFailure::DidNotFit {
            reason: "deterministic compaction checkpoint did not fit the context window; prior state is preserved".to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activation_gates_on_compiler_mode_automatic_trigger_and_recoverable_causes() {
        use Cause as C;
        use CompactionTrigger as T;
        use ContextCompilerMode as M;
        let f = failed("500");
        let empty = CompactionFailure::NoProgress { reason: "e".into() };
        let did_not_fit = CompactionFailure::DidNotFit { reason: "d".into() };
        let unfit = CompactionFailure::Unfittable { reason: "u".into() };
        let rep = CompactionFailure::Repeated { reason: "r".into() };
        let commit_err = CompactionFailure::commit_failed(std::io::Error::other("io"));
        let limit = C::UsageLimit { reset: None };
        for (m, t, err, c, ok) in [
            (
                M::Baseline,
                T::PolicyThreshold,
                &f,
                Some(C::Transient),
                false,
            ),
            (M::Compiler, T::UserRequested, &f, Some(C::Transient), false),
            (
                M::Compiler,
                T::PolicyThreshold,
                &f,
                Some(C::Transient),
                true,
            ),
            (M::Compiler, T::PolicyThreshold, &f, Some(C::Other), true),
            (M::Compiler, T::ContextOverflow, &empty, None, true),
            (
                M::Compiler,
                T::PolicyThreshold,
                &did_not_fit,
                Some(C::DidNotFit),
                true,
            ),
            (
                M::Compiler,
                T::PolicyThreshold,
                &f,
                Some(C::Authentication),
                false,
            ),
            (M::Compiler, T::PolicyThreshold, &f, Some(C::Quota), false),
            (M::Compiler, T::PolicyThreshold, &f, Some(limit), false),
            (
                M::Compiler,
                T::PolicyThreshold,
                &unfit,
                Some(C::Unfittable),
                false,
            ),
            (M::Compiler, T::PolicyThreshold, &rep, None, false),
            (M::Compiler, T::PolicyThreshold, &commit_err, None, false),
        ] {
            assert_eq!(should_activate(m, t, err, c), ok);
        }
    }

    #[test]
    fn keep_fallback_and_keep_prior_recovery_gates() {
        use CompactionTrigger as T;
        use ContextCompilerMode as M;
        for (m, t, body_ovf, ok) in [
            (M::Compiler, T::PolicyThreshold, false, true),
            (M::Compiler, T::StructuralBound, false, true),
            (M::Compiler, T::ContextOverflow, false, true),
            (M::Compiler, T::EmergencyHeadroom, false, true),
            (M::Compiler, T::UserRequested, false, false),
            (M::Baseline, T::PolicyThreshold, false, false),
            (M::Compiler, T::ContextOverflow, true, false),
        ] {
            assert_eq!(should_fallback_on_keep(m, t, body_ovf), ok);
        }
        let no_prog = CompactionFailure::NoProgress { reason: "n".into() };
        let did_not_fit = CompactionFailure::DidNotFit { reason: "d".into() };
        let unfit = CompactionFailure::Unfittable { reason: "u".into() };
        for (t, has_limit, err, ok) in [
            (T::ContextOverflow, true, &no_prog, true),
            (T::ContextOverflow, true, &did_not_fit, true),
            (T::ContextOverflow, true, &unfit, false),
            (T::ContextOverflow, false, &no_prog, false),
            (T::PolicyThreshold, true, &no_prog, false),
        ] {
            assert_eq!(should_recover_keep_prior(t, has_limit, err), ok);
        }
    }
}
