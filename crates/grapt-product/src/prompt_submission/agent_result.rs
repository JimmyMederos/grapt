//! Wakes an idle parent for the result of a background child.
//!
//! A settled result is durable mail its parent reads at its next Step, and an
//! idle parent has none coming. Two moments can leave one unread: the child
//! ends while its parent is idle, or the parent ends right after a child it
//! was too late to read. Each asks here once its run is over. A parent whose
//! turn is running is left alone: it reads the result, or asks again when it
//! succeeds. One that failed or was stopped waits for its user.
//!
//! The wake is one synthetic input per child operation. It is decided while
//! holding a reservation only an idle Session gives, so two children ending
//! together start one turn, and it continues the parent's last run: under the
//! same USD allowance while a sibling still spends from it, else under what is
//! left of its limits. A parent that is itself a child is not woken: its own
//! result was already delivered, so nobody would read the turn. Nor is one
//! `grapt run` started and left: see [`ServerApplication::watched`].
use std::time::Duration;

use super::synthetic::TakenOver;
use super::*;
use crate::application::synthetic_input::{Synthetic, SyntheticAdmission, SyntheticRefusal};
use grapt_session::inbox::LentInbox;
use grapt_session::subagent::service::{child_context_on, SubagentError};
use grapt_types::{inbox::AGENT_RESULT_WAKE, SubagentOperationId};

const TEXT: &str = "A helper agent you started has finished, and its result is in the agent mail \
                    delivered with this turn. Continue the user's task with it, then tell the \
                    user the outcome.";
const DESCRIPTION: &str = "Helper agent finished";
const FIRST_RETRY: Duration = Duration::from_millis(250);
const LAST_RETRY: Duration = Duration::from_secs(5);
/// Tries over about 40 seconds. What outlasts them asks again itself, as a
/// sibling's end does, or needs its user anyway.
const MAX_TRIES: u32 = 12;

/// The Session whose run just ended.
pub(super) enum Ended {
    /// It ran a background operation: its parent may be owed a wake.
    Child(SessionId),
    /// It ran its own turn, and may have missed a result.
    Itself(SessionId),
}

/// One result to wake an idle parent for, and what its turn runs under.
struct Due {
    subagent: SubagentOperationId,
    metadata: Value,
    spend: Option<grapt_runtime::SpendBudget>,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ResultWakeError {
    #[error("{0}")]
    Gateway(#[from] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    Inbox(#[from] grapt_session::inbox::InboxError),
    #[error("{0}")]
    Child(#[from] SubagentError),
    #[error("{0}")]
    InputId(#[from] grapt_types::IdError),
    #[error("{0}")]
    Wake(#[from] grapt_engine::wake_custody::WakeError),
    #[error("the parent is held by other work")]
    Busy,
    #[error("no window shows the parent")]
    Unwatched,
    #[error("{0}")]
    Limit(#[from] resume_budget::ContinuationRefusal),
    #[error("{0}")]
    Refused(#[from] SyntheticRefusal),
}

impl ResultWakeError {
    /// Whether the same wake can succeed later: capacity, a stop or rewind in
    /// progress, a window reconnecting, a sibling's call still in flight, or a
    /// busy store.
    pub(super) fn passes(&self) -> bool {
        match self {
            Self::Gateway(_) | Self::Wake(_) | Self::Busy | Self::Unwatched => true,
            Self::Limit(refusal) => refusal.passes(),
            Self::Refused(refusal) => matches!(refusal, SyntheticRefusal::Unavailable(_)),
            Self::Inbox(_) | Self::Child(_) | Self::InputId(_) => false,
        }
    }
}

fn left_unread(detail: impl std::fmt::Display) {
    grapt_extensions::server_log::warn(format_args!(
        "an agent result waits for its parent's next prompt: {detail}"
    ));
}

impl ServerApplication {
    /// Wake the parent `ended` leaves with an unread result, if any, in a
    /// service-owned task: the run that just ended gives its capacity back
    /// first. A wake refused for now is retried for a while there.
    pub(super) async fn wake_for_agent_results(&self, principal: SealedPrincipal, ended: Ended) {
        let ended = Arc::new(ended);
        let owner = Arc::clone(&self.coordination.prompt_mailbox.spawn_custody);
        let mut closing = owner.subscribe_closing();
        let (application, asker, asked) = (self.clone(), principal.clone(), Arc::clone(&ended));
        let started = owner
            .start(async move {
                let mut delay = Duration::ZERO;
                for _ in 0..MAX_TRIES {
                    tokio::select! {
                        biased;
                        _ = closing.wait_for(|closing| *closing) => return Ok(()),
                        () = tokio::time::sleep(delay) => {}
                    }
                    if application.settle_wake(&asker, &asked).await {
                        return Ok(());
                    }
                    delay = (delay * 2).clamp(FIRST_RETRY, LAST_RETRY);
                }
                left_unread("its wake was refused too often");
                Ok(())
            })
            .await;
        if let Err(subagent_lifecycle::SpawnStartError::Capacity) = started {
            if !self.settle_wake(&principal, &ended).await {
                left_unread("no capacity to retry its wake");
            }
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
                left_unread(error);
                true
            }
        }
    }

    async fn try_wake(
        &self,
        principal: &SealedPrincipal,
        ended: &Arc<Ended>,
    ) -> Result<(), ResultWakeError> {
        let asked = Arc::clone(ended);
        let owed = self
            .inbox_gateway()
            .exclusive(move |inbox| owed_parent(inbox, &asked))
            .await??;
        let Some(parent) = owed else {
            return Ok(());
        };
        if !self.watched(&parent)? {
            return Ok(());
        }
        // Held from before the result is read again until its turn has ended,
        // so nothing else can start a turn on what is decided here.
        let Some(wake) = self.coordination.wake_slots.reserve_if_idle(&parent)? else {
            let active = self.executor.active_executions();
            // A running turn asks again as it ends. Other work does not.
            return match active.iter().any(|(session, _)| *session == parent) {
                true => Ok(()),
                false => Err(ResultWakeError::Busy),
            };
        };
        let (reader, target) = (self.clone(), parent.clone());
        let due = self
            .inbox_gateway()
            .exclusive(move |inbox| reader.due_result(inbox, &target))
            .await??;
        let Some(due) = due else {
            return Ok(());
        };
        let input = format!("{AGENT_RESULT_WAKE}{}", due.subagent.as_str()).parse()?;
        let synthetic = Synthetic {
            session: parent,
            input,
            text: TEXT.to_owned(),
            description: Some(DESCRIPTION.to_owned()),
            metadata: Some(due.metadata),
            delivery: DeliveryMode::Steer,
            resume: true,
            admission: SyntheticAdmission::AgentResult(due.subagent),
        };
        let taken = TakenOver {
            wake: Some(wake),
            spend: due.spend,
        };
        self.schedule_taking_over(principal.clone(), synthetic, taken)
            .await?;
        Ok(())
    }

    /// Whether a turn nobody asked for may start in `parent`.
    ///
    /// `grapt run` states a headless launch, shows no window and returns when
    /// its own turn ends, so a later turn would bill with nobody to read it
    /// or answer its asks. Its helpers' results wait for the next prompt,
    /// unless a window has opened the Session since. An interactive Session
    /// whose window is gone may get it back, so that refusal passes. A client
    /// that states no launch and never showed a window drives the Session over
    /// the API, and is woken.
    pub(super) fn watched(&self, parent: &SessionId) -> Result<bool, ResultWakeError> {
        if self.hub.windows().has_window(parent) {
            return Ok(true);
        }
        let record = self
            .control_record(parent)
            .map_err(SyntheticRefusal::lookup)?;
        match record.launch {
            Some(launch) if launch.is_headless() => Ok(false),
            None if self.coordination.launches.is_headless(parent) => Ok(true),
            _ => Err(ResultWakeError::Unwatched),
        }
    }

    /// The unread result `parent` is idle on, read on the writer.
    fn due_result(
        &self,
        inbox: &LentInbox<'_>,
        parent: &SessionId,
    ) -> Result<Option<Due>, ResultWakeError> {
        let Some(subagent) = inbox.unwoken_agent_result(parent)? else {
            return Ok(None);
        };
        let mut metadata = json!({
            "kind": resume_budget::AGENT_RESULT,
            "subagentOperationID": subagent.as_str(),
        });
        let spend = resume_budget::continue_last_run(self, inbox, parent, &mut metadata)?;
        Ok(Some(Due {
            subagent,
            metadata,
            spend,
        }))
    }
}

/// The root Session `ended` leaves with an unread result.
fn owed_parent(inbox: &LentInbox<'_>, ended: &Ended) -> Result<Option<SessionId>, ResultWakeError> {
    let parent = match ended {
        Ended::Itself(session) => session.clone(),
        Ended::Child(child) => match child_context_on(inbox.store(), child)? {
            Some(context) => context.parent,
            None => return Ok(None),
        },
    };
    let owed = inbox.unwoken_agent_result(&parent)?.is_some()
        && child_context_on(inbox.store(), &parent)?.is_none();
    Ok(owed.then_some(parent))
}
