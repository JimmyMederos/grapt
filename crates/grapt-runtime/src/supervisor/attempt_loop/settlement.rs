//! Reader join, tool settlement, nested draining, and attempt diagnostics.

use std::sync::atomic::Ordering;
use std::time::Duration;

use grapt_provider::{AttemptFailure, FinishReason};
use grapt_types::{
    AttemptTerminalReason, InterruptionSource, ProviderFailureClass as TerminalClass, ToolCallId,
    ToolFailureReason,
};

use crate::owner::{AttemptOwner, DurableFact, Observation, ToolOutcome};

use tokio::sync::mpsc;

use super::{
    cancelled_tool_outcome, commit, nested, AttemptCancelCause, AttemptIo, AttemptReport,
    AttemptState, CallPhase, Diagnostics, OwnedTask, SharedDiagnostics, StepOutcome, ToolMessage,
    ToolRunner,
};

impl<O: AttemptOwner> AttemptState<O> {
    pub(super) async fn join_reader<T: ToolRunner>(
        &mut self,
        io: &mut AttemptIo<T>,
        reader_task: OwnedTask,
        provider_ending: &mut Result<FinishReason, AttemptFailure>,
    ) -> (usize, usize, Option<grapt_types::timing::TimingContext>) {
        let refused = self.ending.is_refused();
        // Abort before the reader join yields: a failed attempt must not run an
        // effect if approval arrives during cleanup. Do not publish an interrupt
        // or watchdog cause for a provider failure.
        // Every fragment already queued after a clean terminal is a violation.
        // Detect it synchronously; the later drain retains the exact count.
        let queued_violation = provider_ending.is_ok() && !io.fragment_rx.is_empty();
        if self.ending.is_cancelled() || refused || provider_ending.is_err() || queued_violation {
            self.nested.stop_admission();
            io.tasks.abort_all();
        }

        if let Some(cause) = self.ending.cause() {
            let _ = io.cancel_tx.send(Some(cause));
        }
        let timing = self.owner.timing_context();
        {
            let _join = timing
                .as_ref()
                .map(|context| context.span(grapt_types::timing::TimingStage::ReaderJoin));
            reader_task.settle().await;
        }
        // Drain what is left in the provider channel. What that MEANS depends on
        // why the loop ended:
        //
        // - refused: the owner is not accepting anything, so the queue is drained
        //   silently. Observing would be a further notification after a refusal,
        //   and calling it post-terminal output would blame the provider for the
        //   store's refusal.
        // - cancelled: the fragments are casualties of the interrupt, explicitly
        //   classified rather than silently dropped.
        // - clean terminal: a fragment after the terminal violates the contract's
        //   "no fragment follows either terminal fragment". Draining it as a
        //   discard would evade the validator's own law, so it fails the step.
        let mut discarded = 0usize;
        let mut post_terminal = 0usize;
        while let Ok(fragment) = io.fragment_rx.try_recv() {
            if refused {
                drop(fragment);
            } else if self.ending.is_cancelled() {
                discarded += 1;
                self.owner.observe(Observation::DiscardedOnCancel {
                    fragment: Box::new(fragment),
                });
            } else {
                post_terminal += 1;
            }
        }
        if post_terminal > 0 && provider_ending.is_ok() {
            *provider_ending = Err(AttemptFailure::new(
                AttemptTerminalReason::ProviderFailure {
                    class: TerminalClass::InvalidProviderOutput,
                },
                format!("{post_terminal} fragment(s) arrived after the provider terminal"),
            ));
            self.nested.stop_admission();
            io.tasks.abort_all();
        }
        (discarded, post_terminal, timing)
    }

    pub(super) async fn join_tools<T: ToolRunner>(
        &mut self,
        io: &mut AttemptIo<T>,
        provider_ended: bool,
    ) {
        // Join every owned tool while STILL draining tool terminals and STILL
        // watching for an interrupt. All three must happen together:
        //
        // - draining terminals during the join is what lets a refusal discovered
        //   HERE abort the remaining tools. Joining first and draining afterwards
        //   deadlocks the moment one tool outlives the others, because the refusal
        //   is not seen until the join it is supposed to end has already finished.
        // - watching cancellation keeps a late interrupt from being missed.
        loop {
            tokio::select! {
                biased;

                Some(request) = io.nested_rx.recv(), if !self.ending.is_refused() => {
                    if let Err(error) = self.nested.handle(request, &mut self.owner, |call| self.calls.contains_key(call), io.tools.as_ref()).await {
                        self.ending.refuse(error);
                        self.nested.stop_admission();
                        io.tasks.abort_all();
                    }
                }

                Some(ToolMessage::Terminal { call, outcome }) = io.tool_rx.recv(), if !self.ending.is_refused() => {
                    if matches!(self.calls.get(&call), Some(CallPhase::Settled)) {
                        continue;
                    }
                    if let Err(error) = self.nested.close_parent(&mut self.owner, &call, io.tools.as_ref()).await {
                        self.ending.refuse(error);
                        self.nested.stop_admission();
                        io.tasks.abort_all();
                        continue;
                    }
                    if let Err(error) = commit(&mut self.owner, DurableFact::ToolTerminal { call: call.clone(), outcome }).await {
                        self.ending.refuse(error);
                        io.tasks.abort_all();
                    } else {
                        self.calls.insert(call, CallPhase::Settled);
                    }
                }

                _ = io.cancel_rx.changed(), if !self.ending.is_cancelled() && !self.ending.is_refused() && provider_ended => {
                    if let Some(cause) = *io.cancel_rx.borrow() {
                        self.ending.cancel(cause);
                        self.nested.stop_admission();
                        io.tasks.abort_all();
                    }
                }

                joined = io.tasks.join_next() => {
                    match joined {
                        Some(_) => continue,
                        None => break,
                    }
                }
            }
        }
    }

    pub(super) async fn settle_tools<T: ToolRunner>(&mut self, io: &mut AttemptIo<T>) {
        let effects_settled =
            tokio::time::timeout(Duration::from_secs(2), io.tools.settle_attempt())
                .await
                .unwrap_or(false);
        self.drain_and_close_nested(&mut io.nested_rx, io.tools.as_ref())
            .await;

        // Anything that landed after the last task joined.
        while let Ok(ToolMessage::Terminal { call, outcome }) = io.tool_rx.try_recv() {
            if matches!(self.calls.get(&call), Some(CallPhase::Settled)) || self.ending.is_refused()
            {
                continue;
            }
            if let Err(error) = commit(
                &mut self.owner,
                DurableFact::ToolTerminal {
                    call: call.clone(),
                    outcome,
                },
            )
            .await
            {
                self.ending.refuse(error);
                continue;
            }
            self.calls.insert(call, CallPhase::Settled);
        }

        // Classify anything that produced no terminal message as aborted, never as
        // success.
        let cancelled = self.ending.cause();
        for call in self.unsettled(CallPhase::Started) {
            if self.ending.is_refused() {
                continue;
            }
            let known_unexecuted = io.tools.known_unexecuted(&call);
            let outcome = unsettled_tool_outcome(
                &mut self.owner,
                effects_settled,
                cancelled,
                known_unexecuted,
            );
            if let Err(error) = commit(
                &mut self.owner,
                DurableFact::ToolTerminal {
                    call: call.clone(),
                    outcome,
                },
            )
            .await
            {
                self.ending.refuse(error);
                continue;
            }
            self.calls.insert(call, CallPhase::Settled);
        }
        for call in self.unsettled(CallPhase::Hosted) {
            if self.ending.is_refused() {
                continue;
            }
            if let Err(error) = commit(
                &mut self.owner,
                DurableFact::ToolTerminal {
                    call: call.clone(),
                    outcome: ToolOutcome::ResultMissing,
                },
            )
            .await
            {
                self.ending.refuse(error);
                continue;
            }
            self.calls.insert(call, CallPhase::Settled);
        }
    }

    /// The calls in one phase, owned so no borrow of the attempt's map
    /// crosses a commit. A call enters [`CallPhase::Settled`] the moment its
    /// terminal commits, so the phase is the unsettled test.
    fn unsettled(&self, phase: CallPhase) -> Vec<ToolCallId> {
        self.calls
            .iter()
            .filter(|(_, current)| **current == phase)
            .map(|(call, _)| call.clone())
            .collect()
    }

    async fn drain_and_close_nested(
        &mut self,
        nested_rx: &mut mpsc::Receiver<nested::NestedRequest>,
        tools: &dyn ToolRunner,
    ) {
        self.nested.stop_admission();
        while let Ok(request) = nested_rx.try_recv() {
            if !self.ending.is_refused() {
                if let Err(error) = self
                    .nested
                    .handle(
                        request,
                        &mut self.owner,
                        |call| self.calls.contains_key(call),
                        tools,
                    )
                    .await
                {
                    self.ending.refuse(error);
                }
            }
        }
        if !self.ending.is_refused() {
            if let Err(error) = self.nested.close_all(&mut self.owner, tools).await {
                self.ending.refuse(error);
            }
        }
    }

    pub(super) fn diagnostics(
        &self,
        shared: &SharedDiagnostics,
        discarded: usize,
        post_terminal: usize,
        calls_settled: bool,
    ) -> Diagnostics {
        Diagnostics {
            provider_high_water: shared.provider_high_water.load(Ordering::Relaxed),
            provider_contention_events: shared.provider_contention_events.load(Ordering::Relaxed),
            provider_fragments_coalesced: shared
                .provider_fragments_coalesced
                .load(Ordering::Relaxed),
            producer_wait: Duration::from_nanos(shared.producer_wait_nanos.load(Ordering::Relaxed)),
            tools_started: self.tools_started,
            settled_local_calls: self.settled_local_calls,
            tools_peak_concurrent: shared.tools_peak_concurrent.load(Ordering::Relaxed),
            tool_permit_waits: shared.tool_permit_waits.load(Ordering::Relaxed),
            discarded_on_cancel: discarded,
            post_terminal_fragments: post_terminal,
            visible_output: self.validator.visible_output() || self.owner.committed_output(),
            visible_progress: self.validator.visible_progress(),
            calls_settled,
            cancelled: self.ending.is_cancelled(),
        }
    }

    pub(super) fn report(
        self,
        outcome: StepOutcome,
        diagnostics: Diagnostics,
    ) -> (O, AttemptReport) {
        (
            self.owner,
            AttemptReport {
                attempt: self.attempt,
                outcome,
                diagnostics,
                provider_failure: self.provider_failure,
                cancelled_by: self.ending.cause(),
            },
        )
    }
}

fn unsettled_tool_outcome<O: AttemptOwner>(
    owner: &mut O,
    effects_settled: bool,
    cancelled: Option<AttemptCancelCause>,
    known_unexecuted: bool,
) -> ToolOutcome {
    let capture_cause = |owner: &mut O, text: &str| match owner.capture_diagnostic_detail(text) {
        Ok(detail) => Some(detail),
        Err(error) => {
            grapt_types::diagnostics::report(format!(
                "tool failure diagnostic detail capture degraded: {}",
                error.reason
            ));
            None
        }
    };
    if !effects_settled {
        ToolOutcome::Failed {
            reason: ToolFailureReason::EffectUnknown,
            detail: capture_cause(
                owner,
                "tool execution did not settle before attempt ended; external effect state is unknown",
            ),
        }
    } else {
        match cancelled {
            Some(AttemptCancelCause::Interrupted { by }) => cancelled_tool_outcome(by),
            Some(
                AttemptCancelCause::NoProgress
                | AttemptCancelCause::ProviderDeadline
                | AttemptCancelCause::AttemptDeadline,
            ) => cancelled_tool_outcome(InterruptionSource::ManagedShutdown),
            None if known_unexecuted => ToolOutcome::Failed {
                reason: ToolFailureReason::EffectFailed,
                detail: capture_cause(
                    owner,
                    "tool execution was aborted before dispatch and produced no terminal result",
                ),
            },
            None => ToolOutcome::Failed {
                reason: ToolFailureReason::EffectUnknown,
                detail: capture_cause(
                    owner,
                    "tool execution ended without producing a terminal result; external effect state is unknown",
                ),
            },
        }
    }
}
