//! Step execution, history reload, and outcome routing for [`RuntimeDrain`].

use std::sync::Arc;

use grapt_provider::NormalizedFinish;
use grapt_types::{ProviderCompletionDisposition, SessionId, StepNumber, StepTerminalReason};

use crate::coordinator::{CoordinatorError, RunOutcome};
use crate::owner::AttemptOwner;
use crate::residency::Cancellation;
use crate::settlement::{StepSettlementContext, StepSettlementOwner};
use crate::step::{
    AttemptSource, HistorySource, OutputContinuation, StepDriver, StepPolicy, StepResult,
    StepTerminalHandoff,
};

use super::{ActiveChain, AllowanceExhausted, LocationRuntime, RuntimeDrain};

impl<L: LocationRuntime> RuntimeDrain<L> {
    async fn maybe_continue_on_idle(
        &mut self,
        deadline: std::time::Duration,
    ) -> Result<bool, CoordinatorError> {
        let Some(chain) = self.chain.as_mut() else {
            return Ok(false);
        };
        match tokio::time::timeout(deadline, chain.attempts.continue_on_idle()).await {
            Ok(Ok(should_continue)) => Ok(should_continue),
            Ok(Err(error)) => Err(CoordinatorError::RunFailure {
                session: self.session.as_str().to_owned(),
                source: crate::SharedError::erased(error),
            }),
            Err(_) => {
                Err(self.run_failure("context owner stop continuation deadline exceeded".into()))
            }
        }
    }

    pub(super) async fn step_and_close(
        &mut self,
        policy: StepPolicy,
        cancellation: Cancellation,
    ) -> Result<RunOutcome, CoordinatorError> {
        let cleanup_deadline = policy.no_progress_timeout();
        let cancel = cancellation.signal();
        let mut outcome = self.run_step(policy, cancellation).await;
        if matches!(outcome, Ok(RunOutcome::Idle))
            && cancel.borrow().is_none()
            && self.chain.as_ref().is_some_and(ActiveChain::can_continue)
        {
            match self.maybe_continue_on_idle(cleanup_deadline).await {
                Ok(true) => return Ok(RunOutcome::Continue),
                Ok(false) => {}
                Err(error) => outcome = Err(error),
            }
        }
        if !matches!(outcome, Ok(RunOutcome::Continue)) {
            let closed = match self.chain.as_mut() {
                Some(chain) => {
                    tokio::time::timeout(cleanup_deadline, chain.attempts.shutdown()).await
                }
                None => Ok(Ok(())),
            };
            self.chain = None;
            match closed {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    if outcome.is_ok() {
                        return Err(CoordinatorError::RunFailure {
                            session: self.session.as_str().to_owned(),
                            source: crate::SharedError::erased(error),
                        });
                    }
                    grapt_types::diagnostics::report(format!(
                        "session {}: context owner shutdown failed after step error: {error}",
                        self.session.as_str(),
                    ));
                }
                Err(_) => {
                    if outcome.is_ok() {
                        return Err(
                            self.run_failure("context owner shutdown deadline exceeded".into())
                        );
                    }
                    grapt_types::diagnostics::report(format!(
                        "session {}: context owner shutdown deadline exceeded after step error",
                        self.session.as_str(),
                    ));
                }
            }
        }
        outcome
    }

    async fn run_step(
        &mut self,
        policy: StepPolicy,
        cancellation: Cancellation,
    ) -> Result<RunOutcome, CoordinatorError> {
        let mut cancel = cancellation.signal();
        let session = self.session.clone();
        let ids = Arc::clone(&self.ids);
        let clock = Arc::clone(&self.clock);
        let failure = |reason: String| CoordinatorError::Run {
            session: session.as_str().to_owned(),
            reason,
        };
        let Some(chain) = self.chain.as_mut() else {
            return Err(failure(
                "a Step was asked for while no chain was in flight".to_owned(),
            ));
        };
        let index = chain.next_step;

        if chain.steps_run > 0 {
            // An interrupt that lands between Steps must not buy another one.
            // Checked before the reload as well as before the Step, so a
            // cancelled chain does no further store work either.
            if cancel.borrow_and_update().is_some() {
                return Ok(RunOutcome::Interrupted);
            }
        }

        if let Some(budget) = &chain.spend_budget {
            budget.check()?;
        }
        Self::reload_step_history(chain, index, failure)?;

        Self::admit_step_budgets(chain, &session)?;

        let step =
            StepNumber::new(index).ok_or_else(|| failure("step numbers are 1-based".to_owned()))?;
        // The chain's own writer, never the epoch the store instance holds
        // now: a chain another writer superseded must be fenced, not settle
        // under the newer epoch.
        let writer = chain.writer;
        // These are Step coordinates, not attempt or terminal coordinates.
        // Capture each authority exactly once after the Step is admitted and
        // before `StepDriver` can open its first provider reader. The terminal
        // identity is minted into locals FIRST because it has two consumers
        // that must agree byte-for-byte: the settlement context that commits
        // the terminal, and the attempt source whose durable receipts persist
        // it at reserve.
        let terminal_event = ids.mint();
        let terminal_created_ms = clock.now_ms();
        let settlement = StepSettlementContext::new(
            session.clone(),
            step,
            terminal_event.clone(),
            terminal_created_ms,
            writer,
            Arc::clone(&ids),
            Arc::clone(&clock),
        );
        // Handed over BEFORE the driver runs, so the source can fail closed on
        // a prepare whose Step it was never told about.
        chain.attempts.begin_step(
            StepTerminalHandoff::new(step, terminal_event, terminal_created_ms, writer)
                .with_spend_budget(chain.spend_budget.clone()),
        );
        let mut owner = chain
            .owner
            .take()
            .ok_or_else(|| failure(format!("step {index} has no attempt owner")))?;
        owner
            .begin_step(step)
            .await
            .map_err(|error| failure(format!("step {index} owner preparation failed: {error}")))?;

        let mut owner = StepSettlementOwner::new(owner, self.gateway.clone(), settlement)
            .with_receipts(chain.attempts.receipt_settlement());
        owner.recovery = std::mem::take(&mut chain.recovery);
        let mut policy = policy;
        let limit = policy.max_attempts();
        if chain.can_continue() && chain.attempts.supports_stream_recovery() {
            policy.arm_stream_recovery(owner.recovery.streak);
        }
        let (mut returned, report) = StepDriver::run(
            step,
            policy,
            &mut chain.attempts,
            &mut chain.history,
            Arc::clone(&chain.tools),
            owner,
            cancellation,
        )
        .await;
        let dropped = Self::retain_recovery(chain, &mut returned.recovery, &report);
        chain.owner = Some(returned.into_inner());
        chain.steps_run += 1;
        chain.next_step = index.saturating_add(1);
        let cancelled = cancel.borrow().is_some();
        Self::route_step_result(chain, &session, index, report, cancelled, dropped, limit)
    }

    fn admit_step_budgets(
        chain: &mut ActiveChain<L>,
        session: &SessionId,
    ) -> Result<(), CoordinatorError> {
        // Only opt-in caps stop a chain: an input's or agent's step maximum,
        // and an allowance a caller composed (spent per Step, reset per input).
        if let Some(budget) = chain.run_budget.as_mut() {
            budget.spend(session)?;
        }
        if let Some(ledger) = chain.allowance.as_mut() {
            ledger
                .take()
                .map_err(|AllowanceExhausted| CoordinatorError::StepBudgetExhausted {
                    session: session.clone(),
                    policy: ledger.allowance.policy().clone(),
                    spent: ledger.spent,
                    granted: ledger.allowance.value(),
                })?;
        }
        Ok(())
    }

    fn reload_step_history(
        chain: &mut ActiveChain<L>,
        index: u32,
        failure: impl Fn(String) -> CoordinatorError,
    ) -> Result<(), CoordinatorError> {
        // Reload projected history BEFORE the durable continuation: the
        // previous Step's tool terminals and any input promoted since this
        // chain loaded are model-visible facts, and a Step built from history
        // that predates them would ask the model to answer with them hidden.
        if chain.steps_run > 0 || chain.joined_since_load {
            let previous = chain.history.generation();
            let reloaded = chain.history.reload().map_err(|error| {
                failure(format!(
                    "history reload before step {index} failed: {}",
                    error.reason
                ))
            })?;
            // A generation that stood still means the reload did not deliver
            // the facts this Step depends on. Continuing anyway would re-ask
            // the model with the same history and could loop.
            if reloaded <= previous {
                return Err(failure(format!(
                    "history reload before step {index} returned generation {} which does not advance past {}",
                    reloaded.value(),
                    previous.value()
                )));
            }
            chain.joined_since_load = false;
        }

        Ok(())
    }

    fn retain_recovery(
        chain: &mut ActiveChain<L>,
        recovery: &mut crate::settlement::StreamRecovery,
        report: &crate::step::StepReport,
    ) -> bool {
        let Some(last) = report.receipts.last() else {
            return false;
        };
        if !matches!(report.result, StepResult::Ended { .. }) {
            return false;
        }
        let dropped = matches!(
            last.decision,
            crate::step::AttemptDecision::ContinueAfterDrop
        );
        let streak = next_recovery_streak(recovery.streak, dropped, &last.diagnostics);
        if streak > 0 {
            chain.recovery = std::mem::take(recovery);
            chain.recovery.streak = streak;
        }
        dropped
    }

    fn check_settled_budget(
        chain: &ActiveChain<L>,
        result: &StepResult,
    ) -> Result<(), CoordinatorError> {
        let preserve_failure = match result {
            StepResult::OwnerRejected { .. } => true,
            StepResult::Failed { failure } => matches!(
                failure.reason(),
                StepTerminalReason::Interrupted { .. } | StepTerminalReason::DurabilityFailure
            ),
            StepResult::Ended { .. } | StepResult::AdmissionRefused { .. } => false,
        };
        if !preserve_failure {
            if let Some(budget) = &chain.spend_budget {
                budget.check()?;
            }
        }
        Ok(())
    }

    fn route_step_result(
        chain: &mut ActiveChain<L>,
        session: &SessionId,
        index: u32,
        report: crate::step::StepReport,
        cancelled: bool,
        dropped: bool,
        limit: u32,
    ) -> Result<RunOutcome, CoordinatorError> {
        // The final attempt's `visible_progress` tracks non-empty closed text
        // or tool calls, independent of retry visibility (`visible_output`) and
        // forced durable reasoning flushes.
        let reasoning_only = is_reasoning_only_truncation(&report);
        let _ = chain
            .attempts
            .output_continuation(OutputContinuation::Disabled);

        Self::check_settled_budget(chain, &report.result)?;
        let failure = |reason: String| CoordinatorError::Run {
            session: session.as_str().to_owned(),
            reason,
        };
        if cancelled && chain.recovery.streak > 0 {
            return Ok(RunOutcome::Interrupted);
        }
        let consecutive_reasoning_only = &mut chain.consecutive_reasoning_only_truncations;
        let attempts = &mut chain.attempts;
        let result = report.result;
        let reasoning_only_truncation = reasoning_only && is_truncated_step_result(&result);
        if !reasoning_only_truncation {
            // Any other outcome made progress or ended the chain; the
            // zero-progress streak restarts from the next truncation.
            *consecutive_reasoning_only = 0;
        }
        if dropped {
            if !attempts.output_continuation(OutputContinuation::StreamDrop) {
                return Err(failure(format!(
                    "step {index} could not retain settled output after a stream cut"
                )));
            }
            return Ok(RunOutcome::Continue);
        }
        match result {
            StepResult::Ended { finish } => {
                let outcome = Self::route_step_finish(
                    session,
                    attempts,
                    index,
                    finish,
                    failure,
                    reasoning_only_truncation,
                    consecutive_reasoning_only,
                )?;
                if matches!(outcome, RunOutcome::Continue) && chain.recovery.streak >= limit {
                    return Err(CoordinatorError::ProviderFailed {
                        session: session.clone(),
                        summary: format!(
                            "step {index} exhausted stream recovery without a new tool execution"
                        ),
                    });
                }
                Ok(outcome)
            }
            // The user stopped the chain: no retry, no further promotion, and
            // not an error — the Step terminal is already durable. This is a
            // typed match on the reason the driver wrote, so a watchdog stall
            // (`ProviderFailure { NoProgressTimeout }`) can no longer reach it,
            // which is exactly what the `aborted` string comparison allowed.
            StepResult::Failed { failure: step }
                if matches!(step.reason(), StepTerminalReason::Interrupted { .. }) =>
            {
                Ok(RunOutcome::Interrupted)
            }
            StepResult::Failed { failure: step } => {
                Err(step_error(session, index, &step, &report.receipts))
            }
            // The store refused a fact. Nothing downstream may proceed on
            // unwritten state, and it must not be relabelled as a provider
            // failure.
            StepResult::OwnerRejected { error } => Err(failure(format!(
                "step {index} owner refused: {}",
                error.reason
            ))),
            StepResult::AdmissionRefused {
                refusal,
                failure: step,
            } => {
                match &refusal {
                    crate::AttemptAdmissionRefusal::Saturated { .. } => {
                        return Err(CoordinatorError::ProviderCapacity {
                            session: session.clone(),
                            detail: step.detail().clone(),
                        });
                    }
                    crate::AttemptAdmissionRefusal::CapacityBusy => {
                        return Err(CoordinatorError::ContextCapacity {
                            session: session.clone(),
                        });
                    }
                    _ => {}
                }
                let reason = format!("step {index} attempt admission refused: {refusal}");
                Err(match step.reason() {
                    StepTerminalReason::ContextFailure { failure: context } => {
                        CoordinatorError::Context {
                            session: session.clone(),
                            failure: *context,
                            continuity: match &refusal {
                                crate::AttemptAdmissionRefusal::ContextUnavailable {
                                    continuity,
                                    ..
                                } => *continuity,
                                _ => None,
                            },
                            trigger: step.compaction_trigger(),
                            reason,
                        }
                    }
                    _ => failure(reason),
                })
            }
        }
    }

    fn route_step_finish(
        session: &SessionId,
        attempts: &mut L::Attempts,
        index: u32,
        finish: grapt_provider::FinishReason,
        failure: impl Fn(String) -> CoordinatorError,
        reasoning_only: bool,
        consecutive_reasoning_only: &mut u32,
    ) -> Result<RunOutcome, CoordinatorError> {
        match finish.normalize() {
            NormalizedFinish::Completed {
                completion: ProviderCompletionDisposition::AssertedContinue,
            } => {
                // The model asked for tools and the supervisor settled
                // them. Feeding the results back is a new Step, taken after
                // the coordinator has had its boundary.
                Ok(RunOutcome::Continue)
            }
            // The model asserted it was done. That ends the owned Step
            // chain and nothing more: it does not settle an objective.
            NormalizedFinish::Completed {
                completion: ProviderCompletionDisposition::AssertedComplete,
            } => Ok(RunOutcome::Idle),
            // The provider said nothing about why it stopped. The fallback
            // is "no unsettled work", which is the same disposition-free
            // reading the code had before typing — kept deliberately.
            NormalizedFinish::Completed {
                completion: ProviderCompletionDisposition::Unstated,
            } => Ok(RunOutcome::Idle),
            // Retain the partial answer, then pass through the coordinator's
            // ordinary boundary before another Step. Each physical attempt,
            // including retries and compaction, keeps its existing receipts.
            NormalizedFinish::Completed {
                completion: ProviderCompletionDisposition::Truncated,
            } => {
                if reasoning_only {
                    if record_reasoning_only_truncation(consecutive_reasoning_only) {
                        return Err(CoordinatorError::ProviderFailed {
                            session: session.clone(),
                            summary: format!(
                                "step {index} was truncated at the provider output ceiling {MAX_CONSECUTIVE_REASONING_ONLY_TRUNCATIONS} consecutive times with only reasoning and no visible text or tool calls; stopping instead of repeating a zero-progress continuation"
                            ),
                        });
                    }
                    if !attempts.output_continuation(OutputContinuation::ReasoningOnly) {
                        return Err(failure(format!(
                            "step {index} was truncated at the provider output ceiling \
                             with only reasoning; this source cannot retain and continue it"
                        )));
                    }
                } else if !attempts.output_continuation(OutputContinuation::Partial) {
                    return Err(failure(format!(
                        "step {index} was truncated at the provider output ceiling; \
                     this source cannot retain and continue the partial answer"
                    )));
                }
                Ok(RunOutcome::Continue)
            }
            // A finish that is failure-shaped rather than a disposition.
            NormalizedFinish::Failed { class } => Err(failure(format!(
                "step {index} finished with a provider failure: {class:?}"
            ))),
        }
    }
}

/// Most consecutive reasoning-only `Length` truncations a chain continues
/// through. The third such Step ends the turn with a diagnostic instead of
/// arming another zero-progress cue.
pub(super) const MAX_CONSECUTIVE_REASONING_ONLY_TRUNCATIONS: u32 = 3;

fn step_error(
    session: &SessionId,
    index: u32,
    step: &crate::owner::StepFailure,
    receipts: &[crate::step::AttemptReceipt],
) -> CoordinatorError {
    use grapt_types::ProviderFailureClass;

    let reason = format!(
        "step {index} failed: {:?}: {}",
        step.reason(),
        step.detail().as_str()
    );
    match step.reason() {
        StepTerminalReason::ProviderFailure {
            class: ProviderFailureClass::Quota,
        } => CoordinatorError::ProviderLimit {
            session: session.clone(),
            reset: match step.diagnostic() {
                Some(grapt_types::failure_diagnostic::StepFailureDiagnostic::ProviderLimit {
                    reset,
                }) => reset,
                _ => None,
            },
        },
        // Preserve the durable policy limit and the adapter's bounded
        // diagnosis. A shorter HTTP deadline can expire before the watchdog.
        StepTerminalReason::PolicyLimit { .. } => {
            let summary = match receipts
                .last()
                .and_then(|r| r.outcome.provider_failure_class())
            {
                Some(ProviderFailureClass::NoProgressTimeout) => "The provider did not answer",
                Some(ProviderFailureClass::Transport) => "The provider request failed",
                _ => {
                    return CoordinatorError::Run {
                        session: session.as_str().to_owned(),
                        reason,
                    }
                }
            };
            CoordinatorError::ProviderFailed {
                session: session.clone(),
                summary: format!(
                    "{summary} on attempt {} ({}).",
                    receipts.len(),
                    step.detail().as_str()
                ),
            }
        }
        // The detail names the status, the code and a redacted
        // excerpt, so it is quoted rather than flattened into an
        // opaque reason. Everything else keeps its existing path.
        StepTerminalReason::ProviderFailure { .. } => CoordinatorError::ProviderFailed {
            session: session.clone(),
            summary: step.detail().as_str().to_owned(),
        },
        StepTerminalReason::ContextFailure { failure: context } => CoordinatorError::Context {
            session: session.clone(),
            failure: *context,
            continuity: None,
            trigger: step.compaction_trigger(),
            reason,
        },
        _ => CoordinatorError::Run {
            session: session.as_str().to_owned(),
            reason,
        },
    }
}

/// Whether a finished Step truncated with no visible text or tool calls.
fn is_truncated_finish(finish: grapt_provider::FinishReason) -> bool {
    matches!(
        finish.normalize(),
        NormalizedFinish::Completed {
            completion: ProviderCompletionDisposition::Truncated,
        }
    )
}

fn is_truncated_step_result(result: &StepResult) -> bool {
    matches!(result, StepResult::Ended { finish } if is_truncated_finish(*finish))
}

fn is_reasoning_only_truncation(report: &crate::step::StepReport) -> bool {
    let no_visible_progress = report
        .receipts
        .last()
        .is_some_and(|receipt| !receipt.diagnostics.visible_progress);
    continuation_kind(&report.result, no_visible_progress)
        == Some(OutputContinuation::ReasoningOnly)
}

/// Classify a finished Step by the progress its final attempt made.
/// `visible_progress` covers non-empty closed text and tool calls, so a
/// truncated finish without it is zero-progress (reasoning-only or empty).
fn continuation_kind(
    result: &StepResult,
    no_visible_progress: bool,
) -> Option<crate::step::OutputContinuation> {
    match result {
        StepResult::Ended { finish } if is_truncated_finish(*finish) => {
            if no_visible_progress {
                Some(OutputContinuation::ReasoningOnly)
            } else {
                Some(OutputContinuation::Partial)
            }
        }
        _ => None,
    }
}

// A text continuation keeps the replay guard without consuming its budget.
// With no local launches, settled local calls can only be replay notices.
fn next_recovery_streak(
    streak: u32,
    dropped: bool,
    diagnostics: &crate::supervisor::Diagnostics,
) -> u32 {
    if dropped {
        streak.saturating_add(1)
    } else if diagnostics.tools_started > 0 || streak == 0 {
        0
    } else {
        streak.saturating_add(u32::from(diagnostics.settled_local_calls > 0))
    }
}

/// Record one reasoning-only truncation; `true` when the bound is reached
/// and the chain must stop rather than continue.
fn record_reasoning_only_truncation(consecutive: &mut u32) -> bool {
    *consecutive = consecutive.saturating_add(1);
    *consecutive >= MAX_CONSECUTIVE_REASONING_ONLY_TRUNCATIONS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::step::OutputContinuation;

    fn ended(finish: grapt_provider::FinishReason) -> StepResult {
        StepResult::Ended { finish }
    }

    #[test]
    fn length_without_visible_output_is_reasoning_only() {
        assert_eq!(
            continuation_kind(&ended(grapt_provider::FinishReason::Length), true),
            Some(OutputContinuation::ReasoningOnly)
        );
        assert_eq!(
            continuation_kind(&ended(grapt_provider::FinishReason::Length), false),
            Some(OutputContinuation::Partial)
        );
        assert_eq!(
            continuation_kind(&ended(grapt_provider::FinishReason::Stop), true),
            None
        );
        assert_eq!(
            continuation_kind(&ended(grapt_provider::FinishReason::ToolCalls), true),
            None
        );
    }

    #[test]
    fn text_continuations_preserve_the_replay_guard_and_budget() {
        let mut step = crate::supervisor::Diagnostics {
            visible_progress: true,
            ..Default::default()
        };
        assert_eq!(next_recovery_streak(1, false, &step), 1);
        step.settled_local_calls = 1;
        assert_eq!(next_recovery_streak(1, false, &step), 2);
        step.tools_started = 1;
        assert_eq!(next_recovery_streak(1, false, &step), 0);
        assert_eq!(next_recovery_streak(1, true, &step), 2);
    }

    #[test]
    fn reasoning_only_bound_exhausts_on_the_third_consecutive_truncation() {
        let mut consecutive = 0;
        assert!(!record_reasoning_only_truncation(&mut consecutive));
        assert!(!record_reasoning_only_truncation(&mut consecutive));
        assert!(record_reasoning_only_truncation(&mut consecutive));
        assert_eq!(consecutive, MAX_CONSECUTIVE_REASONING_ONLY_TRUNCATIONS);
    }
}
