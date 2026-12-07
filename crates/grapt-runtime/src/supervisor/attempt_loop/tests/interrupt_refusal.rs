//! An observed interrupt survives a later durable refusal: the report must
//! still name the cancellation, and the aborted tool's classification must
//! still carry the interrupt, never an unknown effect.

use super::*;
use crate::owner::{AttemptOwner, Observation, OwnerError, ToolOutcome};
use grapt_types::InterruptionSource;

const REFUSAL: &str = "the store refused the tool terminal";

/// Refuses every durable tool terminal, recording what it refused.
struct RefusingToolTerminals {
    refused: Vec<DurableFact>,
}

impl AttemptOwner for RefusingToolTerminals {
    async fn commit(&mut self, fact: DurableFact) -> Result<(), OwnerError> {
        if matches!(fact, DurableFact::ToolTerminal { .. }) {
            self.refused.push(fact);
            return Err(OwnerError {
                reason: REFUSAL.to_owned(),
            });
        }
        Ok(())
    }
    fn notify(&mut self, _fact: &DurableFact) {}
    fn observe(&mut self, _observation: Observation) {}
}

/// Delivers one tool call, then publishes the Step's interrupt and closes:
/// the publish lands before the channel closes in this reader's one poll, so
/// the loop observes the interrupt on the reader-closure path with no race
/// against the tool task, which the abort retires before it is ever polled.
struct InterruptingReader {
    fragments: std::vec::IntoIter<AttemptFragment>,
    step_tx: watch::Sender<Option<InterruptionSource>>,
    published: bool,
}

impl ProviderReader for InterruptingReader {
    async fn next(&mut self) -> Option<AttemptFragment> {
        let fragment = self.fragments.next();
        if fragment.is_none() && !self.published {
            self.published = true;
            let _ = self.step_tx.send(Some(InterruptionSource::User));
        }
        fragment
    }
}

#[tokio::test]
async fn an_observed_interrupt_survives_a_refused_tool_terminal() {
    let call = call_named("call_interrupted");
    let script = vec![tool_call(call, "slow", ToolExecution::Local)];
    let (step_tx, step_rx) = watch::channel(None);
    let (cancel_tx, cancel_rx) = watch::channel(None);
    let (owner, report) = run_attempt(
        attempt("att_interrupt_then_refusal"),
        move || InterruptingReader {
            fragments: script.into_iter(),
            step_tx: step_tx.clone(),
            published: false,
        },
        Arc::new(NeverReturningTools),
        RefusingToolTerminals {
            refused: Vec::new(),
        },
        cancel_tx,
        cancel_rx,
        DrainResidency::new().token(),
        step_rx,
    )
    .await;

    let StepOutcome::OwnerRejected { error } = report.outcome else {
        panic!("only a refusal may settle this attempt")
    };
    assert_eq!(error.reason, REFUSAL, "the refusal is named exactly");
    assert!(
        report.diagnostics.cancelled,
        "the observed interrupt must survive the refusal"
    );
    assert_eq!(report.diagnostics.tools_started, 1);
    let refused: Vec<_> = owner
        .refused
        .iter()
        .filter_map(|fact| match fact {
            DurableFact::ToolTerminal { outcome, .. } => Some(outcome),
            _ => None,
        })
        .collect();
    assert_eq!(
        refused,
        [&ToolOutcome::Cancelled {
            by: InterruptionSource::User
        }]
        .as_slice()
    );
}
