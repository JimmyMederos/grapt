//! One text summary: a single call that must return text.
use super::*;
use crate::continuation::summary_owner::{Rejection, SummaryOwner};
use std::time::Duration;

pub(super) const HELD_TOO_LONG: &str = "the provider held the compaction open past its time limit";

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
    if report.cancelled_by.is_some() {
        return false;
    }
    match report.outcome {
        StepOutcome::Ended { finish } => {
            rejection.is_some() || finish == grapt_provider::FinishReason::Stop
        }
        // A drain cutoff can leave plausible but incomplete text before a tool call.
        StepOutcome::Failed { .. } | StepOutcome::OwnerRejected { .. } => false,
    }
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

/// Only an observed provider response can authorize recovery. In particular,
/// Cause::Transient also covers interruptions, adapter saturation and 400s.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Origin {
    Terminal,
    Transient(Option<Duration>),
    Unusable,
    Overflow,
}

impl Origin {
    pub(super) fn from_report(report: &grapt_runtime::AttemptReport, drain_cutoff: bool) -> Self {
        use grapt_runtime::supervisor::AttemptCancelCause;
        use grapt_types::{AttemptTerminalReason as Reason, ProviderFailureClass as Class};
        if matches!(
            report.cancelled_by,
            Some(AttemptCancelCause::Interrupted { .. })
        ) {
            return Self::Terminal;
        }
        let class = match &report.outcome {
            StepOutcome::Ended { .. } => return Self::Unusable,
            StepOutcome::OwnerRejected { .. } if drain_cutoff => return Self::Unusable,
            StepOutcome::OwnerRejected { .. } => return Self::Terminal,
            StepOutcome::Failed { failure } => match failure.reason() {
                Reason::ProviderFailure { class } => *class,
                Reason::ContextFailure {
                    failure: grapt_types::ContextFailure::Overflow,
                } => return Self::Overflow,
                Reason::ContextFailure { .. }
                | Reason::AuthorityRefused { .. }
                | Reason::Interrupted { .. }
                | Reason::DurabilityFailure
                | Reason::ProcessLoss { .. }
                | Reason::ProviderEnded { .. } => return Self::Terminal,
            },
        };
        if let Some(detail) = &report.provider_failure {
            if detail.class.to_terminal() != class
                || matches!(
                    detail.classification,
                    Some(
                        grapt_provider::FailureClassification::LocalPreparation
                            | grapt_provider::FailureClassification::UsageLimit { .. }
                            | grapt_provider::FailureClassification::CredentialRefreshed
                    )
                )
            {
                return Self::Terminal;
            }
            if detail.classification == Some(grapt_provider::FailureClassification::ContextOverflow)
                && class == Class::InvalidRequest
            {
                return Self::Overflow;
            }
        }
        match class {
            Class::RateLimit
            | Class::ProviderInternal
            | Class::Transport
            | Class::NoProgressTimeout => {
                if report.held_too_long() {
                    Self::Unusable
                } else {
                    Self::Transient(
                        report
                            .provider_failure
                            .as_ref()
                            .and_then(|detail| detail.class.retry_after()),
                    )
                }
            }
            Class::InvalidRequest | Class::InvalidProviderOutput | Class::ContentPolicy => {
                Self::Unusable
            }
            Class::Authentication
            | Class::Quota
            | Class::LocalRefusal
            | Class::NoRoute
            | Class::UnknownProvider => Self::Terminal,
        }
    }
}

const MAX_RETRY_DELAY: Duration = Duration::from_secs(2);

/// A shorter local sleep cannot bypass the adapter's shared cooldown.
/// Skip the retry if the provider requires a longer wait.
pub(super) fn retry_delay(millis: u64, minimum: Option<Duration>) -> Option<Duration> {
    let delay = Duration::from_millis(millis).max(minimum.unwrap_or_default());
    (delay <= MAX_RETRY_DELAY).then_some(delay)
}

pub(super) async fn backoff(
    mut signal: tokio::sync::watch::Receiver<Option<InterruptionSource>>,
    delay: Duration,
) -> Result<(), CompactionFailure> {
    tokio::select! {
        biased;
        _ = signal.wait_for(Option::is_some) => Err(failed("summary cancelled during retry backoff")),
        () = tokio::time::sleep(delay) => Ok(()),
    }
}

pub(super) struct SummaryFailure {
    pub(super) failure: CompactionFailure,
    pub(super) truncated: bool,
    pub(super) origin: Origin,
}

impl From<CompactionFailure> for SummaryFailure {
    fn from(failure: CompactionFailure) -> Self {
        Self {
            failure,
            truncated: false,
            origin: Origin::Terminal,
        }
    }
}

impl SummaryFailure {
    pub(super) fn overflow(reason: String) -> Self {
        Self {
            failure: CompactionFailure::NoProgress { reason },
            truncated: false,
            origin: Origin::Overflow,
        }
    }

    pub(super) fn preparation(error: super::summarization::PreparationError) -> Self {
        use super::summarization::{NoProgress, PreparationError};
        match error {
            PreparationError::NoProgress(NoProgress::NoPrefix) => Self::overflow(error.to_string()),
            _ => error.into_failure().into(),
        }
    }

    pub(super) fn unusable(failure: CompactionFailure) -> Self {
        Self {
            failure,
            origin: Origin::Unusable,
            truncated: false,
        }
    }

    pub(super) fn should_activate(&self) -> bool {
        self.origin != Origin::Terminal
            && matches!(
                self.failure,
                CompactionFailure::Failed(_) | CompactionFailure::NoProgress { .. }
            )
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
        if self.compiler_mode == grapt_types::request_cache::ContextCompilerMode::Compiler {
            crate::diagnostics::report("context compiler mode active".to_owned());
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
        if !summary_answered(owner.rejection(), &report) {
            // The transport detail is the richer source; a watchdog stall
            // leaves it absent and its class travels in the reason alone. A
            // response that simply did not finish is a response-shape
            // failure, not a permanent one: the next input can try again.
            let cause = unfinished_cause(&report);
            self.failure_cause = Some(cause);
            return Err(SummaryFailure {
                origin: Origin::from_report(&report, owner.drain_bound_exceeded()),
                failure: if report.held_too_long() {
                    failed(HELD_TOO_LONG)
                } else {
                    failed(format!(
                        "summary provider operation failed: {:?}; {}",
                        report.outcome,
                        cause.message()
                    ))
                },
                truncated: matches!(
                    report.outcome,
                    StepOutcome::Ended {
                        finish: grapt_provider::FinishReason::Length
                    }
                ),
            });
        }
        usable(owner.rejection(), owner.text()).map_err(SummaryFailure::unusable)?;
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
    pub(super) is_anthropic: bool,
}

pub(super) enum AttemptDecision<T> {
    Accept(T),
    RetryCold(String),
    ShrinkContext,
    Fail(SummaryFailure),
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
                return AttemptDecision::Fail(SummaryFailure::unusable(
                    CompactionFailure::NoProgress {
                        reason: reason.to_owned(),
                    },
                ));
            }
            AttemptDecision::RetryCold(format!("made no progress ({reason})"))
        }
        Err(rejected)
            if rejected.origin == Origin::Unusable
                && warm_unusable_retries_cold(ctx.can_retry, ctx.plan, ctx.trigger)
                && matches!(rejected.failure, CompactionFailure::NoProgress { .. }) =>
        {
            AttemptDecision::RetryCold(format!("made no progress ({})", rejected.failure))
        }
        Err(rejected)
            if ctx.can_retry
                && rejected.origin == Origin::Overflow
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
        Err(rejected) => AttemptDecision::Fail(rejected),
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
                let err: SummaryFailure =
                    SummaryFailure::unusable(usable(rej, text).err().ok_or("NoProgress")?);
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
            let cold_err: SummaryFailure =
                SummaryFailure::unusable(usable(None, "").err().ok_or("NoProgress")?);
            assert!(matches!(
                classify_attempt::<String>(
                    Err(cold_err),
                    String::len,
                    mk_ctx(retained::SummaryPlan::ColdWarmOverBudget, trigger)
                ),
                AttemptDecision::Fail(SummaryFailure {
                    failure: CompactionFailure::NoProgress { .. },
                    ..
                })
            ));
        }
        for trigger in [
            CompactionTrigger::PolicyThreshold,
            CompactionTrigger::UserRequested,
        ] {
            let err: SummaryFailure =
                SummaryFailure::unusable(usable(None, "").err().ok_or("NoProgress")?);
            assert!(matches!(
                classify_attempt::<String>(
                    Err(err),
                    String::len,
                    mk_ctx(retained::SummaryPlan::Warm, trigger)
                ),
                AttemptDecision::Fail(SummaryFailure {
                    failure: CompactionFailure::NoProgress { .. },
                    ..
                })
            ));
        }
        Ok(())
    }

    fn assert_recovery_origins(
        mk: impl Fn(StepOutcome) -> grapt_runtime::AttemptReport,
        fail: impl Fn(grapt_types::ProviderFailureClass) -> StepOutcome,
    ) {
        use grapt_provider::AttemptFailure;
        use grapt_types::{AttemptTerminalReason as R, ProviderFailureClass as P};
        for class in [
            P::Authentication,
            P::Quota,
            P::LocalRefusal,
            P::UnknownProvider,
            P::NoRoute,
        ] {
            assert_eq!(
                Origin::from_report(&mk(fail(class)), false),
                Origin::Terminal
            );
        }
        for reason in [
            R::DurabilityFailure,
            R::AuthorityRefused {
                principal: grapt_types::AuthorityPrincipal::System,
            },
        ] {
            let report = mk(StepOutcome::Failed {
                failure: AttemptFailure::new(reason, "fixture"),
            });
            assert_eq!(Origin::from_report(&report, false), Origin::Terminal);
        }
        for class in [
            P::NoProgressTimeout,
            P::Transport,
            P::ProviderInternal,
            P::RateLimit,
        ] {
            assert_eq!(
                Origin::from_report(&mk(fail(class)), false),
                Origin::Transient(None)
            );
        }
        let mut limit = mk(fail(P::RateLimit));
        limit.provider_failure = Some(grapt_runtime::supervisor::ProviderFailureDetail {
            class: grapt_provider::ProviderFailureClass::RateLimit { retry_after: None },
            classification: Some(grapt_provider::FailureClassification::UsageLimit { reset: None }),
        });
        assert_eq!(Origin::from_report(&limit, false), Origin::Terminal);
        let mut local = mk(fail(P::Transport));
        local.provider_failure = Some(grapt_runtime::supervisor::ProviderFailureDetail {
            class: grapt_provider::ProviderFailureClass::Transport,
            classification: Some(grapt_provider::FailureClassification::LocalPreparation),
        });
        assert_eq!(Origin::from_report(&local, false), Origin::Terminal);
        assert_eq!(unfinished_cause(&local), Cause::Other);
        for seconds in [1, 30] {
            let retry_after = Some(Duration::from_secs(seconds));
            limit.provider_failure = Some(grapt_runtime::supervisor::ProviderFailureDetail {
                class: grapt_provider::ProviderFailureClass::RateLimit { retry_after },
                classification: None,
            });
            assert_eq!(
                Origin::from_report(&limit, false),
                Origin::Transient(retry_after)
            );
        }
        let rejected = mk(StepOutcome::OwnerRejected {
            error: grapt_runtime::OwnerError {
                reason: "owner error".into(),
            },
        });
        assert!(!summary_answered(Some(Rejection::ToolEffect), &rejected));
        assert_eq!(Origin::from_report(&rejected, true), Origin::Unusable);
        assert_eq!(Origin::from_report(&rejected, false), Origin::Terminal);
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
        assert_recovery_origins(|outcome| mk(outcome, None), fail);
        for deadline in [C::ProviderDeadline, C::AttemptDeadline] {
            let held = mk(fail(P::NoProgressTimeout), Some(deadline));
            assert_eq!(Origin::from_report(&held, false), Origin::Unusable);
        }
        for failure in [
            failed("history unavailable"),
            CompactionFailure::failed_source(std::io::Error::other("store")),
            CompactionFailure::no_progress_source(std::io::Error::other("history")),
            CompactionFailure::commit_failed(std::io::Error::other("commit")),
            CompactionFailure::Repeated {
                reason: "repeat".into(),
            },
            CompactionFailure::settlement_failed(
                failed("summary"),
                std::io::Error::other("settlement"),
            ),
        ] {
            assert!(!SummaryFailure::from(failure).should_activate());
        }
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

    #[test]
    fn planning_budget_exhaustion_is_recoverable_but_bad_history_is_terminal() {
        use summarization::{NoProgress, PreparationError, SummaryReadError};
        let exhausted =
            SummaryFailure::preparation(PreparationError::NoProgress(NoProgress::NoPrefix));
        assert_eq!(exhausted.origin, Origin::Overflow);
        assert!(exhausted.should_activate());
        let bad =
            SummaryFailure::preparation(PreparationError::Failed(SummaryReadError::EncodeHistory(
                serde_json::Error::io(std::io::Error::other("history")),
            )));
        assert_eq!(bad.origin, Origin::Terminal);
        assert!(!bad.should_activate());
    }

    #[test]
    fn retry_after_beyond_two_seconds_skips_the_summary_retry() {
        let ms = Duration::from_millis;
        assert_eq!(retry_delay(100, None), Some(ms(100)));
        assert_eq!(retry_delay(100, Some(ms(500))), Some(ms(500)));
        assert_eq!(retry_delay(100, Some(ms(2000))), Some(ms(2000)));
        assert_eq!(retry_delay(100, Some(ms(2001))), None);
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_wakes_a_sleeping_retry() {
        let (cancel, signal) = tokio::sync::watch::channel(None);
        let wait = tokio::spawn(backoff(signal, Duration::from_millis(300)));
        tokio::task::yield_now().await;
        assert!(!wait.is_finished());
        cancel.send_replace(Some(grapt_types::InterruptionSource::User));
        tokio::task::yield_now().await;
        assert!(wait.is_finished());
        assert!(matches!(wait.await, Ok(Err(_))));
    }
}
