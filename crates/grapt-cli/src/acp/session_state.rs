//! The session and registrations held by an ACP connection.
use super::catalog::{Catalog, ModelRef};
use grapt_types::SessionId;
use serde_json::Value;

#[derive(Debug, Clone)]
pub(crate) struct AttachedSession {
    pub(crate) id: SessionId,
    pub(crate) cwd: String,
    pub(crate) catalog: Catalog,
    pub(crate) model: ModelRef,
    pub(crate) agent: String,
    pub(crate) session_mode: grapt_types::SessionMode,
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
