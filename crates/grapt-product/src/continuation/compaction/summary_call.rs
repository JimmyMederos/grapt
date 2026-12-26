//! One text summary: a single call that must return text.
use super::*;
use crate::continuation::summary_owner::{Rejection, SummaryOwner};

/// What the no-progress reason of a refused summary starts with: the
/// execution's stop names it, and the Session's notice is keyed on it.
pub(crate) const REFUSED_SUMMARY: &str = "the summary was refused";

/// Whether a summary call's answer can be committed: text within the size
/// bound. A tool call in the reply was refused before any effect and is
/// ignored, so the text it left stands; an answer cut at the bound, or one
/// with no text, is refused with nothing committed.
pub(super) fn usable(rejection: Option<Rejection>, text: &str) -> Result<(), CompactionFailure> {
    let why = match rejection {
        Some(Rejection::TextBound | Rejection::TooManyItems) => "it exceeded its size bound",
        Some(Rejection::ToolEffect) | None if text.trim().is_empty() => "it was empty",
        Some(Rejection::ToolEffect) | None => return Ok(()),
    };
    Err(CompactionFailure::NoProgress {
        reason: format!("{REFUSED_SUMMARY}: {why}; nothing was committed"),
    })
}

/// Whether a summary attempt finished cleanly enough to judge its text.
///
/// Any cancellation (including a silent `NoProgress` stall) or provider/stream
/// failure means the call did not answer, even if an earlier fragment recorded
/// an owner rejection (such as a refused tool call).
pub(super) fn summary_answered(
    rejection: Option<Rejection>,
    report: &grapt_runtime::supervisor::AttemptReport,
) -> bool {
    if report.cancelled_by.is_some() || matches!(report.outcome, StepOutcome::Failed { .. }) {
        return false;
    }
    rejection.is_some()
        || matches!(
            report.outcome,
            StepOutcome::Ended {
                finish: grapt_provider::FinishReason::Stop
            }
        )
}

/// Why a summary response that did not finish is a retryable shape failure.
///
/// The transport detail is the richer source; a watchdog stall leaves it absent
/// and its class travels in the reason alone. A response that simply did not
/// finish (truncated, stopped for tool calls, or no stated completion) is a
/// response-shape failure, not a permanent one: the next input can try again,
/// so it must not pause automatic compaction as `Other`. An owner rejection is
/// a different fact — the call was refused before an effect — and keeps
/// `Other`.
pub(super) fn unfinished_cause(report: &grapt_runtime::supervisor::AttemptReport) -> Cause {
    match report.provider_failure.as_ref() {
        Some(detail) => Cause::of(Some(detail)),
        None => match &report.outcome {
            StepOutcome::Failed { failure } => Cause::of_reason(failure.reason()),
            StepOutcome::Ended { .. } => Cause::Transient,
            StepOutcome::OwnerRejected { .. } => Cause::Other,
        },
    }
}

pub(super) struct SummaryFailure {
    pub(super) failure: CompactionFailure,
    pub(super) truncated: bool,
}

impl From<CompactionFailure> for SummaryFailure {
    fn from(failure: CompactionFailure) -> Self {
        Self {
            failure,
            truncated: false,
        }
    }
}

impl ProductCompactor {
    /// The owner of one summary call. While the provider works on it, clients
    /// see throttled `session.progress` frames, as they do in a coding Step.
    pub(super) fn summary_owner(
        &self,
        id: &CompactionId,
        step: grapt_types::StepNumber,
        model: &grapt_types::ModelRef,
    ) -> SummaryOwner {
        let (ids, clock, hub) = (self.ids.clone(), self.clock.clone(), self.hub.clone());
        let session = self.continuation.session.clone();
        if grapt_types::request_cache::ContextCompilerMode::from_env()
            == grapt_types::request_cache::ContextCompilerMode::Compiler
        {
            crate::diagnostics::report(
                "context compiler mode requested (baseline active)".to_owned(),
            );
        }
        let mut last = None;
        SummaryOwner::new(
            self.continuation.gateway.as_ref().clone(),
            self.continuation.artifacts.clone(),
            session.clone(),
            self.ids.clone(),
            self.clock.clone(),
            id.clone(),
            step,
        )
        .with_target(model.provider().clone(), model.model().clone())
        .with_liveness(Box::new(move || {
            crate::session_status::progress_pulse(&hub, (&*ids, &*clock), &session, &mut last);
        }))
    }

    /// The one summary call. A tool call in the reply is refused before any
    /// effect and ignored: only the text counts, and an empty text fails the
    /// compaction visibly with nothing committed.
    pub(super) async fn run_summary(
        &mut self,
        context: &CompactionContext,
        id: &CompactionId,
        planned: PlannedAttempt,
    ) -> Result<SummaryOwner, SummaryFailure> {
        let owner = self.summary_owner(id, context.step, planned.request.model());
        let (owner, report) = match Box::pin(self.call.run(context.clone(), planned, owner)).await {
            Ok(ran) => ran,
            Err(error) => {
                self.failure_cause = Cause::of_refusal(&error);
                return Err(CompactionFailure::failed_source(error).into());
            }
        };
        // Whatever it sent first, a call held to a deadline never answered.
        if report.held_too_long() {
            self.failure_cause = Some(unfinished_cause(&report));
            return Err(failed(provider_call::HELD_TOO_LONG).into());
        }
        if !summary_answered(owner.rejection(), &report) {
            // The transport detail is the richer source; a watchdog stall
            // leaves it absent and its class travels in the reason alone. A
            // response that simply did not finish is a response-shape
            // failure, not a permanent one: the next input can try again.
            let cause = unfinished_cause(&report);
            self.failure_cause = Some(cause);
            return Err(SummaryFailure {
                failure: failed(format!(
                    "summary provider operation failed: {:?}; {}",
                    report.outcome,
                    cause.message()
                )),
                truncated: matches!(
                    report.outcome,
                    StepOutcome::Ended {
                        finish: grapt_provider::FinishReason::Length
                    }
                ),
            });
        }
        usable(owner.rejection(), owner.text())?;
        Ok(owner)
    }
}

/// Under admission pressure (not a user-requested `/compact` on a small
/// conversation), a warm summary that returned valid text without shrinking
/// retained context falls through to a cold, tool-free summary while retries
/// remain, even if the warm turn also emitted a refused tool call.
pub(super) fn warm_no_progress_retries_cold(
    can_retry: bool,
    plan: retained::SummaryPlan,
    trigger: CompactionTrigger,
) -> bool {
    can_retry && plan == retained::SummaryPlan::Warm && trigger != CompactionTrigger::UserRequested
}

/// Under hard context/structural overflow where a turn cannot proceed without
/// compacting, an unusable warm summary (`NoProgress`, e.g. empty or tool-call
/// only) falls back once to a cold, tool-free summary. Proactive policy
/// thresholds and manual `/compact` keep their single-call refusal contract.
pub(super) fn warm_unusable_retries_cold(
    can_retry: bool,
    plan: retained::SummaryPlan,
    trigger: CompactionTrigger,
) -> bool {
    can_retry
        && plan == retained::SummaryPlan::Warm
        && matches!(
            trigger,
            CompactionTrigger::ContextOverflow
                | CompactionTrigger::EmergencyHeadroom
                | CompactionTrigger::StructuralBound
        )
}

pub(super) struct AttemptContext {
    pub(super) removed_bytes: usize,
    pub(super) can_retry: bool,
    pub(super) plan: retained::SummaryPlan,
    pub(super) trigger: CompactionTrigger,
    pub(super) failure_cause: Option<Cause>,
    pub(super) is_anthropic: bool,
}

pub(super) enum AttemptDecision<T> {
    Accept(T),
    RetryCold(String),
    ShrinkContext,
    Fail(CompactionFailure),
}

pub(super) fn classify_attempt<T>(
    attempt: Result<T, SummaryFailure>,
    text_len: impl FnOnce(&T) -> usize,
    ctx: AttemptContext,
) -> AttemptDecision<T> {
    let warm = ctx.plan == retained::SummaryPlan::Warm;
    match attempt {
        Ok(owner) if text_len(&owner) < ctx.removed_bytes => AttemptDecision::Accept(owner),
        Ok(_) => {
            let reason = "summary does not reduce retained context";
            if !warm_no_progress_retries_cold(ctx.can_retry, ctx.plan, ctx.trigger) {
                return AttemptDecision::Fail(CompactionFailure::NoProgress {
                    reason: reason.to_owned(),
                });
            }
            AttemptDecision::RetryCold(format!("made no progress ({reason})"))
        }
        Err(rejected)
            if warm_unusable_retries_cold(ctx.can_retry, ctx.plan, ctx.trigger)
                && matches!(rejected.failure, CompactionFailure::NoProgress { .. }) =>
        {
            AttemptDecision::RetryCold(format!("made no progress ({})", rejected.failure))
        }
        Err(rejected)
            if ctx.can_retry
                && ctx.failure_cause == Some(Cause::Context)
                && matches!(
                    rejected.failure,
                    CompactionFailure::Failed(_) | CompactionFailure::SourceFailed(_)
                ) =>
        {
            AttemptDecision::ShrinkContext
        }
        Err(rejected) if ctx.can_retry && rejected.truncated && warm && ctx.is_anthropic => {
            AttemptDecision::RetryCold("exhausted its output budget".to_owned())
        }
        Err(rejected) => AttemptDecision::Fail(rejected.failure),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reason(result: Result<(), CompactionFailure>) -> Option<String> {
        match result {
            Err(CompactionFailure::NoProgress { reason }) => Some(reason),
            _ => None,
        }
    }

    /// Text stands; an empty answer, and one cut at the size bound, are refused
    /// by name with nothing committed; a tool call is ignored and leaves the
    /// text it did not replace.
    #[test]
    fn only_text_within_the_bound_is_usable() {
        assert!(usable(None, "## Objective\n- continue").is_ok());
        assert!(usable(Some(Rejection::ToolEffect), "the text beside a call").is_ok());
        for empty in ["", "  \n\t "] {
            for rejection in [None, Some(Rejection::ToolEffect)] {
                let reason = reason(usable(rejection, empty)).unwrap_or_default();
                assert!(reason.starts_with(REFUSED_SUMMARY) && reason.contains("empty"));
            }
        }
        for rejection in [Rejection::TextBound, Rejection::TooManyItems] {
            let reason = reason(usable(Some(rejection), "a summary cut at the bound"));
            assert!(
                reason
                    .is_some_and(|reason| reason.starts_with(REFUSED_SUMMARY)
                        && reason.contains("size bound")),
                "a truncated summary was usable"
            );
        }
    }

    #[test]
    fn warm_no_progress_error_triggers_cold_fallback_without_looping() -> Result<(), String> {
        let mk_ctx = |plan, trigger| AttemptContext {
            removed_bytes: 512,
            can_retry: true,
            plan,
            trigger,
            failure_cause: None,
            is_anthropic: false,
        };
        for trigger in [
            CompactionTrigger::ContextOverflow,
            CompactionTrigger::EmergencyHeadroom,
            CompactionTrigger::StructuralBound,
        ] {
            for (rej, text) in [
                (Some(Rejection::ToolEffect), ""),
                (None, "  "),
                (Some(Rejection::TextBound), "cut"),
            ] {
                let err: SummaryFailure = usable(rej, text).err().ok_or("NoProgress")?.into();
                assert!(!err.truncated);
                assert!(matches!(
                    classify_attempt::<String>(
                        Err(err),
                        String::len,
                        mk_ctx(retained::SummaryPlan::Warm, trigger)
                    ),
                    AttemptDecision::RetryCold(_)
                ));
            }
            assert!(matches!(
                classify_attempt(
                    Ok("## Objective".to_owned()),
                    String::len,
                    mk_ctx(retained::SummaryPlan::ColdWarmOverBudget, trigger)
                ),
                AttemptDecision::Accept(_)
            ));
            let cold_err: SummaryFailure = usable(None, "").err().ok_or("NoProgress")?.into();
            assert!(matches!(
                classify_attempt::<String>(
                    Err(cold_err),
                    String::len,
                    mk_ctx(retained::SummaryPlan::ColdWarmOverBudget, trigger)
                ),
                AttemptDecision::Fail(CompactionFailure::NoProgress { .. })
            ));
        }
        for trigger in [
            CompactionTrigger::PolicyThreshold,
            CompactionTrigger::UserRequested,
        ] {
            let err: SummaryFailure = usable(None, "").err().ok_or("NoProgress")?.into();
            assert!(matches!(
                classify_attempt::<String>(
                    Err(err),
                    String::len,
                    mk_ctx(retained::SummaryPlan::Warm, trigger)
                ),
                AttemptDecision::Fail(CompactionFailure::NoProgress { .. })
            ));
        }
        Ok(())
    }

    #[test]
    fn stalled_or_failed_summary_after_rejection_is_not_answered() -> Result<(), String> {
        use grapt_provider::{AttemptFailure, FinishReason as F};
        use grapt_runtime::supervisor::{AttemptCancelCause as C, AttemptReport, Diagnostics};
        use grapt_types::{
            AttemptTerminalReason as R, InterruptionSource, PhysicalAttemptId,
            ProviderFailureClass as P,
        };
        let attempt = PhysicalAttemptId::new("att_summary_answered_test").ok_or("attempt id")?;
        let mk = |outcome, cancelled_by| AttemptReport {
            attempt: attempt.clone(),
            outcome,
            diagnostics: Diagnostics::default(),
            provider_failure: None,
            cancelled_by,
        };
        let fail = |class| StepOutcome::Failed {
            failure: AttemptFailure::new(R::ProviderFailure { class }, "fixture"),
        };
        for (rej, outcome, cancelled_by, expected) in [
            (
                Some(Rejection::ToolEffect),
                fail(P::NoProgressTimeout),
                Some(C::NoProgress),
                false,
            ),
            (None, fail(P::NoProgressTimeout), Some(C::NoProgress), false),
            (
                Some(Rejection::ToolEffect),
                StepOutcome::Ended {
                    finish: F::ToolCalls,
                },
                Some(C::Interrupted {
                    by: InterruptionSource::User,
                }),
                false,
            ),
            (Some(Rejection::ToolEffect), fail(P::Transport), None, false),
            (
                Some(Rejection::ToolEffect),
                StepOutcome::Ended {
                    finish: F::ToolCalls,
                },
                None,
                true,
            ),
            (
                None,
                StepOutcome::Ended {
                    finish: F::ToolCalls,
                },
                None,
                false,
            ),
            (None, StepOutcome::Ended { finish: F::Stop }, None, true),
        ] {
            assert_eq!(summary_answered(rej, &mk(outcome, cancelled_by)), expected);
        }
        Ok(())
    }
}
