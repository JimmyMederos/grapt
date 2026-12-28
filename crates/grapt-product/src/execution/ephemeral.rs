//! Fail closed on executable integrations before volatile execution planning.
use super::*;

#[derive(Debug, thiserror::Error)]
pub(super) enum EphemeralError {
    #[error("{0}")]
    Gateway(#[from] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    Sql(#[from] rusqlite::Error),
    #[error("{0}")]
    Instructions(#[from] grapt_session::instruction::InstructionError),
    #[error("ephemeral execution requires an in-memory Inbox without attached databases")]
    PersistentInbox,
    #[error("ephemeral execution requires memory-only SQLite temporary storage")]
    PersistentTemp,
    #[error("ephemeral sessions do not support existing or child sessions")]
    Child,
    #[error("ephemeral sessions do not support StateEngine continuity or native mail bindings")]
    Seat,
    #[error("ephemeral sessions do not support configured MCP servers")]
    Mcp,
    #[error("ephemeral sessions do not support configured plugins")]
    Plugins,
    #[error("{0}")]
    Sources(String),
    #[error("{0}")]
    McpConfig(#[from] crate::application::connections::McpSnapshotError),
    #[error("{0}")]
    PluginConfig(#[source] crate::plugin_runtime::PluginRuntimeError),
    #[error("{0}")]
    Hooks(#[from] super::plugin::HookError),
}

impl LiveExecutor {
    pub(super) fn require_memory_inbox(gateway: &InboxGateway) -> Result<(), EphemeralError> {
        gateway.exclusive_blocking(|inbox| require_memory_store(inbox.store()))?
    }
}

fn require_memory_store(store: &grapt_store::EventStore) -> Result<(), EphemeralError> {
    let connection = store.connection();
    let persistent: i64 = connection.query_row(
        "SELECT COUNT(*) FROM pragma_database_list \
                 WHERE file <> '' OR name NOT IN ('main', 'temp')",
        [],
        |row| row.get(0),
    )?;
    let journal: String = connection.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    if persistent != 0 || journal != "memory" {
        return Err(EphemeralError::PersistentInbox);
    }
    connection.pragma_update(None, "temp_store", 2_i64)?;
    let temporary: i64 = connection.pragma_query_value(None, "temp_store", |row| row.get(0))?;
    if temporary != 2 {
        return Err(EphemeralError::PersistentTemp);
    }
    Ok(())
}

impl LiveLocation {
    pub(super) fn require_ephemeral_config(
        &self,
        session: &SessionId,
        record: &grapt_session::SessionRecord,
    ) -> Result<(), EphemeralError> {
        if !self.ephemeral {
            return Ok(());
        }
        if record.parent.is_some() {
            return Err(EphemeralError::Child);
        }
        let gateway = self.access.gateway();
        let identity = session.clone();
        let bound = gateway.exclusive_blocking(move |inbox| {
            grapt_session::instruction::InstructionService::entries(inbox.store(), &identity).map(
                |entries| {
                    entries.iter().any(|entry| {
                        matches!(
                            entry.key.as_str(),
                            "stateengine-identity" | "stateengine-packet"
                        )
                    })
                },
            )
        })??;
        if bound {
            return Err(EphemeralError::Seat);
        }
        let directory = record.placement.directory();
        let sources = crate::application::session_config::sources_via_gateway(
            &gateway,
            session,
            &self.service_root,
            Path::new(directory),
        )
        .map_err(|error| EphemeralError::Sources(error.to_string()))?;
        let mcp = crate::application::connections::McpSnapshot::read_explicit(&sources, directory)
            .map_err(EphemeralError::McpConfig)?;
        if !mcp.declared.is_empty() || !mcp.blocked.is_empty() || !mcp.codemode_servers.is_empty() {
            return Err(EphemeralError::Mcp);
        }
        let plugins = crate::plugin_runtime::resolve_sources(&sources)
            .map_err(EphemeralError::PluginConfig)?;
        if !plugins.active.is_empty()
            || !plugins.blocked.is_empty()
            || self.governance.plugins.generation().is_some()
        {
            return Err(EphemeralError::Plugins);
        }
        // The volatile loader checks declarations without constructing a command
        // environment. Retain no hook runtime; no lifecycle callback is attached.
        self.load_hooks(Path::new(directory))?;
        Ok(())
    }
}
