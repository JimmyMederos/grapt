//! What a plan leaves of the request it sent last: with its turn while that
//! runs, then with its Session for as long as a command it started does.
use std::sync::Arc;

use grapt_provider::ProtocolFamily;
use grapt_types::{ClockAuthority, SessionId};

use super::ProductPlan;
use crate::background_shell::{KeptPrompt, ParkedShells, TurnPrompt};

pub(crate) struct Parking {
    pub(crate) session: SessionId,
    pub(crate) shells: Arc<ParkedShells>,
    pub(crate) turn: TurnPrompt,
    pub(crate) spend: grapt_runtime::SpendBudgetScope,
    pub(crate) clock: Arc<dyn ClockAuthority + Send + Sync>,
}

impl ProductPlan {
    pub(crate) fn with_parking(mut self, parking: Option<Parking>) -> Self {
        self.parking = parking;
        self
    }

    /// The planned request is sent now. Only Anthropic's own route is told how
    /// long to keep its conversation cached.
    pub(super) fn hold_prompt(&self, sent: grapt_runtime::SentRequest) {
        let (Some(parking), Some(fingerprint)) = (&self.parking, sent.fingerprint) else {
            return;
        };
        if self.route.family == ProtocolFamily::AnthropicMessages {
            parking.turn.set(KeptPrompt::sent(
                self.admission.diagnosis.clone(),
                (fingerprint, sent.usage),
                self.conversation_cache,
                parking.spend.active(),
                parking.clock.now().as_millis(),
            ));
        }
    }

    /// The next request reads the prompt itself, so no other may be out.
    pub(super) fn drop_prompt(&self) {
        if let Some(parking) = &self.parking {
            drop(parking.turn.take());
        }
    }

    /// Leave the last answered request with the parked Session.
    pub(super) fn leave_prompt(&self) {
        let Some(parking) = &self.parking else {
            return;
        };
        let Some(prompt) = parking.turn.take() else {
            return;
        };
        let answered = self.admission.diagnosis.send_outcome().answered();
        if !answered || !parking.shells.holds(&parking.session) {
            return;
        }
        if let Some(prompt) = prompt.outliving_its_turn() {
            parking.shells.keep(&parking.session, prompt);
        }
    }
}
