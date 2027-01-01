//! The session and registrations held by an ACP connection.
use super::catalog::{Catalog, ModelRef};
use grapt_types::SessionId;
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::{Mutex, OwnedMutexGuard};

/// One attachment of a Session to this connection. Closing the Session and
/// attaching it again makes another, which nothing begun under this one joins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Attachment {
    pub(super) session: SessionId,
    pub(super) generation: u64,
}

impl Attachment {
    /// Whether this attachment is the one `sessions` holds now.
    pub(super) fn is_current(&self, sessions: &BTreeMap<SessionId, AttachedSession>) -> bool {
        sessions
            .get(&self.session)
            .is_some_and(|state| state.generation == self.generation)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct AttachedSession {
    pub(crate) id: SessionId,
    /// The generation of the window it was published with: always a later one
    /// after a detach, and zero until it is published.
    pub(super) generation: u64,
    pub(crate) cwd: String,
    pub(crate) catalog: Catalog,
    pub(crate) model: ModelRef,
    pub(crate) agent: String,
    pub(crate) session_mode: grapt_types::SessionMode,
    /// The servers its latest attach asked for.
    pub(super) mcp: Vec<McpRegistration>,
}

impl AttachedSession {
    pub(super) fn attachment(&self) -> Attachment {
        Attachment {
            session: self.id.clone(),
            generation: self.generation,
        }
    }

    pub(crate) fn options(&self) -> Vec<Value> {
        self.catalog
            .options(&self.model, self.session_mode.as_str(), &self.agent)
    }

    pub(crate) fn modes(&self) -> Value {
        Catalog::mode_state(self.session_mode.as_str())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct McpRegistration {
    pub(super) name: String,
    pub(super) config: Value,
}

/// The MCP servers the service last confirmed for one attached Session; `None`
/// while that is not known. Whoever sends the set holds it until the answer.
pub(super) type ConfirmedMcp = Arc<Mutex<Option<Vec<McpRegistration>>>>;

/// A [`ConfirmedMcp`] held: nothing else sends its Session a set meanwhile.
/// Take it before the attached Sessions' lock, never while holding that one.
pub(super) type HeldMcp = OwnedMutexGuard<Option<Vec<McpRegistration>>>;

/// What the service holds for each attached Session.
///
/// The service ends a Session's servers with its last window, and a restarted
/// one never had them. So whenever this connection's window is released or
/// lost, what it confirmed is forgotten here and sent again when next needed;
/// sending an unchanged set changes nothing.
#[derive(Debug, Default)]
pub(super) struct RegisteredMcp(Mutex<BTreeMap<SessionId, ConfirmedMcp>>);

impl RegisteredMcp {
    pub(super) async fn confirmed(&self, session: &SessionId) -> ConfirmedMcp {
        let mut sessions = self.0.lock().await;
        Arc::clone(sessions.entry(session.clone()).or_default())
    }

    /// Never waits for a set being sent: its answer reaches only its sender.
    pub(super) async fn forget(&self, session: &SessionId) {
        self.0.lock().await.remove(session);
    }
}
