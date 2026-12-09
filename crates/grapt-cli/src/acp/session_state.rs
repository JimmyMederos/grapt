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
    pub(crate) agent_mode: String,
    pub(crate) session_mode: grapt_types::SessionMode,
}

impl AttachedSession {
    pub(crate) fn mode(&self) -> &str {
        match self.session_mode {
            grapt_types::SessionMode::Plan => self.session_mode.as_str(),
            grapt_types::SessionMode::Implement => &self.agent_mode,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct McpRegistration {
    pub(super) name: String,
    pub(super) config: Value,
}
