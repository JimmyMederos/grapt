mod call_identity;
mod ending;

use super::attempt_tasks::{AttemptIo, LocalTool};
use super::task_drivers::cancelled_tool_outcome;
use super::{
    commit, nested, AttemptCancelCause, AttemptReport, AttemptSupervisor, Diagnostics,
    InterruptHandle, OwnedTask, ProviderFailureDetail, ProviderReader, SharedDiagnostics,
    StepOutcome, ToolMessage, ToolRunner,
};
use crate::{
    budgets::{BoundedToolInput, ATTEMPT_TOOL_CALL_LIMIT, PROVIDER_CHANNEL_CAPACITY},
    owner::{AttemptOwner, DurableFact, Observation, OwnerError, ToolOutcome},
    residency::Residency,
};
use grapt_provider::{
    AttemptFailure, AttemptFragment, FinishReason, StreamValidator, ToolExecution,
};
use grapt_types::{
    AttemptTerminalReason, InterruptionSource, PhysicalAttemptId,
    ProviderFailureClass as TerminalClass, ToolCallId, ToolFailureReason,
};
use std::{
    collections::BTreeMap,
    future::Future,
    sync::{atomic::Ordering, Arc},
    time::Duration,
};
use tokio::sync::{mpsc, watch};

impl AttemptSupervisor {
    /// Create the interrupt handle and the attempt future together.
    ///
    /// `make_reader` is a **one-shot factory**: the supervisor owns when the
    /// provider stream is opened, and opens it exactly once, only after the
    /// attempt-start fact has been durably committed. Handing in an
    /// already-constructed reader would mean the stream was opened before the
    /// attempt existed, which is what contract rule 1 forbids.
    ///
    /// The attempt is not spawned here: the caller drives it, so the owner
    /// stays on the caller's task and no store handle ever crosses a task
    /// boundary.
    /// `residency` is minted by the coordinator for this drain. Every task this
    /// attempt spawns holds a clone, so the coordinator can tell when they are
    /// destroyed rather than merely aborted — see [`crate::residency`].
    pub(crate) fn prepare<F, R, T, O>(
        attempt: PhysicalAttemptId,
        make_reader: F,
        tools: Arc<T>,
        owner: O,
        residency: Residency,
        step: watch::Receiver<Option<InterruptionSource>>,
    ) -> (InterruptHandle, impl Future<Output = (O, AttemptReport)>)
    where
        F: FnOnce() -> R + Send + 'static,
        R: ProviderReader,
        T: ToolRunner,
        O: AttemptOwner,
    {
        let (cancel_tx, cancel_rx) = watch::channel(None);
        let handle = InterruptHandle {
            cancel: cancel_tx.clone(),
        };
        let future = run_attempt(
            attempt,
            make_reader,
            tools,
            owner,
            cancel_tx,
            cancel_rx,
            residency,
            step,
        );
        (handle, future)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_attempt<F, R, T, O>(
    attempt: PhysicalAttemptId,
    make_reader: F,
    tools: Arc<T>,
    owner: O,
    cancel_tx: watch::Sender<Option<AttemptCancelCause>>,
    cancel_rx: watch::Receiver<Option<AttemptCancelCause>>,
    residency: Residency,
    step: watch::Receiver<Option<InterruptionSource>>,
) -> (O, AttemptReport)
where
    F: FnOnce() -> R + Send + 'static,
    R: ProviderReader,
    T: ToolRunner,
    O: AttemptOwner,
{
    let mut state = AttemptState::new(attempt, owner);
    if let Err(outcome) = state.open().await {
        return state.report(outcome, Diagnostics::default());
    }
    let (fragment_tx, fragment_rx) = mpsc::channel(PROVIDER_CHANNEL_CAPACITY);
    let mut io = AttemptIo::new(tools, cancel_tx, cancel_rx, residency, step, fragment_rx);
    let reader_task = io.spawn_reader(make_reader, fragment_tx);
    state.read_provider(&mut io).await;

    let mut provider_ending = state.provider_ending();
    let (discarded, post_terminal, timing) = state
        .join_reader(&mut io, reader_task, &mut provider_ending)
        .await;
    let tool_drain = timing
        .as_ref()
        .map(|context| context.span(grapt_types::timing::TimingStage::ToolDrain));
    state.join_tools(&mut io, provider_ending.is_ok()).await;
    state.settle_tools(&mut io).await;
    drop(tool_drain);

    let outcome = state.settle_attempt(provider_ending).await;
    let diagnostics = state.diagnostics(&io.shared, discarded, post_terminal);
    state.report(outcome, diagnostics)
}

/// The validator and owner retain attempt facts until the last tool settles.
struct AttemptState<O> {
    attempt: PhysicalAttemptId,
    owner: O,
    validator: StreamValidator,
    nested: nested::NestedState,
    started_tools: BTreeMap<String, ToolCallId>,
    settled_tools: BTreeMap<String, ToolOutcome>,
    hosted_calls: BTreeMap<String, ToolCallId>,
    observed_calls: BTreeMap<String, ToolCallId>,
    calls: call_identity::CallIdentities,
    tools_started: usize,
    failure: Option<AttemptFailure>,
    finish: Option<FinishReason>,
    cancelled: Option<AttemptCancelCause>,
    owner_error: Option<OwnerError>,
    provider_failure: Option<ProviderFailureDetail>,
}

impl<O: AttemptOwner> AttemptState<O> {
    fn new(attempt: PhysicalAttemptId, owner: O) -> Self {
        Self {
            attempt,
            owner,
            validator: StreamValidator::new(),
            nested: nested::NestedState::default(),
            started_tools: BTreeMap::new(),
            settled_tools: BTreeMap::new(),
            hosted_calls: BTreeMap::new(),
            observed_calls: BTreeMap::new(),
            calls: call_identity::CallIdentities::default(),
            tools_started: 0,
            failure: None,
            finish: None,
            cancelled: None,
            owner_error: None,
            provider_failure: None,
        }
    }

    async fn open(&mut self) -> Result<(), StepOutcome> {
        // A refused start leaves no durable attempt and must open no reader.
        commit(
            &mut self.owner,
            DurableFact::AttemptStarted {
                attempt: self.attempt.clone(),
            },
        )
        .await
        .map_err(|error| StepOutcome::OwnerRejected { error })?;
        if self
            .validator
            .accept(&AttemptFragment::AttemptOpened)
            .is_err()
        {
            let failure = invalid_output("attempt validator refused to open");
            let _ = commit(
                &mut self.owner,
                DurableFact::AttemptFailed {
                    failure: failure.clone(),
                },
            )
            .await;
            return Err(StepOutcome::Failed { failure });
        }
        Ok(())
    }

    async fn read_provider<T: ToolRunner>(&mut self, io: &mut AttemptIo<T>) {
        loop {
            tokio::select! {
                biased;

                // Nested commits must acknowledge before their parent finishes.
                Some(request) = io.nested_rx.recv() => {
                    if let Err(error) = self.nested.handle(request, &mut self.owner, &self.observed_calls, io.tools.as_ref()).await {
                        self.owner_error = Some(error);
                        break;
                    }
                }

                // Tool terminals precede cancellation and new provider input.
                Some(ToolMessage::Terminal { call, outcome }) = io.tool_rx.recv() => {
                    if self.settled_tools.contains_key(call.as_str()) {
                        continue;
                    }
                    if let Err(error) = self.nested.close_parent(&mut self.owner, &call, io.tools.as_ref()).await {
                        self.owner_error = Some(error);
                        break;
                    }
                    self.settled_tools.insert(call.as_str().to_owned(), outcome.clone());
                    if let Err(error) = commit(&mut self.owner, DurableFact::ToolTerminal { call, outcome }).await {
                        self.owner_error = Some(error);
                        break;
                    }
                }

                _ = io.cancel_rx.changed() => {
                    if let Some(cause) = *io.cancel_rx.borrow() {
                        self.cancelled = Some(cause);
                        break;
                    }
                }

                fragment = io.fragment_rx.recv() => {
                    let Some(fragment) = fragment else {
                        // The reader can close after observing the Step's interrupt
                        // in the same poll as the channel becomes readable.
                        self.cancelled = (*io.cancel_rx.borrow())
                            .or_else(|| io.step.borrow().map(|by| AttemptCancelCause::Interrupted { by }));
                        break;
                    };
                    match self.apply_fragment(fragment, io).await {
                        Ok(true) => break,
                        Ok(false) => {}
                        Err(error) => {
                            self.owner_error = Some(error);
                            break;
                        }
                    }
                }
                else => break,
            }
        }
    }

    /// Returns whether the accepted fragment or validation failure ended input.
    async fn apply_fragment<T: ToolRunner>(
        &mut self,
        mut fragment: AttemptFragment,
        io: &mut AttemptIo<T>,
    ) -> Result<bool, OwnerError> {
        if let Some(call) = fragment.call() {
            let hosted = matches!(
                &fragment,
                AttemptFragment::ToolInputOpened {
                    execution: ToolExecution::ProviderHosted,
                    ..
                } | AttemptFragment::ToolCalled {
                    execution: ToolExecution::ProviderHosted,
                    ..
                } | AttemptFragment::HostedToolResult { .. }
                    | AttemptFragment::HostedToolFailed { .. }
            );
            let durable = self
                .calls
                .assign(call, hosted, &self.attempt, &mut self.owner)
                .await?;
            grapt_provider::replace_tool_call(&mut fragment, durable).map_err(|reason| {
                OwnerError {
                    reason: reason.into(),
                }
            })?;
        }
        let accepted = match self.validator.accept(&fragment) {
            Ok(accepted) => accepted,
            Err(violation) => {
                self.failure = Some(violation.attempt_failure());
                return Ok(true);
            }
        };
        if let Some(evidence) = accepted.ignored {
            if let Some(call) = ToolCallId::new(evidence.call.clone()) {
                self.owner.observe(Observation::IgnoredStraggler {
                    call,
                    kind: evidence.kind,
                });
            }
            return Ok(false);
        }
        let hosted_terminal = self.capture_hosted_terminal(&fragment)?;
        self.record_provider_terminal(&fragment);
        let launch = match self.prepare_tool(&fragment) {
            Ok(launch) => launch,
            Err(failure) => {
                self.failure = Some(failure);
                return Ok(true);
            }
        };

        // A refused fact stops before any effect or in-memory terminal.
        commit(
            &mut self.owner,
            DurableFact::Fragment {
                fragment: Box::new(fragment),
            },
        )
        .await?;
        if let Some((call, outcome)) = hosted_terminal {
            if !self.settled_tools.contains_key(call.as_str()) {
                let key = call.as_str().to_owned();
                commit(
                    &mut self.owner,
                    DurableFact::ToolTerminal {
                        call,
                        outcome: outcome.clone(),
                    },
                )
                .await?;
                self.settled_tools.insert(key, outcome);
            }
        }
        if let Some(tool) = launch {
            self.started_tools
                .insert(tool.call.as_str().to_owned(), tool.call.clone());
            self.tools_started += 1;
            let nested = if io.tools.is_composition(&tool.name) {
                self.nested.register(tool.call.clone());
                Some(io.nested_tools(&tool.call, &self.attempt))
            } else {
                None
            };
            io.spawn_local(&self.attempt, tool, nested);
        }
        Ok(accepted.terminal)
    }

    fn capture_hosted_terminal(
        &mut self,
        fragment: &AttemptFragment,
    ) -> Result<Option<(ToolCallId, ToolOutcome)>, OwnerError> {
        match fragment {
            AttemptFragment::HostedToolResult { call, result, .. } => {
                let output = self.owner.capture_hosted_output(result)?;
                Ok(Some((
                    call.clone(),
                    ToolOutcome::Completed {
                        output: Some(output),
                    },
                )))
            }
            AttemptFragment::HostedToolFailed { call, error, .. } => {
                let output = self.owner.capture_hosted_output(error)?;
                Ok(Some((
                    call.clone(),
                    ToolOutcome::Failed {
                        reason: ToolFailureReason::EffectFailed,
                        detail: Some(output),
                    },
                )))
            }
            _ => Ok(None),
        }
    }

    fn record_provider_terminal(&mut self, fragment: &AttemptFragment) {
        if let AttemptFragment::ProviderTerminal { finish: reason, .. } = fragment {
            self.finish = Some(*reason);
        }
        if let AttemptFragment::ProviderFailure {
            class,
            classification,
            diagnostic,
            message,
            ..
        } = fragment
        {
            // The typed class travels in the REASON now. It
            // used to be flattened into the diagnostic as a
            // `{class:?}` Debug string, so the one datum the
            // driver needed was recoverable only by parsing
            // prose.
            self.failure = Some(
                AttemptFailure::new(
                    AttemptTerminalReason::ProviderFailure {
                        class: class.to_terminal(),
                    },
                    message.clone(),
                )
                .with_usage_diagnostic(*diagnostic)
                .with_limit_reset(match classification {
                    Some(grapt_provider::FailureClassification::UsageLimit { reset }) => *reset,
                    _ => None,
                }),
            );
            self.provider_failure = Some(ProviderFailureDetail {
                class: class.clone(),
                classification: *classification,
            });
        }
    }

    fn prepare_tool(
        &mut self,
        fragment: &AttemptFragment,
    ) -> Result<Option<LocalTool>, AttemptFailure> {
        let AttemptFragment::ToolCalled {
            call,
            tool,
            input,
            execution,
            ..
        } = fragment
        else {
            return Ok(None);
        };
        if self.nested.contains(call) {
            return Err(invalid_output(
                "provider call collides with a nested call identity",
            ));
        }
        let key = call.as_str().to_owned();
        if !self.observed_calls.contains_key(&key) {
            if self.observed_calls.len() >= ATTEMPT_TOOL_CALL_LIMIT {
                return Err(invalid_output(format!(
                    "attempt exceeded the {ATTEMPT_TOOL_CALL_LIMIT}-call tool limit"
                )));
            }
            self.observed_calls.insert(key, call.clone());
        }
        match execution {
            ToolExecution::Local => {
                let input = BoundedToolInput::new(input.as_bytes().to_vec())
                    .map_err(|error| invalid_output(error.to_string()))?;
                Ok(Some(LocalTool {
                    call: call.clone(),
                    name: tool.clone(),
                    input,
                }))
            }
            ToolExecution::ProviderHosted => {
                self.hosted_calls
                    .insert(call.as_str().to_owned(), call.clone());
                Ok(None)
            }
        }
    }

    async fn join_reader<T: ToolRunner>(
        &mut self,
        io: &mut AttemptIo<T>,
        reader_task: OwnedTask,
        provider_ending: &mut Result<FinishReason, AttemptFailure>,
    ) -> (usize, usize, Option<grapt_types::timing::TimingContext>) {
        let refused = self.owner_error.is_some();
        // Abort before the reader join yields: a failed attempt must not run an
        // effect if approval arrives during cleanup. Do not publish an interrupt
        // or watchdog cause for a provider failure.
        // Every fragment already queued after a clean terminal is a violation.
        // Detect it synchronously; the later drain retains the exact count.
        let queued_violation = provider_ending.is_ok() && !io.fragment_rx.is_empty();
        if self.cancelled.is_some() || refused || provider_ending.is_err() || queued_violation {
            self.nested.stop_admission();
            io.tasks.abort_all();
        }

        if let Some(cause) = self.cancelled {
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
            } else if self.cancelled.is_some() {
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

    async fn join_tools<T: ToolRunner>(&mut self, io: &mut AttemptIo<T>, provider_ended: bool) {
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

                Some(request) = io.nested_rx.recv(), if self.owner_error.is_none() => {
                    if let Err(error) = self.nested.handle(request, &mut self.owner, &self.observed_calls, io.tools.as_ref()).await {
                        self.owner_error = Some(error);
                        self.nested.stop_admission();
                        io.tasks.abort_all();
                    }
                }

                Some(ToolMessage::Terminal { call, outcome }) = io.tool_rx.recv(), if self.owner_error.is_none() => {
                    if self.settled_tools.contains_key(call.as_str()) {
                        continue;
                    }
                    if let Err(error) = self.nested.close_parent(&mut self.owner, &call, io.tools.as_ref()).await {
                        self.owner_error = Some(error);
                        self.nested.stop_admission();
                        io.tasks.abort_all();
                        continue;
                    }
                    self.settled_tools.insert(call.as_str().to_owned(), outcome.clone());
                    if let Err(error) = commit(&mut self.owner, DurableFact::ToolTerminal { call, outcome }).await {
                        self.owner_error = Some(error);
                        io.tasks.abort_all();
                    }
                }

                _ = io.cancel_rx.changed(), if self.cancelled.is_none() && self.owner_error.is_none() && provider_ended => {
                    if let Some(cause) = *io.cancel_rx.borrow() {
                        self.cancelled = Some(cause);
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

    async fn settle_tools<T: ToolRunner>(&mut self, io: &mut AttemptIo<T>) {
        let effects_settled =
            tokio::time::timeout(Duration::from_secs(2), io.tools.settle_attempt())
                .await
                .unwrap_or(false);
        self.drain_and_close_nested(&mut io.nested_rx, io.tools.as_ref())
            .await;

        // Anything that landed after the last task joined.
        while let Ok(ToolMessage::Terminal { call, outcome }) = io.tool_rx.try_recv() {
            if self.settled_tools.contains_key(call.as_str()) {
                continue;
            }
            self.settled_tools
                .insert(call.as_str().to_owned(), outcome.clone());
            if self.owner_error.is_none() {
                if let Err(error) =
                    commit(&mut self.owner, DurableFact::ToolTerminal { call, outcome }).await
                {
                    self.owner_error = Some(error);
                }
            }
        }

        // Classify anything that produced no terminal message as aborted, never as
        // success.
        for (key, call) in self.unsettled(&self.started_tools) {
            let known_unexecuted = io.tools.known_unexecuted(&call);
            let outcome = unsettled_tool_outcome(
                &mut self.owner,
                effects_settled,
                self.cancelled,
                known_unexecuted,
            );
            self.settled_tools.insert(key, outcome.clone());
            if self.owner_error.is_none() {
                if let Err(error) =
                    commit(&mut self.owner, DurableFact::ToolTerminal { call, outcome }).await
                {
                    self.owner_error = Some(error);
                }
            }
        }
        for (key, call) in self.unsettled(&self.hosted_calls) {
            self.settled_tools.insert(key, ToolOutcome::ResultMissing);
            if self.owner_error.is_none() {
                if let Err(error) = commit(
                    &mut self.owner,
                    DurableFact::ToolTerminal {
                        call,
                        outcome: ToolOutcome::ResultMissing,
                    },
                )
                .await
                {
                    self.owner_error = Some(error);
                }
            }
        }
    }

    /// The calls in `calls` with no settled terminal, owned so no borrow of
    /// the attempt's maps crosses a commit.
    fn unsettled(&self, calls: &BTreeMap<String, ToolCallId>) -> Vec<(String, ToolCallId)> {
        calls
            .iter()
            .filter(|(key, _)| !self.settled_tools.contains_key(key.as_str()))
            .map(|(key, call)| (key.clone(), call.clone()))
            .collect()
    }

    async fn drain_and_close_nested(
        &mut self,
        nested_rx: &mut mpsc::Receiver<nested::NestedRequest>,
        tools: &dyn ToolRunner,
    ) {
        self.nested.stop_admission();
        while let Ok(request) = nested_rx.try_recv() {
            if self.owner_error.is_none() {
                if let Err(error) = self
                    .nested
                    .handle(request, &mut self.owner, &self.observed_calls, tools)
                    .await
                {
                    self.owner_error = Some(error);
                }
            }
        }
        if self.owner_error.is_none() {
            if let Err(error) = self.nested.close_all(&mut self.owner, tools).await {
                self.owner_error = Some(error);
            }
        }
    }

    fn diagnostics(
        &self,
        shared: &SharedDiagnostics,
        discarded: usize,
        post_terminal: usize,
    ) -> Diagnostics {
        Diagnostics {
            provider_high_water: shared.provider_high_water.load(Ordering::Relaxed),
            provider_contention_events: shared.provider_contention_events.load(Ordering::Relaxed),
            provider_fragments_coalesced: shared
                .provider_fragments_coalesced
                .load(Ordering::Relaxed),
            producer_wait: Duration::from_nanos(shared.producer_wait_nanos.load(Ordering::Relaxed)),
            tools_started: self.tools_started,
            tools_peak_concurrent: shared.tools_peak_concurrent.load(Ordering::Relaxed),
            tool_permit_waits: shared.tool_permit_waits.load(Ordering::Relaxed),
            discarded_on_cancel: discarded,
            post_terminal_fragments: post_terminal,
            visible_output: self.validator.visible_output() || self.owner.committed_output(),
            cancelled: self.cancelled.is_some(),
        }
    }

    fn report(self, outcome: StepOutcome, diagnostics: Diagnostics) -> (O, AttemptReport) {
        (
            self.owner,
            AttemptReport {
                attempt: self.attempt,
                outcome,
                diagnostics,
                provider_failure: self.provider_failure,
            },
        )
    }
}

fn invalid_output(message: impl Into<grapt_provider::BoundedDetail>) -> AttemptFailure {
    AttemptFailure::new(
        AttemptTerminalReason::ProviderFailure {
            class: TerminalClass::InvalidProviderOutput,
        },
        message,
    )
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
            grapt_diagnostics::report(format!(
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
            Some(AttemptCancelCause::NoProgress | AttemptCancelCause::ProviderDeadline) => {
                cancelled_tool_outcome(InterruptionSource::ManagedShutdown)
            }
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

#[cfg(test)]
mod tests;
