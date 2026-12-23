//! Waking the Grapt Sessions bound to the seat when StateEngine has mail for
//! it. A Session is bound when its `stateengine-identity` entry names the
//! seat's project and agent, as `session provision` writes it.
//!
//! A wake is one synthetic input that tells the agent to read its mail
//! through its StateEngine tools; no message body is carried. An idle
//! Session starts on it, and a busy one takes it at its next execution
//! boundary. Each notice keys its own input, so a replayed notice reconciles
//! instead of admitting again, and a Session that still has a mail wake
//! pending is not given another: that one is driven instead, and reads every
//! message. A Session a stop holds is left alone until its user restarts it.
//! The hold and the pending wake are read in the admission's own transaction.
//! One wake at a time is live per Session ([`custody`]).
use std::sync::Arc;

use grapt_api::SealedPrincipal;
use grapt_stateengine_ipc::AgentId;
use grapt_types::{DeliveryMode, MessageId, SessionId};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::application::synthetic_input::{Synthetic, SyntheticAdmission, SyntheticRefusal};
use crate::application::ServerApplication;

use super::mail::Notice;

mod custody;

/// The metadata key that marks a mail wake and names its notice.
const MARK: &str = grapt_session::inbox::SEAT_MAIL_WAKE;
/// The most bound Sessions one notice wakes.
const MAX_BOUND: usize = 64;
const TEXT: &str = "StateEngine has new mail for this seat. Read it through your \
                    StateEngine tools before acting; this note carries no message.";
const DESCRIPTION: &str = "StateEngine mail notice";

/// Wakes the Sessions bound to one seat, on the service's own runtime.
pub(crate) struct MailWake {
    application: Arc<ServerApplication>,
    principal: SealedPrincipal,
    runtime: tokio::runtime::Handle,
    project: String,
    custody: Arc<custody::Custody>,
}

/// What one notice did to the bound Sessions.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Woken {
    /// Sessions given this notice's wake, or whose pending mail wake from an
    /// earlier notice was driven in its place.
    pub(crate) woken: usize,
    /// Sessions whose live wake this notice is owed to.
    pub(crate) coalesced: usize,
    /// Sessions skipped because a stop holds them.
    pub(crate) held: usize,
    /// Sessions that cannot take a wake, such as one since deleted.
    pub(crate) failed: usize,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum WakeError {
    #[error("the mail wake did not finish")]
    Join(#[source] tokio::task::JoinError),
    #[error("{0}")]
    Gateway(#[from] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    Inbox(#[from] grapt_session::inbox::InboxError),
    #[error("{0}")]
    Unavailable(String),
    #[error("the wake ended with its notice still pending")]
    StillPending,
}

#[derive(Debug, thiserror::Error)]
#[error("a mail wake input identity is invalid")]
struct WakeIdentityError(#[from] grapt_types::IdError);

impl MailWake {
    pub(crate) fn new(
        application: Arc<ServerApplication>,
        principal: SealedPrincipal,
        runtime: tokio::runtime::Handle,
        project: String,
    ) -> Self {
        Self {
            application,
            principal,
            runtime,
            project,
            custody: Arc::default(),
        }
    }

    /// Wake every Session bound to `agent` for `notice`. Returns
    /// once each wake is admitted and scheduled, never waiting for a busy
    /// Session to start it.
    pub(crate) async fn wake(&self, agent: &str, notice: &Notice) -> Result<Woken, WakeError> {
        let seat = Seat {
            application: Arc::clone(&self.application),
            principal: self.principal.clone(),
            custody: Arc::clone(&self.custody),
        };
        let (project, agent, notice) = (self.project.clone(), agent.to_owned(), notice.clone());
        self.runtime
            .spawn(async move { wake(&seat, &project, &agent, &notice).await })
            .await
            .map_err(WakeError::Join)?
    }
}

/// What a wake runs with, on the service's runtime.
struct Seat {
    application: Arc<ServerApplication>,
    principal: SealedPrincipal,
    custody: Arc<custody::Custody>,
}

impl super::mail::Wake for MailWake {
    type Error = WakeError;

    async fn wake(&self, agent: &AgentId, notice: &Notice) -> Result<(), WakeError> {
        MailWake::wake(self, agent.0.as_str(), notice)
            .await
            .map(drop)
    }

    async fn redrive(&self) -> super::mail::Redrive<WakeError> {
        self.custody.redrive().await
    }
}

/// Each bound Session is given its wake on its own, unless a live wake owns
/// it already. One that cannot take it is reported and skipped, so it never
/// keeps the others from theirs; a refusal a retry can cure (capacity,
/// storage) fails the notice once every Session has been tried, so it is
/// woken for again.
async fn wake(
    seat: &Seat,
    project: &str,
    agent: &str,
    notice: &Notice,
) -> Result<Woken, WakeError> {
    let application = &seat.application;
    let (wanted_project, wanted_agent) = (project.to_owned(), agent.to_owned());
    let mut bound = application
        .inbox_gateway()
        .exclusive(move |inbox| {
            inbox.seat_bound_sessions(&wanted_project, &wanted_agent, MAX_BOUND)
        })
        .await??;
    if bound.len() > MAX_BOUND {
        bound.truncate(MAX_BOUND);
        super::warn(
            "mail-bound-exceeded",
            &format!(
                "more than {MAX_BOUND} Sessions are bound to this seat; the first {MAX_BOUND} are woken"
            ),
        );
    }
    let mut outcome = Woken::default();
    let mut retry = None;
    for session in bound {
        let Some(claim) = seat.custody.claim(&session, notice) else {
            outcome.coalesced += 1;
            continue;
        };
        let scheduled = match input_for(&session, &notice.id) {
            Ok(input) => {
                let synthetic = Synthetic {
                    session: session.clone(),
                    input,
                    text: TEXT.to_owned(),
                    description: Some(DESCRIPTION.to_owned()),
                    metadata: Some(json!({ MARK: notice.id })),
                    delivery: DeliveryMode::Steer,
                    resume: true,
                    admission: SyntheticAdmission::SeatMail,
                };
                application
                    .schedule_synthetic(seat.principal.clone(), synthetic)
                    .await
            }
            Err(error) => {
                outcome.failed += 1;
                super::warn(
                    "mail-wake-refused",
                    &format!("session={} {error}", session.as_str()),
                );
                continue;
            }
        };
        // Unless watched, the claim frees the Session as it drops.
        let scheduled = match scheduled {
            Ok((_, Some(scheduled))) => {
                claim.watch(Arc::clone(application), scheduled.ended);
                Ok(())
            }
            // Nothing to drive: already taken.
            Ok((_, None)) => Ok(()),
            Err(refusal) => Err(refusal),
        };
        let reason = match scheduled {
            Ok(()) => {
                outcome.woken += 1;
                continue;
            }
            Err(SyntheticRefusal::Held) => {
                outcome.held += 1;
                continue;
            }
            Err(SyntheticRefusal::Session(reason)) => {
                outcome.failed += 1;
                reason
            }
            Err(refusal @ SyntheticRefusal::Delivered) => {
                outcome.failed += 1;
                refusal.to_string()
            }
            Err(SyntheticRefusal::Unavailable(reason)) => {
                retry = Some(reason.clone());
                reason
            }
        };
        super::warn(
            "mail-wake-refused",
            &format!("session={} {reason}", session.as_str()),
        );
    }
    match retry {
        Some(reason) => Err(WakeError::Unavailable(reason)),
        None => Ok(outcome),
    }
}

/// The input one notice gives one Session, the same however often it comes.
fn input_for(session: &SessionId, notice: &str) -> Result<MessageId, WakeIdentityError> {
    let digest = Sha256::new()
        .chain_update(session.as_str())
        .chain_update([0])
        .chain_update(notice)
        .finalize();
    let hex: String = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("msg_semail_{hex}")
        .parse()
        .map_err(WakeIdentityError::from)
}

#[cfg(test)]
mod tests;
