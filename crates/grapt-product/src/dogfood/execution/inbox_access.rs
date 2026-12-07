//! Execution's route to the inbox. Execution code never holds an inbox lock,
//! across an await or otherwise: each read or write is one gateway job, and a
//! gateway failure is the caller's refusal.
//!
//! Reads run on the writer too, as they did under the shared lock: a
//! saturated reader pool never stalls or refuses a turn, its settlement or
//! its publication, and a read never waits on a reader checkout.
use crate::dogfood::read_projection;
use grapt_session::inbox::{InboxGateway, LentInbox};
use grapt_session::{SessionRecord, SessionStore};
use grapt_store::{EventStore, OsRandomIds, SystemClock};
use grapt_types::{DeterministicAuthorities, SessionId};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub(super) struct InboxAccess {
    gateway: InboxGateway,
    clock: Arc<SystemClock>,
    ids: Arc<OsRandomIds>,
}

impl InboxAccess {
    pub(super) fn new(
        gateway: InboxGateway,
        clock: Arc<SystemClock>,
        ids: Arc<OsRandomIds>,
    ) -> Self {
        Self {
            gateway,
            clock,
            ids,
        }
    }

    pub(super) fn gateway(&self) -> InboxGateway {
        self.gateway.clone()
    }

    /// A finite read on the writer, for a synchronous seam.
    pub(super) fn read_blocking<R: Send + 'static>(
        &self,
        read: impl FnOnce(&LentInbox<'_>) -> Result<R, String> + Send + 'static,
    ) -> Result<R, String> {
        read_projection::blocking(|| self.gateway.exclusive_blocking(move |inbox| read(inbox)))
            .map_err(|error| error.to_string())?
    }

    /// A finite read on the writer, for an async seam.
    pub(super) async fn read<R: Send + 'static>(
        &self,
        read: impl FnOnce(&LentInbox<'_>) -> Result<R, String> + Send + 'static,
    ) -> Result<R, String> {
        self.gateway
            .exclusive(move |inbox| read(inbox))
            .await
            .map_err(|error| error.to_string())?
    }

    pub(super) fn record_blocking(&self, session: &SessionId) -> Result<SessionRecord, String> {
        let session = session.clone();
        self.read_blocking(move |inbox| record_on(inbox.store(), &session))
    }

    pub(super) async fn record(&self, session: &SessionId) -> Result<SessionRecord, String> {
        let session = session.clone();
        self.read(move |inbox| record_on(inbox.store(), &session))
            .await
    }

    /// Whether `session` runs as another Session's child.
    pub(super) fn is_child_blocking(&self, session: &SessionId) -> Result<bool, String> {
        let session = session.clone();
        self.read_blocking(move |inbox| child_on(inbox.store(), &session))
    }

    pub(super) async fn is_child(&self, session: &SessionId) -> Result<bool, String> {
        let session = session.clone();
        self.read(move |inbox| child_on(inbox.store(), &session))
            .await
    }

    /// Whether the store durably records this instance as `session`'s
    /// writer at the epoch it holds; a cached token alone is not ownership.
    pub(super) async fn holds_writer(&self, session: &SessionId) -> Result<bool, String> {
        let aggregate = grapt_event::AggregateId::Session(session.clone());
        self.gateway
            .exclusive(move |inbox| inbox.store_mut().holds_current_writer(&aggregate))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())
    }

    /// Commit `work` on the writer from a synchronous seam.
    pub(super) fn write_blocking<R: Send + 'static>(
        &self,
        work: impl FnOnce(&mut EventStore, &DeterministicAuthorities<'_>) -> Result<R, String>
            + Send
            + 'static,
    ) -> Result<R, String> {
        let (clock, ids) = (Arc::clone(&self.clock), Arc::clone(&self.ids));
        read_projection::blocking(|| {
            self.gateway.exclusive_blocking(move |inbox| {
                work(
                    inbox.store_mut(),
                    &DeterministicAuthorities::new(&*clock, &*ids),
                )
            })
        })
        .map_err(|error| error.to_string())?
    }
}

fn record_on(store: &EventStore, session: &SessionId) -> Result<SessionRecord, String> {
    SessionStore::over(store)
        .record(session)
        .map_err(|source| grapt_runtime::SessionPortError::Read { source }.to_string())
}

fn child_on(store: &EventStore, session: &SessionId) -> Result<bool, String> {
    grapt_session::subagent::SubagentService::child_context_on(store, session)
        .map(|context| context.is_some())
        .map_err(|error| error.to_string())
}
