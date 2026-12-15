//! Grant withdrawal flow on the command lane.
use super::{Completion, View};
use grapt_client::{Client, Connection};

/// Operator effects stay on the protocol worker and bind the selected Session.
/// A grant withdrawal on the command lane: the revocation rounds, then a
/// re-read of the grant list the withdrawal is shown against.
#[derive(Debug)]
pub(in crate::backend) struct Withdrawal {
    /// The revocation's outcome, once it is known.
    notice: Option<String>,
}

pub(in crate::backend) fn revoke_grant<C: Connection>(
    client: &mut Client<C>,
    request: crate::grants::Request,
) -> crate::backend::step::Turn<Withdrawal, Completion> {
    if client.selected() != Some(&request.session) {
        let mut done = Completion::new("");
        done.session = client.selected().cloned();
        done.notice = "Session changed; no consent was withdrawn.".into();
        return crate::backend::step::Turn::Settle(done);
    }
    let call = client
        .prepare_grant_revoke(&request.grant)
        .map(grapt_client::Accepted::Next);
    crate::backend::step::Turn::Step(Withdrawal { notice: None }, call)
}

/// Withdraw a grant to the end on the client's own connection.
#[cfg(test)]
pub(crate) fn revoke_grant_now<C: Connection>(
    client: &mut Client<C>,
    request: crate::grants::Request,
) -> Completion {
    let turn = revoke_grant(client, request);
    crate::backend::step::run(client, turn, Withdrawal::advance)
}

impl Withdrawal {
    pub(in crate::backend) fn advance<C: Connection>(
        self,
        client: &mut Client<C>,
        done: Result<grapt_client::Done, grapt_client::ClientError>,
    ) -> crate::backend::step::Turn<Self, Completion> {
        let Some(notice) = self.notice else {
            let notice = match done {
                Ok(grapt_client::Done::Revoked(message)) => message,
                Ok(_) => "Revocation unconfirmed. Retry before relying on withdrawal.".into(),
                Err(error) => {
                    format!("Revocation unconfirmed: {error}. Retry before relying on withdrawal.")
                }
            };
            let call = client
                .prepare_grants_refresh()
                .map(grapt_client::Accepted::Next);
            return crate::backend::step::Turn::Step(
                Self {
                    notice: Some(notice),
                },
                call,
            );
        };
        // A read the service answered is recorded with the inventory and shown
        // in the pane's rows; one it never answered is named here.
        let notice = match done {
            Ok(_) => notice,
            Err(error) => format!("{notice} Grant list refresh failed: {error}"),
        };
        let mut completion = Completion::new("");
        completion.session = client.selected().cloned();
        completion.view = crate::grants::Snapshot::of(client, notice.clone()).map(View::Grants);
        completion.notice = notice;
        crate::backend::step::Turn::Settle(completion)
    }
}
