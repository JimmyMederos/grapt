mod call_identity;
mod ending;
mod settlement;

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
use std::{collections::BTreeMap, future::Future, sync::Arc};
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

    let calls_settled = state
        .calls
        .values()
        .all(|phase| *phase == CallPhase::Settled);
    let mut provider_ending = state.provider_ending();
    let (discarded, post_terminal, timing) = state
        .join_reader(&mut io, reader_task, &mut provider_ending)
        .await;
    let tool_drain = timing
        .as_ref()
        .map(|context| context.span(grapt_types::timing::TimingStage::ToolDrain));
    // No more calls can start. Release reservations for incomplete inputs
    // after the non-clean exit path has stopped admission and aborted tools.
    io.finish_inputs();
    state.join_tools(&mut io, provider_ending.is_ok()).await;
    state.settle_tools(&mut io).await;
    drop(tool_drain);

    let outcome = state.settle_attempt(provider_ending).await;
    let diagnostics = state.diagnostics(&io.shared, discarded, post_terminal, calls_settled);
    state.report(outcome, diagnostics)
}

/// The validator and owner retain attempt facts until the last tool settles.
struct AttemptState<O> {
    attempt: PhysicalAttemptId,
    owner: O,
    validator: StreamValidator,
    nested: nested::NestedState,
    /// Every provider tool call this attempt has seen, each carried through
    /// its phases. The parallel maps this replaces — one per facet of a
    /// call's life — could disagree: a call listed as started AND hosted, or
    /// settled in one map while another still owed it a terminal. One entry
    /// per call makes that unrepresentable.
    calls: BTreeMap<ToolCallId, CallPhase>,
    identities: call_identity::CallIdentities,
    tools_started: usize,
    settled_local_calls: usize,
    /// The typed detail of a `ProviderFailure` the stream carried, if any.
    /// It survives every ending on purpose: an interrupt or an owner refusal
    /// after a provider failure still reports the failure's class to the
    /// Step driver, which needs it to decide what happens next.
    provider_failure: Option<ProviderFailureDetail>,
    /// The one fact that ends this attempt, once known. See [`Ending`].
    ending: Ending,
}

/// The one fact that ends an attempt.
///
/// The parallel `Option`s this replaces — a failure, a finish, a
/// cancellation, an owner refusal — could all be `Some` at once, and every
/// reader re-derived which one won. Here exactly one ending is held, and
/// the transitions state the precedence once: an owner refusal outranks a
/// cancellation, which outranks the stream's own terminal. A refusal does
/// not erase an interrupt already observed: it is carried inside the
/// refusal, so the report still names the cancellation.
#[derive(Debug)]
enum Ending {
    /// Nothing terminal has been observed; the stream is still live.
    Streaming,
    /// The provider named a clean finish.
    Finished(FinishReason),
    /// The stream failed: a `ProviderFailure`, or a fragment the validator
    /// or the driver itself refused.
    Failed(AttemptFailure),
    /// A cancellation was observed; it outranks the stream's own terminal.
    Cancelled(AttemptCancelCause),
    /// The durable owner refused a fact; it outranks everything. The
    /// cancellation observed before the refusal rides along: the attempt
    /// stops on the refusal, but the interrupt stays a fact.
    Refused {
        error: OwnerError,
        cancelled: Option<AttemptCancelCause>,
    },
}

impl Ending {
    /// The provider named a clean finish. Recorded while the stream is
    /// live; the read loop ends at the first stream terminal, so this never
    /// displaces a cancellation or a refusal in practice.
    fn finish(&mut self, reason: FinishReason) {
        *self = Self::Finished(reason);
    }

    /// The stream failed. Recorded while the stream is live, like
    /// [`Self::finish`].
    fn fail(&mut self, failure: AttemptFailure) {
        *self = Self::Failed(failure);
    }

    /// A cancellation was observed. It outranks the stream's ending; an
    /// owner refusal keeps its seat, but the interrupt is still recorded
    /// inside it.
    fn cancel(&mut self, cause: AttemptCancelCause) {
        match self {
            Self::Refused { cancelled, .. } => *cancelled = Some(cause),
            Self::Streaming | Self::Finished(_) | Self::Failed(_) | Self::Cancelled(_) => {
                *self = Self::Cancelled(cause)
            }
        }
    }

    /// The durable owner refused a fact: recorded over everything, because
    /// the attempt stops rather than proceeding on unwritten state. An
    /// interrupt observed before the refusal is carried into the refusal.
    fn refuse(&mut self, error: OwnerError) {
        let cancelled = match self {
            Self::Cancelled(cause) => Some(*cause),
            Self::Refused { cancelled, .. } => *cancelled,
            Self::Streaming | Self::Finished(_) | Self::Failed(_) => None,
        };
        *self = Self::Refused { error, cancelled };
    }

    /// The cancellation's cause, when an interrupt was observed: as the
    /// ending itself, or carried inside a refusal.
    fn cause(&self) -> Option<AttemptCancelCause> {
        match self {
            Self::Cancelled(cause) => Some(*cause),
            Self::Refused { cancelled, .. } => *cancelled,
            Self::Streaming | Self::Finished(_) | Self::Failed(_) => None,
        }
    }

    /// Whether an interrupt was observed, whether or not a later refusal
    /// took the ending's seat.
    fn is_cancelled(&self) -> bool {
        match self {
            Self::Cancelled(_) => true,
            Self::Refused { cancelled, .. } => cancelled.is_some(),
            Self::Streaming | Self::Finished(_) | Self::Failed(_) => false,
        }
    }

    fn is_refused(&self) -> bool {
        matches!(self, Self::Refused { .. })
    }
}

/// One provider tool call's life in this attempt: seen, then launched or
/// hosted, then settled. The four parallel maps this replaces could list a
/// call in more than one facet at once; one entry carried through its
/// phases cannot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallPhase {
    /// Seen in the provider stream; not yet launched or hosted.
    Observed,
    /// A local tool was launched; its terminal has not committed.
    Started,
    /// Provider-hosted; its result has not committed.
    Hosted,
    /// Its terminal committed.
    Settled,
}

impl<O: AttemptOwner> AttemptState<O> {
    fn new(attempt: PhysicalAttemptId, owner: O) -> Self {
        Self {
            attempt,
            owner,
            validator: StreamValidator::new(),
            nested: nested::NestedState::default(),
            calls: BTreeMap::new(),
            identities: call_identity::CallIdentities::default(),
            tools_started: 0,
            settled_local_calls: 0,
            provider_failure: None,
            ending: Ending::Streaming,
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
        let heartbeats = self.owner.heartbeats();
        loop {
            tokio::select! {
                biased;

                // Nested commits must acknowledge before their parent finishes.
                Some(request) = io.nested_rx.recv() => {
                    if let Err(error) = self.nested.handle(request, &mut self.owner, |call| self.calls.contains_key(call), io.tools.as_ref()).await {
                        self.ending.refuse(error);
                        break;
                    }
                }

                // Tool terminals precede cancellation and new provider input.
                Some(ToolMessage::Terminal { call, outcome }) = io.tool_rx.recv() => {
                    if matches!(self.calls.get(&call), Some(CallPhase::Settled)) {
                        continue;
                    }
                    if let Err(error) = self.nested.close_parent(&mut self.owner, &call, io.tools.as_ref()).await {
                        self.ending.refuse(error);
                        break;
                    }
                    if let Err(error) = commit(&mut self.owner, DurableFact::ToolTerminal { call: call.clone(), outcome }).await {
                        self.ending.refuse(error);
                        break;
                    }
                    self.calls.insert(call, CallPhase::Settled);
                    self.settled_local_calls += 1;
                }

                _ = io.cancel_rx.changed() => {
                    if let Some(cause) = *io.cancel_rx.borrow() {
                        self.ending.cancel(cause);
                        break;
                    }
                }

                fragment = io.fragment_rx.recv() => {
                    let Some(fragment) = fragment else {
                        // The reader can close after observing the Step's interrupt
                        // in the same poll as the channel becomes readable.
                        if let Some(cause) = (*io.cancel_rx.borrow())
                            .or_else(|| io.step.borrow().map(|by| AttemptCancelCause::Interrupted { by }))
                        {
                            self.ending.cancel(cause);
                        }
                        break;
                    };
                    match self.apply_fragment(fragment, io).await {
                        Ok(true) => break,
                        Ok(false) => {}
                        Err(error) => {
                            self.ending.refuse(error);
                            break;
                        }
                    }
                }

                // Last, so a keep-alive never delays a fact or a cancellation.
                () = async {
                    match &heartbeats {
                        Some(heartbeats) => heartbeats.notified().await,
                        None => std::future::pending().await,
                    }
                } => self.owner.observe(Observation::ProviderHeartbeat),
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
        let replayed = matches!(&fragment,
            AttemptFragment::ToolCalled { call, tool, input, execution: ToolExecution::Local, .. }
            if self.owner.replayed_local_call(call, tool, input));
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
                .identities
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
                self.ending.fail(violation.attempt_failure());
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
        io.observe_input(&fragment);
        let hosted_terminal = self.capture_hosted_terminal(&fragment)?;
        self.record_provider_terminal(&fragment);
        let launch = match self.prepare_tool(&fragment) {
            Ok(launch) => launch,
            Err(failure) => {
                self.ending.fail(failure);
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
            if !matches!(self.calls.get(&call), Some(CallPhase::Settled)) {
                let settled = call.clone();
                commit(&mut self.owner, DurableFact::ToolTerminal { call, outcome }).await?;
                self.calls.insert(settled, CallPhase::Settled);
            }
        }
        if let Some(tool) = launch {
            if replayed {
                self.settle_replay(tool.call).await?;
                return Ok(false);
            }
            self.calls.insert(tool.call.clone(), CallPhase::Started);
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

    /// The renamed call is already committed. Pair it with its own readable
    /// terminal through the ordinary artifact and settlement boundaries.
    async fn settle_replay(&mut self, call: ToolCallId) -> Result<(), OwnerError> {
        let output = self.owner.capture_hosted_output(
            "Not run again: identical call already settled before the stream disconnected.",
        )?;
        let terminal = DurableFact::ToolTerminal {
            call: call.clone(),
            outcome: ToolOutcome::Completed {
                output: Some(output),
            },
        };
        commit(&mut self.owner, terminal).await?;
        self.calls.insert(call, CallPhase::Settled);
        self.settled_local_calls += 1;
        Ok(())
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
            self.ending.finish(*reason);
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
            self.ending.fail(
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
        if !self.calls.contains_key(call) {
            if self.calls.len() >= ATTEMPT_TOOL_CALL_LIMIT {
                return Err(invalid_output(format!(
                    "attempt exceeded the {ATTEMPT_TOOL_CALL_LIMIT}-call tool limit"
                )));
            }
            self.calls.insert(call.clone(), CallPhase::Observed);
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
                self.calls.insert(call.clone(), CallPhase::Hosted);
                Ok(None)
            }
        }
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

#[cfg(test)]
mod tests;
