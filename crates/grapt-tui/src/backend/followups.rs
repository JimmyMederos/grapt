//! Queue admission shares Client's existing stable input identity and retry owner.
use super::{delivery::Followup, CommandId};
use crate::followups::{Custody, Request};
use grapt_client::{wire::SessionWireId, Client, ClientError, Connection};

#[derive(Default)]
pub(super) struct Submissions {
    /// An unconfirmed follow-up keeps the command that sent it until it
    /// settles.
    retry: Option<(SessionWireId, CommandId)>,
    pub result: Option<(CommandId, Custody)>,
}

impl Submissions {
    /// Why `request` cannot be sent now, settled refused for `origin`; none
    /// when the lane may send it.
    pub fn refuse<C: Connection>(
        &mut self,
        client: &Client<C>,
        request: &Request,
        (ready, origin): (bool, CommandId),
    ) -> Option<ClientError> {
        let refusal = if !ready || client.selected() != Some(&request.session) {
            ClientError::NotOffered {
                what: "Session changed or is not ready; queued follow-up kept",
            }
        } else if client.has_unconfirmed_prompt() {
            ClientError::UnconfirmedEdit
        } else {
            return None;
        };
        self.result = Some((origin, Custody::Refused));
        Some(refusal)
    }

    /// Settle a follow-up the lane sent: an unconfirmed one keeps its
    /// command until a later read confirms it. Also returns its Session if
    /// the follow-up may have started work there.
    pub fn settled<C: Connection>(
        &mut self,
        client: &Client<C>,
        Followup {
            origin,
            session,
            result,
        }: Followup,
    ) -> (Result<(), ClientError>, Option<SessionWireId>) {
        let started = super::first_prompt::started_on(client, &session, &result);
        // Whatever cut the confirmation short, a follow-up the client still
        // holds under its identity stays unconfirmed, never refused.
        let custody = if result.is_ok() {
            Custody::Accepted
        } else if client.holds_unconfirmed(&session) {
            self.retry = Some((session, origin));
            Custody::Unconfirmed
        } else {
            Custody::Refused
        };
        self.result = Some((origin, custody));
        (result, started)
    }

    pub fn reconcile<C: Connection>(&mut self, client: &Client<C>) -> bool {
        if let Some((session, origin)) = &self.retry {
            if client.selected() == Some(session) && !client.has_unconfirmed_prompt() {
                self.result = Some((*origin, Custody::Accepted));
                self.retry = None;
                return true;
            }
        }
        false
    }
}
