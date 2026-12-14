//! Command results on their way to the next view: each moves here from the
//! holder that produced it as soon as its command is handled.
use super::view::{Outcome, Settled};
use super::{commands, first_prompt, followups, CommandId};

/// The backend's side: results move here from the holders that produce them
/// as soon as each command is handled, so a later one cannot replace them.
/// Each holder carries the command that started its work, and keeps it
/// through intermediate states until the work settles.
#[derive(Default)]
pub(super) struct Ledger {
    settled: Vec<Settled>,
}

impl Ledger {
    /// Move every settled result out of its holder, with its own origin.
    pub(super) fn collect(
        &mut self,
        submissions: &mut first_prompt::Submissions,
        followups: &mut followups::Submissions,
        model_result: &mut Option<(CommandId, bool)>,
    ) {
        if let Some((id, custody)) = followups.result.take() {
            self.push(id, Outcome::Followup(custody));
        }
        if let Some((id, settlement)) = submissions.image_result.take() {
            self.push(id, Outcome::Image(settlement));
        }
        if let Some((id, (text, accepted, human))) = submissions.outcome.take() {
            self.push(id, Outcome::Submission(text, accepted, human));
        }
        if let Some((id, done)) = submissions.command.take() {
            self.push(id, Outcome::Command(Box::new(done)));
        }
        if let Some((id, accepted)) = model_result.take() {
            self.push(id, Outcome::Model(accepted));
        }
    }

    fn push(&mut self, id: CommandId, outcome: Outcome) {
        self.settled.push(Settled { id, outcome });
    }

    /// Settle a command whose result did not pass through a holder.
    pub(super) fn settle(&mut self, id: CommandId, outcome: Outcome) {
        self.push(id, outcome);
    }

    /// Completions waiting for the next view, which a later selection may
    /// still reshape before publication.
    pub(super) fn completions(&mut self) -> impl Iterator<Item = &mut commands::Completion> {
        self.settled
            .iter_mut()
            .filter_map(|settled| match &mut settled.outcome {
                Outcome::Command(done) => Some(&mut **done),
                _ => None,
            })
    }

    pub(super) fn take(&mut self) -> Vec<Settled> {
        std::mem::take(&mut self.settled)
    }
}
