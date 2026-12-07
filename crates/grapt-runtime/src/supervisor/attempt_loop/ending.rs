//! Classify provider exits and commit the physical attempt's terminal fact.
use super::AttemptState;
use crate::{
    owner::{AttemptOwner, DurableFact},
    supervisor::{commit, AttemptCancelCause, StepOutcome},
};
use grapt_provider::{AttemptFailure, FinishReason, NormalizedFinish};
use grapt_types::{AttemptTerminalReason, ProviderFailureClass as TerminalClass};

impl<O: AttemptOwner> AttemptState<O> {
    pub(super) fn provider_ending(&mut self) -> Result<FinishReason, AttemptFailure> {
        match self.failure.take() {
            Some(failure) => Err(failure),
            None => match self.finish {
                Some(finish) => match finish.normalize() {
                    NormalizedFinish::Completed { .. } => Ok(finish),
                    NormalizedFinish::Failed { class } => Err(AttemptFailure::new(
                        AttemptTerminalReason::ProviderFailure { class },
                        format!(
                            "provider finish {finish:?} is a failure wearing a terminal's shape"
                        ),
                    )),
                },
                None => Err(AttemptFailure::new(
                    AttemptTerminalReason::ProviderFailure {
                        class: TerminalClass::InvalidProviderOutput,
                    },
                    "reader completed with no ProviderTerminal or ProviderFailure",
                )),
            },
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
        if let Some(error) = self.owner_error.take() {
            StepOutcome::OwnerRejected { error }
        } else {
            let (fact, outcome) = if let Some(cause) = self.cancelled {
                // THE SPLIT. A watchdog cancel is not an interruption: nobody
                // interrupted anything, the stream stalled. Settling both as
                // `aborted` — which is what the string carrier did — made a hung
                // provider indistinguishable from a user pressing stop.
                let failure = match cause {
                    AttemptCancelCause::Interrupted { by } => AttemptFailure::new(
                        AttemptTerminalReason::Interrupted { by },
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
                        "the provider attempt reached its overall time limit",
                    ),
                };
                (
                    DurableFact::AttemptFailed {
                        failure: failure.clone(),
                    },
                    StepOutcome::Failed { failure },
                )
            } else {
                match provider_ending {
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
                }
            };
            match commit(&mut self.owner, fact).await {
                Ok(()) => outcome,
                Err(error) => StepOutcome::OwnerRejected { error },
            }
        }
    }
}
