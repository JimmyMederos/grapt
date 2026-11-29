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
    pub(crate) mode: String,
}

#[derive(Debug, Clone)]
pub(super) struct McpRegistration {
    pub(super) name: String,
    pub(super) config: Value,
}
