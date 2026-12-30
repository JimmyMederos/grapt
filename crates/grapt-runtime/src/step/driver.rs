//! Bounded physical-attempt execution, retry and history rebuild for one Step.
use super::*;
use crate::supervisor::{AttemptReport, InterruptHandle};
use grapt_types::AttemptTerminalReason;

impl StepDriver {
    /// Run one Step, retrying and rebuilding under policy.
    #[allow(clippy::too_many_arguments)]
    pub async fn run<S, H, T, O>(
        step: StepNumber,
        policy: StepPolicy,
        source: &mut S,
        history: &mut H,
        tools: Arc<T>,
        owner: O,
        cancellation: Cancellation,
    ) -> (O, StepReport)
    where
        S: AttemptSource,
        H: HistorySource,
        T: ToolRunner,
        O: AttemptOwner,
    {
        let cancel = cancellation.signal();
        let decision_waits = tools.decision_waits();
        let generation = history.generation();
        Driver {
            step,
            policy,
            source,
            history,
            tools,
            cancellation,
            cancel,
            interrupt_available: true,
            decision_waits,
            receipts: Vec::new(),
            ordinal: 0,
            rate_limit_waits: 0,
            rebuilds: 0,
            deferred: false,
            requested: 0,
            preparation_timeouts: 0,
            history_reloads: 0,
            generation,
            capacity_wait: admission::CapacityWait::default(),
        }
        .run(owner)
        .await
    }
}

/// State retained across attempts in one logical Step.
struct Driver<'a, S, H, T> {
    step: StepNumber,
    policy: StepPolicy,
    source: &'a mut S,
    history: &'a mut H,
    tools: Arc<T>,
    cancellation: Cancellation,
    cancel: watch::Receiver<Option<InterruptionSource>>,
    // A closed watch must remove its branch or it stays ready and skips waits.
    interrupt_available: bool,
    decision_waits: Option<watch::Receiver<u32>>,
    receipts: Vec<AttemptReceipt>,
    ordinal: u32,
    rate_limit_waits: u32,
    rebuilds: u32,
    deferred: bool,
    /// Compactions the user requested. They are not the bounded rebuild an
    /// overflow is owed: a `/compact` run before the Step's first request
    /// must not leave a request it then sends too large with none.
    requested: u32,
    preparation_timeouts: u32,
    history_reloads: u32,
    generation: HistoryGeneration,
    capacity_wait: admission::CapacityWait,
}

impl<S: AttemptSource, H: HistorySource, T: ToolRunner> Driver<'_, S, H, T> {
    async fn run<O: AttemptOwner>(mut self, mut owner: O) -> (O, StepReport) {
        let result = loop {
            let mut preparation = match self.prepare_attempt().await {
                Ok(Some(prepared)) => prepared,
                Ok(None) => continue,
                Err(failure) => break StepResult::Failed { failure },
            };
            let monitored = ProgressOwner::new(owner);
            let progress = Arc::clone(&monitored.progress);
            let provider_finished = Arc::clone(&monitored.provider_finished);
            let content_started = Arc::clone(&monitored.content_started);
            let output = Arc::clone(&monitored.output);
            let (activity, receiver) = provider_activity(&monitored);
            preparation.observe_activity(Arc::clone(&activity));
            let prepared = AttemptProtocol::prepare(
                preparation,
                Arc::clone(&self.tools),
                monitored,
                self.cancellation.residency(),
                self.cancel.clone(),
            );
            let PreparedAttempt {
                attempt,
                interrupt,
                run,
                ..
            } = match prepared {
                Ok(prepared) => prepared,
                Err((returned, refusal)) => {
                    owner = returned.inner;
                    if let Err(result) = self
                        .capacity_wait
                        .refused(
                            self.source,
                            &mut self.cancel,
                            &mut self.interrupt_available,
                            &self.policy,
                            (self.step, self.ordinal),
                            refusal,
                        )
                        .await
                    {
                        break result;
                    }
                    self.ordinal -= 1;
                    continue;
                }
            };

            self.capacity_wait.admitted();
            let (returned, report, stalled) = self
                .watch_attempt(
                    run,
                    &interrupt,
                    (&progress, &output),
                    (&provider_finished, &content_started),
                    receiver,
                )
                .await;
            owner = returned;
            let decision = self.attempt_decision(&report, stalled, owner.can_switch_provider());
            let attempt_salt = backoff::salt_from_str(attempt.as_str());
            self.record_attempt(attempt, &report, &decision);
            let continued = match decision {
                AttemptDecision::Settled => break step_outcome(report.outcome, None),
                // The failed physical receipt above keeps its class. The Step
                // has usable output and no provider completion assertion.
                AttemptDecision::ContinueAfterDrop => {
                    break StepResult::Ended {
                        finish: FinishReason::Unknown,
                    }
                }
                AttemptDecision::Stop { reason } => {
                    break step_outcome(report.outcome, Some(reason))
                }
                AttemptDecision::Fallback(_) => continue,
                AttemptDecision::Retry { after } => self.retry(&report, after, attempt_salt).await,
                AttemptDecision::Rebuild => {
                    self.rebuild(grapt_types::CompactionTrigger::ContextOverflow)
                        .await
                }
            };
            if let Err(failure) = continued {
                break StepResult::Failed { failure };
            }
        };

        self.source.discard_preparation();
        let result = classification::with_retry_diagnosis(result, &self.receipts);
        let result = settle_step(&mut owner, result).await;
        (
            owner,
            StepReport {
                step: self.step,
                result,
                receipts: self.receipts,
                history_reloads: self.history_reloads,
                compactions: self.rebuilds + self.requested,
            },
        )
    }

    fn record_attempt(
        &mut self,
        attempt: PhysicalAttemptId,
        report: &AttemptReport,
        decision: &AttemptDecision,
    ) {
        self.receipts.push(AttemptReceipt {
            attempt,
            step: self.step,
            ordinal: self.ordinal,
            generation: self.generation,
            outcome: report.outcome.clone(),
            decision: decision.clone(),
            diagnostics: report.diagnostics.clone(),
        });
    }

    fn attempts_remaining(&self) -> u32 {
        self.policy
            .max_attempts
            .saturating_sub(self.attempts_used())
    }

    fn attempts_used(&self) -> u32 {
        self.ordinal.saturating_sub(self.rate_limit_waits)
    }

    fn attempt_decision(
        &mut self,
        report: &AttemptReport,
        stalled: Option<AttemptCancelCause>,
        can_switch: bool,
    ) -> AttemptDecision {
        let timed_out = stalled.is_some();
        let decision = can_switch
            .then(|| self.fallback_decision(report, timed_out))
            .flatten()
            .unwrap_or_else(|| {
                classify(
                    report,
                    &self.policy,
                    timed_out,
                    self.attempts_used(),
                    self.rebuilds,
                    self.rate_limit_waits,
                )
            });
        // Either deadline is the whole wait a provider is owed. A retry would
        // hold the Session for that long again.
        if stalled.is_some_and(|cause| cause != AttemptCancelCause::NoProgress)
            && matches!(
                decision,
                AttemptDecision::Retry { .. } | AttemptDecision::Stop { .. }
            )
        {
            return AttemptDecision::Stop {
                reason: StepTerminalReason::ProviderFailure {
                    class: grapt_types::ProviderFailureClass::NoProgressTimeout,
                },
            };
        }
        decision
    }

    fn fallback_decision(
        &mut self,
        report: &AttemptReport,
        timed_out: bool,
    ) -> Option<AttemptDecision> {
        use grapt_provider::fallback::FallbackPolicy;

        // Keep one physical attempt for each remaining alternate that fits the
        // Step's ceiling. Only a 429 uses the unused primary slots for backoff.
        let remaining = self.attempts_remaining();
        let alternates = self.source.fallback_remaining();
        if remaining == 0
            || alternates == 0
            || timed_out
            || report.diagnostics.visible_output
            || report.provider_failure.is_none()
            || report.diagnostics.cancelled
            || !matches!(
                &report.outcome,
                StepOutcome::Failed { failure }
                    if matches!(failure.reason(), AttemptTerminalReason::ProviderFailure { .. })
            )
            || self.cancel.borrow().is_some()
        {
            return None;
        }
        let policy = if remaining <= alternates {
            FallbackPolicy::RateLimitExhausted
        } else {
            FallbackPolicy::Outage
        };
        let trace = self.source.provider_fallback(policy)?;
        grapt_types::diagnostics::report(format!("provider-fallback {trace}"));
        Some(AttemptDecision::Fallback(trace))
    }

    async fn prepare_attempt(
        &mut self,
    ) -> Result<Option<AttemptPreparation<S::Reader>>, StepFailure> {
        // An interrupt must not mint a new attempt or prepare its factory.
        if let Some(by) = *self.cancel.borrow() {
            return Err(StepFailure::new(
                StepTerminalReason::Interrupted { by },
                "interrupted before opening an attempt",
            ));
        }
        // Summary calls and explicit Retry-After waits have separate bounds.
        if self.attempts_remaining() == 0 {
            return Err(StepFailure::new(
                StepTerminalReason::PolicyLimit {
                    policy: self.policy.version.clone(),
                },
                format!("{} physical attempts allowed", self.policy.max_attempts),
            ));
        }
        self.ordinal += 1;
        if let Some(by) = preparation::reserve(
            self.source,
            &mut self.cancel,
            &mut self.interrupt_available,
            self.policy.no_progress_timeout,
        )
        .await
        {
            return Err(StepFailure::new(
                StepTerminalReason::Interrupted { by },
                "interrupted while waiting for a provider attempt slot",
            ));
        }
        let preparation = preparation::prepare(
            self.source,
            &mut self.cancel,
            &mut self.interrupt_available,
            self.step,
            self.ordinal,
            self.generation,
            self.policy.no_progress_timeout,
        )
        .await?;
        let preparation = match preparation {
            Ok(prepared) => prepared,
            Err(preparation::PreparationTimeout { stage, refusal }) => {
                // No attempt was minted. Charge the Step-wide preparation bound.
                self.ordinal -= 1;
                self.preparation_timeouts += 1;
                grapt_types::diagnostics::report(format!(
                    "context preparation timeout stage={} step={:?} retry={}",
                    stage.as_str(),
                    self.step,
                    self.preparation_timeouts,
                ));
                if self.preparation_timeouts >= self.policy.max_attempts {
                    AttemptPreparation::refused(refusal)
                } else {
                    let after = self
                        .policy
                        .backoff_for(self.preparation_timeouts)
                        .min(self.policy.max_retry_delay());
                    backoff::wait(
                        self.source,
                        &mut self.cancel,
                        &mut self.interrupt_available,
                        RetryNotice {
                            attempt: self.preparation_timeouts,
                            after,
                            class: None,
                            preparation_stage: Some(stage),
                            capacity_wait: None,
                        },
                    )
                    .await?;
                    return Ok(None);
                }
            }
        };
        if let Some(trigger) = preparation.compaction_required() {
            // Preparation refused before mint/reserve/open and uses no ordinal.
            self.ordinal -= 1;
            if self.rebuilds >= self.policy.max_overflow_rebuilds() {
                let detail = if trigger == grapt_types::CompactionTrigger::StructuralBound {
                    "context still exceeds structural request payload bound after bounded compaction"
                } else {
                    "context still exceeds admission budget after bounded compaction"
                };
                return Err(StepFailure::new(
                    StepTerminalReason::ContextFailure {
                        failure: ContextFailure::CompactionDidNotFit,
                    },
                    detail,
                )
                .with_compaction_trigger(trigger));
            }
            self.rebuild(trigger).await?;
            return Ok(None);
        }
        Ok(Some(preparation))
    }

    async fn rebuild(
        &mut self,
        trigger: grapt_types::CompactionTrigger,
    ) -> Result<(), StepFailure> {
        let next = compact_and_reload(
            self.history,
            CompactionContext {
                step: self.step,
                preceding_ordinal: self.ordinal,
                generation: self.generation,
                cancellation: self.cancellation.clone(),
                trigger,
                max_attempts: self.policy.max_attempts,
            },
        )
        .await?;
        let Some(next) = next else {
            if trigger != grapt_types::CompactionTrigger::PolicyThreshold || self.deferred {
                return Err(StepFailure::new(
                    StepTerminalReason::ContextFailure {
                        failure: ContextFailure::CompactionNoProgress,
                    },
                    "only one policy deferral is permitted per step",
                )
                .with_compaction_trigger(trigger));
            }
            self.deferred = true;
            return Ok(());
        };
        if trigger == grapt_types::CompactionTrigger::UserRequested {
            self.requested += 1;
        } else {
            self.rebuilds += 1;
        }
        self.history_reloads += 1;
        self.generation = next;
        Ok(())
    }

    async fn retry(
        &mut self,
        report: &AttemptReport,
        after: Duration,
        attempt_salt: u64,
    ) -> Result<(), StepFailure> {
        let is_retry_after_rate_limit = matches!(
            report.provider_failure.as_ref().map(|detail| &detail.class),
            Some(ProviderFailureClass::RateLimit {
                retry_after: Some(_)
            })
        );
        if is_retry_after_rate_limit
            && self.policy.max_attempts > 1
            && self.rate_limit_waits < MAX_RATE_LIMIT_WAITS
        {
            self.rate_limit_waits += 1;
        }
        let ceiling = report
            .provider_failure
            .as_ref()
            .map_or(self.policy.max_retry_delay(), |detail| {
                self.policy.retry_ceiling_for(&detail.class)
            });
        let after = backoff::jittered(after, self.step, self.ordinal, attempt_salt, ceiling);
        backoff::wait(
            self.source,
            &mut self.cancel,
            &mut self.interrupt_available,
            RetryNotice {
                attempt: self.ordinal,
                after,
                class: report.outcome.provider_failure_class(),
                preparation_stage: None,
                capacity_wait: None,
            },
        )
        .await
    }

    async fn watch_attempt<O>(
        &mut self,
        run: impl std::future::Future<Output = (ProgressOwner<O>, AttemptReport)>,
        interrupt: &InterruptHandle,
        (progress, output): (&Notify, &Notify),
        (provider_finished, content_started): (&AtomicBool, &AtomicBool),
        mut activity: watch::Receiver<Option<tokio::time::Instant>>,
    ) -> (O, AttemptReport, Option<AttemptCancelCause>) {
        let mut stalled = None;
        let (opening, streaming) = (
            self.policy.opening_timeout_for_attempt(self.ordinal),
            self.policy.stream_silence,
        );
        let window = || {
            if content_started.load(Ordering::Relaxed) {
                streaming
            } else {
                opening
            }
        };
        let mut run = std::pin::pin!(run);
        // The deadline is pinned ONCE and reset only by real progress.
        // Recreating it on every loop turn would let an unrelated wakeup —
        // such as the cancel channel closing — silently extend the stall
        // window toward twice its length.
        let mut deadline = std::pin::pin!(tokio::time::sleep(window()));
        // A keep-alive moves only `deadline`, never what bounds the hold.
        let no_output = self.policy.no_output_timeout;
        let ends = tokio::time::Instant::now() + self.policy.attempt_timeout;
        let hold = || until_held_too_long(output, no_output, ends);
        let mut held = std::pin::pin!(hold());
        let (owner, report) = loop {
            let awaiting_decision = decision_pending(self.decision_waits.as_ref());
            tokio::select! {
                finished = &mut run => break finished,
                changed = self.cancel.changed(), if self.interrupt_available => {
                    match changed {
                        Ok(()) => {
                            // Read the source into a local FIRST. An
                            // `if let` over `borrow()` keeps the watch
                            // guard alive across the `.await` below, which
                            // makes the whole driver future non-`Send`.
                            let cancelled_by = *self.cancel.borrow();
                            if let Some(by) = cancelled_by {
                                interrupt.interrupt(AttemptCancelCause::Interrupted { by });
                                break (&mut run).await;
                            }
                        }
                        // Every sender dropped: no interrupt can arrive.
                        // Only the branch is removed — the deadline keeps
                        // running from where it was.
                        Err(_) => self.interrupt_available = false,
                    }
                }
                changed = async {
                    match self.decision_waits.as_mut() {
                        Some(waiting) => waiting.changed().await,
                        None => std::future::pending().await,
                    }
                }, if self.decision_waits.is_some() => {
                    // Resuming an effect gets fresh windows; elapsed human
                    // deliberation is never provider/tool silence.
                    if changed.is_err() { self.decision_waits = None; }
                    deadline.as_mut().reset(tokio::time::Instant::now() + window());
                    held.set(hold());
                }
                Ok(()) = activity.changed() => {
                    if let Some(at) = *activity.borrow_and_update() {
                        let idle_until = (at + window()).max(deadline.deadline());
                        deadline.as_mut().reset(idle_until);
                    }
                }
                // Content progress requires a successful commit.
                _ = progress.notified() => {
                    deadline
                        .as_mut()
                        .reset(tokio::time::Instant::now() + window());
                }
                cause = &mut held, if !awaiting_decision
                    && activity.borrow().is_some()
                    && !provider_finished.load(Ordering::Relaxed) => {
                    if provider_finished.load(Ordering::Relaxed)
                        || activity.borrow().is_none()
                        || decision_pending(self.decision_waits.as_ref()) {
                        held.set(hold());
                        continue;
                    }
                    stalled = Some(cause);
                    interrupt.interrupt(cause);
                    break (&mut run).await;
                }
                _ = &mut deadline, if !awaiting_decision
                    && activity.borrow().is_some()
                    && !provider_finished.load(Ordering::Relaxed) => {
                    // The run future can admit a decision during this same
                    // select poll. Recheck custody before classifying silence.
                    // This watchdog ends
                    // at the provider terminal. A legal long tool poll is
                    // governed by its own yield/timeout, not stream silence.
                    if provider_finished.load(Ordering::Relaxed)
                        || activity.borrow().is_none() || activity.has_changed().unwrap_or(false)
                        || decision_pending(self.decision_waits.as_ref()) {
                        continue;
                    }
                    stalled = Some(AttemptCancelCause::NoProgress);
                    interrupt.interrupt(AttemptCancelCause::NoProgress);
                    break (&mut run).await;
                }
            }
        };
        (owner.inner, report, stalled)
    }
}

/// Whether a person is deciding, or has decided since the watchdog last looked:
/// until it restarts its windows, they still count the deliberation.
fn decision_pending(waits: Option<&watch::Receiver<u32>>) -> bool {
    waits.is_some_and(|waits| *waits.borrow() > 0 || waits.has_changed().unwrap_or(false))
}

fn step_outcome(outcome: StepOutcome, reason: Option<StepTerminalReason>) -> StepResult {
    match outcome {
        StepOutcome::Ended { finish } => StepResult::Ended { finish },
        // The Step either keeps the attempt's reason or records the policy
        // decision that overrode it, while preserving the attempt diagnostic.
        StepOutcome::Failed { failure } => StepResult::Failed {
            failure: StepFailure::from_attempt(
                reason.unwrap_or_else(|| carried_up(failure.reason())),
                &failure,
            ),
        },
        StepOutcome::OwnerRejected { error } => StepResult::OwnerRejected { error },
    }
}

async fn settle_step(owner: &mut impl AttemptOwner, result: StepResult) -> StepResult {
    // Exactly ONE Step terminal for the whole logical Step, however many
    // attempts it took. An owner that already refused is not asked again.
    match &result {
        StepResult::OwnerRejected { .. } => result,
        StepResult::Ended { finish } => {
            let finish = *finish;
            match commit_step(owner, DurableFact::StepEnded { finish }).await {
                Ok(()) => result,
                Err(error) => StepResult::OwnerRejected { error },
            }
        }
        StepResult::Failed { failure } => {
            let failure = failure.clone();
            match commit_step(owner, DurableFact::StepFailed { failure }).await {
                Ok(()) => result,
                Err(error) => StepResult::OwnerRejected { error },
            }
        }
        StepResult::AdmissionRefused { failure, .. } => {
            let failure = failure.clone();
            match commit_step(owner, DurableFact::StepFailed { failure }).await {
                Ok(()) => result,
                Err(error) => StepResult::OwnerRejected { error },
            }
        }
    }
}

async fn commit_step<O: AttemptOwner>(owner: &mut O, fact: DurableFact) -> Result<(), OwnerError> {
    owner.commit(fact.clone()).await?;
    owner.notify(&fact);
    Ok(())
}
