//! At most one live mail wake per Session. While a Session's wake is live,
//! later notices are owed to it instead of scheduling another execution, so
//! a long turn holds one prompt slot however much mail arrives. A wake is
//! live until its own scheduled task ends, never until other work does. If
//! it ended with a mail wake still pending, or a later notice is owed, the
//! mail loop is asked to wake again for the newest notice.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use grapt_types::SessionId;
use tokio::sync::Notify;

use crate::dogfood::stateengine_seat::mail::{newest, owe, Notice, Redrive};
use crate::dogfood::ServerApplication;

use super::WakeError;

#[derive(Default)]
pub(super) struct Custody {
    state: Mutex<State>,
    signalled: Notify,
}

#[derive(Default)]
struct State {
    /// Sessions with a live wake, each with the newest notice owed to it.
    live: HashMap<SessionId, Option<Notice>>,
    /// A wake the mail loop owes, waiting for it to ask.
    redrive: Option<Redrive<WakeError>>,
}

/// A Session claimed for one wake. Dropped without [`Claim::watch`], as when
/// nothing was scheduled, it frees the Session.
pub(super) struct Claim {
    custody: Arc<Custody>,
    session: SessionId,
    notice: Notice,
    /// Whether this claim still owns the Session's entry.
    armed: bool,
}

impl Custody {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Claim `session` for a wake for `notice`. `None` when a live wake owns
    /// it: the notice is owed to that wake instead.
    pub(super) fn claim(self: &Arc<Self>, session: &SessionId, notice: &Notice) -> Option<Claim> {
        let mut state = self.state();
        if let Some(owed) = state.live.get_mut(session) {
            owe(owed, notice.clone());
            return None;
        }
        state.live.insert(session.clone(), None);
        Some(Claim {
            custody: Arc::clone(self),
            session: session.clone(),
            notice: notice.clone(),
            armed: true,
        })
    }

    /// Free `session`. `refused` says why its wake did not take `notice`.
    fn finish(&self, session: &SessionId, notice: &Notice, refused: Option<WakeError>) {
        let mut state = self.state();
        let Some(owed) = state.live.remove(session) else {
            return;
        };
        let due = match (refused.is_some(), owed) {
            (true, Some(owed)) => newest(notice.clone(), owed),
            (true, None) => notice.clone(),
            (false, Some(owed)) => owed,
            (false, None) => return,
        };
        let redrive = match state.redrive.take() {
            // A refusal already waiting keeps its reason.
            Some(waiting) => Redrive {
                notice: newest(waiting.notice, due),
                refused: waiting.refused.or(refused),
            },
            None => Redrive {
                notice: due,
                refused,
            },
        };
        state.redrive = Some(redrive);
        drop(state);
        self.signalled.notify_one();
    }

    /// The next wake the mail loop owes.
    pub(super) async fn redrive(&self) -> Redrive<WakeError> {
        loop {
            let notified = self.signalled.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(redrive) = self.state().redrive.take() {
                return redrive;
            }
            notified.await;
        }
    }
}

impl Claim {
    /// Follow this wake until its own task has `ended`, then free the
    /// Session, owing the notice again if a mail wake is still pending there.
    pub(super) fn watch(
        mut self,
        application: Arc<ServerApplication>,
        ended: tokio::sync::oneshot::Receiver<()>,
    ) {
        drop(tokio::spawn(async move {
            // Closed either way: by the task finishing, or by its drop.
            let _closed = ended.await;
            let session = self.session.clone();
            let pending = application
                .inbox_gateway()
                .exclusive(move |inbox| inbox.pending_seat_mail_wake(&session))
                .await;
            let refused = match pending {
                Ok(Ok(None)) => None,
                Ok(Ok(Some(_))) => Some(WakeError::StillPending),
                Ok(Err(error)) => Some(error.into()),
                Err(error) => Some(error.into()),
            };
            self.armed = false;
            self.custody.finish(&self.session, &self.notice, refused);
        }));
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if self.armed {
            self.custody.state().live.remove(&self.session);
        }
    }
}

#[cfg(test)]
mod tests;
