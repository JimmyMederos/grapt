//! Wakes an idle parent for the result of a background child.
//!
//! A settled result is durable mail its parent reads at its next Step, and an
//! idle parent has none coming. Two moments can leave one unread: the child
//! ends while its parent is idle, or the parent ends right after a child it
//! was too late to read. Each asks here once its run is over. A parent with a
//! wake admitted is left alone: that run reads the result, or asks again when
//! it succeeds. One that fails shows its user why, and is not run again.
//!
//! The wake is one synthetic input per child operation, decided in its own
//! admission transaction, so a result starts at most one turn. A stop holding
//! the parent refuses it, and the turn runs under what is left of the limits
//! the parent's last run had. A parent that is itself a child is not
//! woken: its own result was already delivered, so nobody would read the turn.
use std::time::Duration;

use super::*;
use crate::application::synthetic_input::{Synthetic, SyntheticAdmission, SyntheticRefusal};
use grapt_session::subagent::service::{child_context_on, SubagentError};
use grapt_types::SubagentOperationId;

const TEXT: &str = "A helper agent you started has finished, and its result is in the agent mail \
                    delivered with this turn. Continue the user's task with it, then tell the \
                    user the outcome.";
const DESCRIPTION: &str = "Helper agent finished";
const FIRST_RETRY: Duration = Duration::from_millis(250);
const LAST_RETRY: Duration = Duration::from_secs(5);

/// The Session whose run just ended.
pub(super) enum Ended {
    /// It ran a background operation: its parent may be owed a wake.
    Child(SessionId),
    /// It ran its own turn, and may have missed a result.
    Itself(SessionId),
}

/// One result to wake `parent` for.
struct Due {
    parent: SessionId,
    subagent: SubagentOperationId,
    metadata: Value,
}

#[derive(Debug, thiserror::Error)]
enum ResultWakeError {
    #[error("{0}")]
    Gateway(#[from] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    Inbox(#[from] grapt_session::inbox::InboxError),
    #[error("{0}")]
    Child(#[from] SubagentError),
    #[error("{0}")]
    InputId(#[from] grapt_types::IdError),
    #[error("the parent's spend limit refuses another turn: {0}")]
    Budget(&'static str),
    #[error("{0}")]
    Refused(#[from] SyntheticRefusal),
}

impl ResultWakeError {
    /// Whether the same wake can succeed later: capacity, a stop or rewind in
    /// progress, or a busy store.
    fn passes(&self) -> bool {
        matches!(
            self,
            Self::Gateway(_) | Self::Refused(SyntheticRefusal::Unavailable(_))
        )
    }
}

impl ServerApplication {
    /// Wake the parent `ended` leaves with an unread result, if any. Returns
    /// once that wake is scheduled; one refused for now is retried by a
    /// service-owned task until it lands, is no longer needed, or the service
    /// stops.
    pub(super) async fn wake_for_agent_results(&self, principal: SealedPrincipal, ended: Ended) {
        let (application, ended) = (self.clone(), Arc::new(ended));
        if application.settle_wake(&principal, &ended).await {
            return;
        }
        let owner = Arc::clone(&self.coordination.prompt_mailbox.spawn_custody);
        let mut closing = owner.subscribe_closing();
        let retried = owner
            .start(async move {
                let mut delay = FIRST_RETRY;
                loop {
                    tokio::select! {
                        _ = closing.wait_for(|closing| *closing) => return Ok(()),
                        () = tokio::time::sleep(delay) => {}
                    }
                    if application.settle_wake(&principal, &ended).await {
                        return Ok(());
                    }
                    delay = (delay * 2).min(LAST_RETRY);
                }
            })
            .await;
        if let Err(subagent_lifecycle::SpawnStartError::Capacity) = retried {
            grapt_extensions::server_log::warn(format_args!(
                "an agent result waits for its parent's next prompt: no capacity to retry its wake"
            ));
        }
    }

    /// Try once. `false` asks for another try.
    async fn settle_wake(&self, principal: &SealedPrincipal, ended: &Arc<Ended>) -> bool {
        if self.coordination.prompt_mailbox.closing() {
            return true;
        }
        match self.try_wake(principal, ended).await {
            Ok(()) => true,
            Err(error) if error.passes() => false,
            // The result stays queued for the parent's next prompt.
            Err(ResultWakeError::Refused(SyntheticRefusal::Held | SyntheticRefusal::Delivered)) => {
                true
            }
            Err(error) => {
                grapt_extensions::server_log::warn(format_args!(
                    "an agent result waits for its parent's next prompt: {error}"
                ));
                true
            }
        }
    }

    async fn try_wake(
        &self,
        principal: &SealedPrincipal,
        ended: &Arc<Ended>,
    ) -> Result<(), ResultWakeError> {
        let (reader, ended) = (self.clone(), Arc::clone(ended));
        let due = self
            .inbox_gateway()
            .exclusive(move |inbox| reader.due_result(inbox, &ended))
            .await??;
        let Some(due) = due else {
            return Ok(());
        };
        let input = format!("msg_agent_result_wake_{}", due.subagent.as_str()).parse()?;
        let wake = Synthetic {
            session: due.parent,
            input,
            text: TEXT.to_owned(),
            description: Some(DESCRIPTION.to_owned()),
            metadata: Some(due.metadata),
            delivery: DeliveryMode::Steer,
            resume: true,
            admission: SyntheticAdmission::AgentResult(due.subagent),
        };
        self.schedule_synthetic(principal.clone(), wake).await?;
        Ok(())
    }

    /// The unread result the parent is idle on, read on the writer.
    fn due_result(
        &self,
        inbox: &grapt_session::inbox::LentInbox<'_>,
        ended: &Ended,
    ) -> Result<Option<Due>, ResultWakeError> {
        let parent = match ended {
            Ended::Itself(session) => session.clone(),
            Ended::Child(child) => match child_context_on(inbox.store(), child)? {
                Some(context) => context.parent,
                None => return Ok(None),
            },
        };
        if self.coordination.wake_slots.has_admitted_wake(&parent) {
            return Ok(None);
        }
        let Some(subagent) = inbox.unwoken_agent_result(&parent)? else {
            return Ok(None);
        };
        if child_context_on(inbox.store(), &parent)?.is_some() {
            return Ok(None);
        }
        let mut metadata = json!({
            "kind": "agent_result",
            "subagentOperationID": subagent.as_str(),
        });
        resume_budget::carry_last_run(self, inbox, &parent, &mut metadata)
            .map_err(|refusal| ResultWakeError::Budget(refusal.reason()))?;
        Ok(Some(Due {
            parent,
            subagent,
            metadata,
        }))
    }
}
