//! In-turn deterministic compaction fallback when model summarization fails
//! under `ContextCompilerMode::Compiler`.

use grapt_engine::continuation::deterministic_fallback::{
    build_checkpoint, CheckpointOptions, DeterministicFallbackError, MAX_CHECKPOINT_BYTES,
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

/// Captured before a provider compaction can replace the admission snapshot.
/// Without proof of either fit or overflow a policy trigger cannot authorize
/// discarding history or bypassing the admission ceiling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Recovery {
    Disabled,
    Defer,
    Checkpoint,
}

impl Recovery {
    pub(super) fn for_request(
        mode: ContextCompilerMode,
        trigger: CompactionTrigger,
        fits: Option<bool>,
    ) -> Self {
        if mode == ContextCompilerMode::Baseline {
            return Self::Disabled;
        }
        match trigger {
            CompactionTrigger::UserRequested => Self::Disabled,
            CompactionTrigger::ContextOverflow
            | CompactionTrigger::StructuralBound
            | CompactionTrigger::EmergencyHeadroom => Self::Checkpoint,
            CompactionTrigger::PolicyThreshold => match fits {
                Some(true) => Self::Defer,
                Some(false) => Self::Checkpoint,
                None => Self::Disabled,
            },
        }
    }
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
    pub(super) recovery: Recovery,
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
        summary_call::SummaryFailure,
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

impl ProductCompactor {
    /// A terminal server or commit error is never a text summary refusal.
    pub(super) async fn try_server_compaction(
        &mut self,
        context: &CompactionContext,
        id: &CompactionId,
        budget: u64,
    ) -> Result<provider_call::ServerAttempt, CompactionFailure> {
        if self.call.calls_used() >= plans::MAX_OVERFLOW_TRIES
            || !(self.server_side
                && matches!(
                    self.targets.protocol_family(),
                    ProtocolFamily::OpenAiResponses | ProtocolFamily::ChatGptCodex
                ))
        {
            return Ok(provider_call::ServerAttempt::Skipped);
        }
        self.server_compaction(context, id, budget).await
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
            recovery,
            id,
            step,
            trigger,
            budget,
            server,
            summarized,
            cancel,
        } = completion;
        let (prepared, owner, plan) = match summarized {
            Ok(answer) => answer,
            Err(error) if recovery != Recovery::Disabled && error.should_activate() => {
                return self.recover_summary(
                    recovery,
                    FallbackCommitRequest {
                        id,
                        step,
                        trigger,
                        budget,
                        server,
                        prepared: None,
                        original_failure: &error.failure,
                        cancel,
                    },
                );
            }
            Err(error)
                if self.body_overflow
                    && provider_call::size_bound(&error.failure, self.failure_cause) =>
            {
                return self
                    .keep_prior(trigger, &format!("no summary was made ({})", error.failure));
            }
            Err(error) => return Err(error.failure),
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
        let failure = match judged {
            provider_call::Judged::Commit(rebuilt) => {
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
                return Ok(());
            }
            provider_call::Judged::Keep(why) if recovery != Recovery::Disabled => {
                CompactionFailure::NoProgress { reason: why }
            }
            provider_call::Judged::Keep(why) => return self.keep_prior(trigger, &why),
            provider_call::Judged::Unfit(failure @ CompactionFailure::DidNotFit { .. })
                if recovery != Recovery::Disabled =>
            {
                failure
            }
            provider_call::Judged::Unfit(failure) => return Err(failure),
        };
        self.recover_summary(
            recovery,
            FallbackCommitRequest {
                id,
                step,
                trigger,
                budget,
                server,
                prepared: Some(prepared),
                original_failure: &failure,
                cancel,
            },
        )
    }

    fn recover_summary(
        &mut self,
        recovery: Recovery,
        request: FallbackCommitRequest<'_>,
    ) -> Result<(), CompactionFailure> {
        if recovery == Recovery::Defer {
            if request.cancel.borrow().is_some() {
                return Err(failed("summary cancelled before deferral"));
            }
            crate::diagnostics::report(format!(
                "session {}: proactive compaction deferred, keeping prior context: {}",
                self.continuation.session, request.original_failure
            ));
            self.admission_diagnosis.defer_policy(request.step);
            self.kept_prior = true;
            return Ok(());
        }
        self.deterministic_fallback_commit(request)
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
        use super::summarization::{NoProgress, PreparationError};
        // The local cut need not fit a provider quote. Retry only a missing
        // prefix at the structural read cap, never a failed history read.
        let prepared = self
            .continuation
            .prepare_summary_within(&self.prompt, id, history);
        let prepared = match prepared {
            Err(PreparationError::NoProgress(NoProgress::NoPrefix)) => {
                self.continuation.prepare_summary_within(
                    &self.prompt,
                    id,
                    grapt_engine::continuation::rows::MAX_CONTEXT_BYTES as u64,
                )
            }
            other => other,
        };
        match prepared {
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
                    CheckpointOptions {
                        max_bytes,
                        tools: reader.continuation.history_tools(),
                    },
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
    fn pressure_requires_actual_admission_evidence() {
        use CompactionTrigger as T;
        use ContextCompilerMode as M;
        use Recovery as R;
        for (trigger, fits, expected) in [
            (T::PolicyThreshold, None, R::Disabled),
            (T::PolicyThreshold, Some(true), R::Defer),
            (T::PolicyThreshold, Some(false), R::Checkpoint),
            (T::UserRequested, Some(false), R::Disabled),
            (T::StructuralBound, None, R::Checkpoint),
            (T::EmergencyHeadroom, Some(true), R::Checkpoint),
            (T::ContextOverflow, Some(true), R::Checkpoint),
        ] {
            assert_eq!(R::for_request(M::Compiler, trigger, fits), expected);
            assert_eq!(R::for_request(M::Baseline, trigger, fits), R::Disabled);
        }
    }

    #[test]
    fn keep_prior_recovery_gates() {
        use CompactionTrigger as T;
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
