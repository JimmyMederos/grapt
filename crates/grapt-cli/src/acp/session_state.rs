//! The session and registrations held by an ACP connection.
use super::catalog::{Catalog, ModelRef};
use grapt_types::SessionId;
use serde_json::Value;
use std::collections::BTreeMap;
use tokio::sync::Mutex;

#[derive(Debug, Clone)]
pub(crate) struct AttachedSession {
    pub(crate) id: SessionId,
    pub(crate) cwd: String,
    pub(crate) catalog: Catalog,
    pub(crate) model: ModelRef,
    pub(crate) agent: String,
    pub(crate) session_mode: grapt_types::SessionMode,
    /// The servers its latest attach asked for.
    pub(super) mcp: Vec<McpRegistration>,
}

impl AttachedSession {
    pub(crate) fn options(&self) -> Vec<Value> {
        self.catalog
            .options(&self.model, self.session_mode.as_str(), &self.agent)
    }

    pub(crate) fn modes(&self) -> Value {
        Catalog::mode_state(self.session_mode.as_str())
    }
}

#[derive(Debug, Clone)]
pub(super) struct McpRegistration {
    pub(super) name: String,
    pub(super) config: Value,
}

/// The MCP servers the service holds for each attached Session, by name.
///
/// The service ends a Session's servers with its last window, and a restarted
/// one never had them. So whenever this connection's window is released or
/// lost, what it registered is forgotten here and registered again when next
/// needed; registering an unchanged server twice changes nothing.
#[derive(Debug, Default)]
pub(super) struct RegisteredMcp(Mutex<BTreeMap<SessionId, BTreeMap<String, Value>>>);

impl RegisteredMcp {
    /// Record `server` as sent for `session`; false when it already is.
    pub(super) async fn reserve(&self, session: &SessionId, server: &McpRegistration) -> bool {
        let mut sessions = self.0.lock().await;
        let servers = sessions.entry(session.clone()).or_default();
        servers.insert(server.name.clone(), server.config.clone()) != Some(server.config.clone())
    }

    pub(super) async fn forget(&self, session: &SessionId) {
        self.0.lock().await.remove(session);
    }
}
