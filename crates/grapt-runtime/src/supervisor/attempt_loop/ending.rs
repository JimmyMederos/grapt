//! Classify provider exits and commit the physical attempt's terminal fact.
use super::{AttemptState, Ending};
use crate::{
    owner::{AttemptOwner, DurableFact},
    supervisor::{commit, AttemptCancelCause, StepOutcome},
};
use grapt_provider::{AttemptFailure, FinishReason, NormalizedFinish};
use grapt_types::{AttemptTerminalReason, ProviderFailureClass as TerminalClass};

impl<O: AttemptOwner> AttemptState<O> {
    pub(super) fn provider_ending(&self) -> Result<FinishReason, AttemptFailure> {
        match &self.ending {
            Ending::Failed(failure) => Err(failure.clone()),
            Ending::Finished(finish) => match finish.normalize() {
                NormalizedFinish::Completed { .. } => Ok(*finish),
                NormalizedFinish::Failed { class } => Err(AttemptFailure::new(
                    AttemptTerminalReason::ProviderFailure { class },
                    format!("provider finish {finish:?} is a failure wearing a terminal's shape"),
                )),
            },
            // The stream named no terminal: the reader completed without
            // one, or an outside force ended the attempt first. A
            // cancellation or an owner refusal settles the attempt before
            // this Err is ever committed.
            Ending::Streaming | Ending::Cancelled(_) | Ending::Refused { .. } => {
                Err(AttemptFailure::new(
                    AttemptTerminalReason::ProviderFailure {
                        class: TerminalClass::InvalidProviderOutput,
                    },
                    "reader completed with no ProviderTerminal or ProviderFailure",
                ))
            }
        }
    }

    pub(super) async fn settle_attempt(
        &mut self,
        provider_ending: Result<FinishReason, AttemptFailure>,
    ) -> StepOutcome {
        // Exactly one ATTEMPT terminal, after every tool terminal — unless the
        // owner is refusing facts, in which case writing one would be a lie. The
        // single Step terminal belongs to the Step driver: a Step that retries has
        // several attempts but still only one Step terminal.
        //
        // The precedence is the ending's own: a refusal was recorded over
        // whatever the stream or a cancellation had reached, so it settles
        // first and commits nothing.
        let (fact, outcome) = match &self.ending {
            Ending::Refused { error, .. } => {
                return StepOutcome::OwnerRejected {
                    error: error.clone(),
                };
            }
            // THE SPLIT. A watchdog cancel is not an interruption: nobody
            // interrupted anything, the stream stalled. Settling both as
            // `aborted` — which is what the string carrier did — made a hung
            // provider indistinguishable from a user pressing stop.
            Ending::Cancelled(cause) => {
                let failure = match cause {
                    AttemptCancelCause::Interrupted { by } => AttemptFailure::new(
                        AttemptTerminalReason::Interrupted { by: *by },
                        "attempt interrupted",
                    ),
                    AttemptCancelCause::NoProgress => AttemptFailure::new(
                        AttemptTerminalReason::ProviderFailure {
                            class: TerminalClass::NoProgressTimeout,
                        },
                        "no progress within the step's no-progress timeout",
                    ),
                    AttemptCancelCause::ProviderDeadline => AttemptFailure::new(
                        AttemptTerminalReason::ProviderFailure {
                            class: TerminalClass::NoProgressTimeout,
                        },
                        "the provider sent no model output within the attempt's time limit; \
                         send the prompt again or choose another model",
                    ),
                    AttemptCancelCause::AttemptDeadline => AttemptFailure::new(
                        AttemptTerminalReason::ProviderFailure {
                            class: TerminalClass::NoProgressTimeout,
                        },
                        "the provider did not finish within the attempt's overall time limit; \
                         send the prompt again or choose another model",
                    ),
                };
                (
                    DurableFact::AttemptFailed {
                        failure: failure.clone(),
                    },
                    StepOutcome::Failed { failure },
                )
            }
            // The stream's own ending, already resolved into
            // `provider_ending` — and possibly overwritten there by fragments
            // that arrived after the provider terminal.
            Ending::Streaming | Ending::Finished(_) | Ending::Failed(_) => match provider_ending {
                Err(failure) => (
                    DurableFact::AttemptFailed {
                        failure: failure.clone(),
                    },
                    StepOutcome::Failed { failure },
                ),
                Ok(finish) => (
                    DurableFact::AttemptEnded { finish },
                    StepOutcome::Ended { finish },
                ),
            },
        };
        match commit(&mut self.owner, fact).await {
            Ok(()) => outcome,
            Err(error) => StepOutcome::OwnerRejected { error },
        }
    }
}
