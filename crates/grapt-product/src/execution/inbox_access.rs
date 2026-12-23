//! Execution's route to the inbox. Execution code never holds an inbox lock,
//! across an await or otherwise: each read or write is one gateway job, and a
//! gateway failure is the caller's refusal.
//!
//! Reads run on the writer too, as they did under the shared lock: a
//! saturated reader pool never stalls or refuses a turn, its settlement or
//! its publication, and a read never waits on a reader checkout.
use crate::application::read_projection;
use grapt_session::inbox::{InboxGateway, LentInbox};
use grapt_session::{SessionRecord, SessionStore};
use grapt_store::gateway::GatewayError;
use grapt_store::{EventStore, OsRandomIds, SystemClock};
use grapt_types::{DeterministicAuthorities, SessionId};
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub(crate) enum InboxAccessError<E: std::error::Error> {
    #[error("{0}")]
    Gateway(#[source] GatewayError),
    #[error("{0}")]
    Operation(#[source] E),
}

#[derive(Debug, Clone)]
pub(super) struct InboxAccess {
    gateway: InboxGateway,
    clock: Arc<SystemClock>,
    runtime_clock: Arc<crate::production_backing::RuntimeClock>,
    ids: Arc<OsRandomIds>,
}

impl InboxAccess {
    pub(super) fn new(
        gateway: InboxGateway,
        clock: Arc<SystemClock>,
        ids: Arc<OsRandomIds>,
    ) -> Self {
        let runtime_clock = Arc::new(crate::production_backing::RuntimeClock(Arc::clone(&clock)));
        Self {
            gateway,
            clock,
            runtime_clock,
            ids,
        }
    }

    pub(super) fn gateway(&self) -> InboxGateway {
        self.gateway.clone()
    }

    pub(super) fn clock(&self) -> Arc<SystemClock> {
        Arc::clone(&self.clock)
    }

    pub(super) fn runtime_clock(&self) -> Arc<crate::production_backing::RuntimeClock> {
        Arc::clone(&self.runtime_clock)
    }

    pub(super) fn ids(&self) -> Arc<OsRandomIds> {
        Arc::clone(&self.ids)
    }

    /// A finite read on the writer, for a synchronous seam.
    pub(super) fn read_blocking<R: Send + 'static, E: std::error::Error + Send + 'static>(
        &self,
        read: impl FnOnce(&LentInbox<'_>) -> Result<R, E> + Send + 'static,
    ) -> Result<R, InboxAccessError<E>> {
        read_projection::blocking(|| self.gateway.exclusive_blocking(move |inbox| read(inbox)))
            .map_err(InboxAccessError::Gateway)?
            .map_err(InboxAccessError::Operation)
    }

    /// A finite read on the writer, for an async seam.
    pub(super) async fn read<R: Send + 'static, E: std::error::Error + Send + 'static>(
        &self,
        read: impl FnOnce(&LentInbox<'_>) -> Result<R, E> + Send + 'static,
    ) -> Result<R, InboxAccessError<E>> {
        self.gateway
            .exclusive(move |inbox| read(inbox))
            .await
            .map_err(InboxAccessError::Gateway)?
            .map_err(InboxAccessError::Operation)
    }

    pub(super) fn record_blocking(
        &self,
        session: &SessionId,
    ) -> Result<SessionRecord, InboxAccessError<grapt_runtime::SessionPortError>> {
        let session = session.clone();
        self.read_blocking(move |inbox| record_on(inbox.store(), &session))
    }

    /// The record a descendant's permissions are limited by, deleted or not.
    pub(super) fn ancestor_blocking(
        &self,
        session: &SessionId,
    ) -> Result<SessionRecord, InboxAccessError<grapt_session::SessionStoreError>> {
        let session = session.clone();
        self.read_blocking(move |inbox| {
            grapt_session::SessionStore::over(inbox.store()).ancestor(&session)
        })
    }

    pub(super) async fn record(
        &self,
        session: &SessionId,
    ) -> Result<SessionRecord, InboxAccessError<grapt_runtime::SessionPortError>> {
        let session = session.clone();
        self.read(move |inbox| record_on(inbox.store(), &session))
            .await
    }

    /// Whether `session` runs as another Session's child.
    pub(super) fn is_child_blocking(
        &self,
        session: &SessionId,
    ) -> Result<bool, InboxAccessError<grapt_session::subagent::service::SubagentError>> {
        let session = session.clone();
        self.read_blocking(move |inbox| child_on(inbox.store(), &session))
    }

    pub(super) async fn is_child(
        &self,
        session: &SessionId,
    ) -> Result<bool, InboxAccessError<grapt_session::subagent::service::SubagentError>> {
        let session = session.clone();
        self.read(move |inbox| child_on(inbox.store(), &session))
            .await
    }

    /// Whether the store durably records this instance as `session`'s
    /// writer at the epoch it holds; a cached token alone is not ownership.
    pub(super) async fn holds_writer(
        &self,
        session: &SessionId,
    ) -> Result<bool, InboxAccessError<grapt_store::WriteError>> {
        let aggregate = grapt_store::event::AggregateId::Session(session.clone());
        self.gateway
            .exclusive(move |inbox| inbox.store_mut().holds_current_writer(&aggregate))
            .await
            .map_err(InboxAccessError::Gateway)?
            .map_err(InboxAccessError::Operation)
    }

    /// Commit `work` on the writer from a synchronous seam.
    pub(super) fn write_blocking<R: Send + 'static, E: std::error::Error + Send + 'static>(
        &self,
        work: impl FnOnce(&mut EventStore, &DeterministicAuthorities<'_>) -> Result<R, E>
            + Send
            + 'static,
    ) -> Result<R, InboxAccessError<E>> {
        let (clock, ids) = (Arc::clone(&self.clock), Arc::clone(&self.ids));
        read_projection::blocking(|| {
            self.gateway.exclusive_blocking(move |inbox| {
                work(
                    inbox.store_mut(),
                    &DeterministicAuthorities::new(&*clock, &*ids),
                )
            })
        })
        .map_err(InboxAccessError::Gateway)?
        .map_err(InboxAccessError::Operation)
    }
}

fn record_on(
    store: &EventStore,
    session: &SessionId,
) -> Result<SessionRecord, grapt_runtime::SessionPortError> {
    SessionStore::over(store)
        .record(session)
        .map_err(|source| grapt_runtime::SessionPortError::Read { source })
}

fn child_on(
    store: &EventStore,
    session: &SessionId,
) -> Result<bool, grapt_session::subagent::service::SubagentError> {
    grapt_session::subagent::service::child_context_on(store, session)
        .map(|context| context.is_some())
}
