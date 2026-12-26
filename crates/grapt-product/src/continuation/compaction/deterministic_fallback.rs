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
    if matches!(cause, Some(Cause::Authentication | Cause::Quota)) {
        return false;
    }
    !matches!(
        failure,
        CompactionFailure::Repeated { .. }
            | CompactionFailure::CommitFailed(_)
            | CompactionFailure::SettlementFailed { .. }
            | CompactionFailure::Unfittable { .. }
    )
}

pub(super) struct FallbackCommitRequest<'a> {
    pub(super) id: CompactionId,
    pub(super) step: grapt_types::StepNumber,
    pub(super) trigger: CompactionTrigger,
    pub(super) budget: u64,
    pub(super) server: Option<retained::ServerOutcome>,
    pub(super) prepared: Option<SummaryPreparation>,
    pub(super) original_failure: &'a CompactionFailure,
}

impl ProductCompactor {
    /// Judge a text summary attempt, invoking the deterministic fallback
    /// checkpoint in `ContextCompilerMode::Compiler` when automatic
    /// summarization fails or produces an over-budget summary.
    pub(super) async fn finish_text_summary(
        &mut self,
        id: CompactionId,
        step: grapt_types::StepNumber,
        trigger: CompactionTrigger,
        budget: u64,
        server: Option<retained::ServerOutcome>,
        summarized: Result<
            (
                SummaryPreparation,
                super::summary_owner::SummaryOwner,
                retained::SummaryPlan,
            ),
            CompactionFailure,
        >,
        cancel: tokio::sync::watch::Receiver<Option<InterruptionSource>>,
    ) -> Result<(), CompactionFailure> {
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
                });
            }
            summarized => summarized?,
        };
        let parsed = evidence_rehydration::parse_nominations(owner.text());
        let mut evidence = if parsed.nominations.is_empty() {
            None
        } else {
            self.verify_evidence(
                parsed.nominations,
                prepared.rebuilt_input(&parsed.cleaned_summary),
            )
            .await
        };
        if cancel.borrow().is_some() {
            return Err(failed("summary cancelled before publication"));
        }
        let rebuilt = match self.judge_text_with_optional_evidence(
            trigger,
            &prepared,
            &parsed.cleaned_summary,
            &mut evidence,
            budget,
        )? {
            provider_call::Judged::Commit(rebuilt) => rebuilt,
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
                });
            }
            provider_call::Judged::Unfit(failure) => return Err(failure),
        };
        let mut prepared = prepared;
        prepared.selection.summary_plan = Some(plan);
        self.commit(CommitInput {
            id,
            step,
            prepared,
            summary: CommittedSummary::Text(&parsed.cleaned_summary),
            verified_evidence: evidence,
            trigger,
            rebuilt_estimate: rebuilt.map(|(estimate, _)| estimate),
            server,
        })?;
        Ok(())
    }

    /// Build a bounded deterministic checkpoint from durable history, verify
    /// pre-commit fit (returning `CompactionFailure::Unfittable` when the
    /// protected minimum alone overflows), and commit via the normal durable
    /// descriptor path so the turn continues seamlessly.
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
        } = request;
        let mut prepared = match prepared {
            Some(prepared) => prepared,
            None => self.prepare_for_deterministic_fallback(&id, budget)?,
        };
        let until = EventSeq::new(prepared.selection.from);
        let (checkpoint, rebuilt) = self.fit_checkpoint(&prepared, until, trigger, budget)?;
        prepared.selection.summary_plan = Some(retained::SummaryPlan::DeterministicFallback);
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
            let body_refused = self
                .refused_body(&rebuilt_input, Some(prepared.selection.from))?
                .is_some();
            let rebuilt = self.rebuilt_estimate(prepared, &checkpoint, trigger, budget)?;
            match self.compacted_fit_pre_commit(prepared, rebuilt, budget) {
                Ok(()) if !body_refused => return Ok((checkpoint, rebuilt)),
                Err(unfit @ CompactionFailure::Unfittable { .. }) => return Err(unfit),
                Ok(()) | Err(CompactionFailure::DidNotFit { .. })
                    if max_bytes > MAX_MINIMAL_CHECKPOINT_BYTES =>
                {
                    continue;
                }
                Ok(()) => {
                    return Err(CompactionFailure::DidNotFit {
                        reason: "deterministic compaction checkpoint exceeds the refused provider body limit; prior state is preserved".to_owned(),
                    });
                }
                Err(failure) => return Err(failure),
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
        let unfit = CompactionFailure::Unfittable { reason: "u".into() };
        let rep = CompactionFailure::Repeated { reason: "r".into() };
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
            (M::Compiler, T::ContextOverflow, &empty, None, true),
            (
                M::Compiler,
                T::PolicyThreshold,
                &f,
                Some(C::Authentication),
                false,
            ),
            (M::Compiler, T::PolicyThreshold, &f, Some(C::Quota), false),
            (
                M::Compiler,
                T::PolicyThreshold,
                &unfit,
                Some(C::Unfittable),
                false,
            ),
            (M::Compiler, T::PolicyThreshold, &rep, None, false),
        ] {
            assert_eq!(should_activate(m, t, err, c), ok);
        }
    }
}
