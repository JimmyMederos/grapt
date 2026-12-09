//! Commit authoritative observations before offering their revision to clients.
use super::*;
use grapt_session::service_state::{self, Change, Snapshot, State};
use grapt_types::{DeterministicAuthorities, ExecutionId};

#[derive(Debug, thiserror::Error)]
pub(crate) enum StatusError {
    #[error("{0}")]
    ServiceState(#[from] service_state::ServiceStateError),
    #[error("{0}")]
    Gateway(#[from] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    Inbox(#[from] grapt_session::inbox::InboxError),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Publication(#[from] grapt_api::SseError),
    #[error("session status owner is unconfirmed")]
    Confirmation(#[from] ConfirmationError),
    #[error("{0}")]
    PresentationRefused(String),
    #[error("the status writer job did not run")]
    WriterDidNotRun(#[source] std::sync::mpsc::RecvError),
    #[error("the status writer thread panicked")]
    WriterPanicked,
    #[error("session status producer no longer owns the execution")]
    ExecutionOwnerChanged,
    #[error("session status identity refused")]
    SessionId,
    #[error("session status event identity refused")]
    EventId,
    #[error("{0}")]
    Timestamp(&'static str),
}

// An older presentation callback still reports an already formatted refusal.
impl From<String> for StatusError {
    fn from(detail: String) -> Self {
        Self::PresentationRefused(detail)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Presentation {
    pub status: SessionStatusInfo,
    pub phase: Option<grapt_api::u3a::SessionStatusPhase>,
}

/// Where authoritative status commits, and the one order every status
/// decision, commit and offer takes. Each decision and its commit, and each
/// final revision check and its offer, holds that order around one writer
/// job, so a delayed producer cannot record or offer over a newer one. The
/// final check holds the writer until its offer is made, so no commit, the
/// journal's or an execution's lifecycle, lands between the two.
pub(super) struct Journal {
    gateway: grapt_session::inbox::InboxGateway,
    order: Mutex<()>,
}

impl Journal {
    fn ordered(&self) -> std::sync::MutexGuard<'_, ()> {
        self.order
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn on_writer<R: Send + 'static>(
        &self,
        work: impl FnOnce(&mut grapt_session::inbox::LentInbox<'_>) -> Result<R, StatusError>
            + Send
            + 'static,
    ) -> Result<R, StatusError> {
        crate::dogfood::read_projection::blocking(|| self.gateway.exclusive_blocking(work))?
    }

    /// Offer `snapshot` only while it is still the store's current status.
    /// A writer job reads the status and holds the writer while this thread
    /// makes the offer, which borrows what a writer job cannot carry.
    pub(super) fn offer_if_current(
        &self,
        session: &SessionId,
        snapshot: &Snapshot,
        offer: impl FnOnce() -> Result<(), StatusError>,
    ) -> Result<(), StatusError> {
        let _ordered = self.ordered();
        let (checked_tx, checked) = std::sync::mpsc::sync_channel(1);
        let (release, released) = std::sync::mpsc::sync_channel::<()>(1);
        let (gateway, session) = (self.gateway.clone(), session.clone());
        crate::dogfood::read_projection::blocking(|| {
            std::thread::scope(|scope| {
                let holder = scope.spawn(move || {
                    gateway.exclusive_blocking(move |inbox| {
                        let current = service_state::read(inbox.store().connection(), &session);
                        if checked_tx.send(current).is_ok() {
                            // Ends when the offer is made or abandoned.
                            let _ended = released.recv();
                        }
                    })
                });
                let outcome = match checked.recv() {
                    Ok(Ok(current)) if current == *snapshot => offer(),
                    Ok(Ok(_)) => Ok(()),
                    Ok(Err(error)) => Err(error.into()),
                    Err(error) => Err(StatusError::WriterDidNotRun(error)),
                };
                drop(release);
                holder.join().map_err(|_| StatusError::WriterPanicked)??;
                outcome
            })
        })
    }
}

impl SessionStatusEmitter {
    pub(crate) fn with_journal(mut self, gateway: grapt_session::inbox::InboxGateway) -> Self {
        self.journal = Some(Journal {
            gateway,
            order: Mutex::new(()),
        });
        self
    }

    /// Store callbacks cannot await. `current` decides from the registry and
    /// `admit` from the store, in the journal's order, and the store check and
    /// the commit share one writer job. Presentation is confirmed again under
    /// the hub lock so a delayed offer cannot replace a newer legacy phase.
    #[expect(
        clippy::too_many_arguments,
        reason = "one observation: its owner, its two deciders and its two reporters"
    )]
    pub(crate) fn observe_owned(
        &self,
        session: &SessionId,
        execution: &ExecutionId,
        change: Change,
        current: impl FnOnce() -> Result<Option<State>, StatusError>,
        admit: impl FnOnce(&grapt_session::inbox::LentInbox<'_>) -> Result<bool, StatusError>
            + Send
            + 'static,
        completed: impl FnOnce(bool),
        present: impl Fn(&Snapshot) -> Result<Presentation, StatusError>,
    ) -> Result<(), StatusError> {
        let Some(journal) = &self.journal else {
            return Ok(());
        };
        let snapshot = {
            let _ordered = journal.ordered();
            let state = match current() {
                Ok(state) => state,
                Err(error) => {
                    completed(false);
                    return Err(error);
                }
            };
            let Some(state) = state else {
                return Ok(());
            };
            let (clock, ids) = (Arc::clone(&self.clock), Arc::clone(&self.ids));
            let (owner, owned) = (session.clone(), execution.clone());
            let recorded = journal.on_writer(move |inbox| {
                if !admit(inbox)? {
                    return Ok(None);
                }
                let authorities = DeterministicAuthorities::new(&*clock, &*ids);
                service_state::record(
                    inbox.store_mut(),
                    &authorities,
                    &owner,
                    &owned,
                    state,
                    change,
                )
                .map(Some)
                .map_err(StatusError::from)
            });
            let result = match recorded {
                Ok(None) => return Ok(()),
                Ok(Some(snapshot)) => {
                    if snapshot.state.active() && snapshot.execution.as_ref() != Some(execution) {
                        Err(StatusError::ExecutionOwnerChanged)
                    } else {
                        Ok(snapshot)
                    }
                }
                Err(error) => Err(error),
            };
            completed(result.is_ok());
            result?
        };
        self.publish_snapshot(session, snapshot, present)
    }

    pub(crate) fn publish_current<E: Into<StatusError>>(
        &self,
        session: &SessionId,
        present: impl Fn(&Snapshot) -> Result<Presentation, E>,
    ) -> Result<(), StatusError> {
        let Some(journal) = &self.journal else {
            return Ok(());
        };
        let snapshot = {
            let _ordered = journal.ordered();
            let owner = session.clone();
            let snapshot = journal.on_writer(move |inbox| {
                service_state::read(inbox.store().connection(), &owner).map_err(StatusError::from)
            })?;
            present(&snapshot).map_err(Into::into)?;
            snapshot
        };
        self.publish_snapshot(session, snapshot, |snapshot| {
            present(snapshot).map_err(Into::into)
        })
    }
}

pub(crate) fn wire(snapshot: Snapshot) -> Result<grapt_api::u3a::SessionStateDto, StatusError> {
    let mut value = serde_json::to_value(snapshot.state)?;
    value["revision"] = serde_json::json!(snapshot.position.seq);
    if let Some(execution) = snapshot.execution {
        value["executionID"] = serde_json::json!(execution.as_str());
    }
    Ok(serde_json::from_value(value)?)
}
