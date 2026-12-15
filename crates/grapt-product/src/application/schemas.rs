//! A fresh store's owner schemas, installed in one commit.
//!
//! On a fresh profile, composition used to create each owner's tables in that
//! owner's own transaction: six commits, each a journal, directory and
//! database sync, all before the service could publish readiness. On a slow
//! or busy disk that alone outran the CLI's launch window. Here a store with
//! none of these tables gets all of them in ONE governed transaction, through
//! each owner's own `*_within` installer, so every owner still decides its
//! own schema. A crash before the commit leaves none of them, and the next
//! start simply runs this again.
//!
//! A store holding any of these tables is not fresh: it may need an owner's
//! upgrade, some of which run their own transaction. It keeps the owners'
//! separate installers, unchanged, and a settled store writes nothing.

use grapt_store::EventStore;

/// Every table an owner installer below creates on a fresh store.
const OWNED_TABLES: &[&str] = &[
    "instruction_blob",
    "instruction_entry",
    "instruction_state",
    "form_request",
    "shell_operation",
    "shell_artifact",
    "product_shell_binding",
    "session_pending",
    "session_message",
    "inbox_legacy_synthetic_audit",
    "session_operation_delivery_pending",
    "subagent_operation",
    "pending_resume",
];

/// Why a fresh store's owner schemas could not be installed in one commit.
#[derive(Debug, thiserror::Error)]
pub(crate) enum FreshSchemaError {
    #[error("{0}")]
    TableNames(#[from] serde_json::Error),
    #[error("fresh schema probe failed: {0}")]
    Probe(#[source] rusqlite::Error),
    #[error("fresh schema transaction refused: {0}")]
    Transaction(#[source] rusqlite::Error),
    #[error("{0}")]
    Instruction(#[from] grapt_session::instruction::InstructionError),
    #[error("{0}")]
    Form(#[from] grapt_store::form::FormError),
    #[error("{0}")]
    Shell(#[from] grapt_store::shell_schema::SchemaError),
    #[error("{0}")]
    Inbox(#[from] grapt_session::inbox::InboxError),
    #[error("{0}")]
    Subagent(#[from] grapt_session::subagent::SubagentError),
    #[error("{0}")]
    AutoResume(#[from] grapt_engine::auto_resume::ResumeError),
    #[error("fresh schema commit failed: {0}")]
    Commit(#[source] rusqlite::Error),
}

impl From<FreshSchemaError> for String {
    fn from(error: FreshSchemaError) -> Self {
        error.to_string()
    }
}

/// Install every owner schema in one transaction when the store has none of
/// them; otherwise do nothing and leave each owner to its own installer.
pub(crate) fn install_fresh(store: &mut EventStore) -> Result<(), FreshSchemaError> {
    let names = serde_json::to_string(OWNED_TABLES)?;
    let present: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'table' AND name IN (SELECT value FROM json_each(?1))",
            [names],
            |row| row.get(0),
        )
        .map_err(FreshSchemaError::Probe)?;
    if present != 0 {
        return Ok(());
    }
    let tx = store
        .governed_transaction()
        .map_err(FreshSchemaError::Transaction)?;
    grapt_session::instruction::InstructionService::ensure_tables_within(&tx)?;
    grapt_store::form::FormService::initialize_within(&tx)?;
    grapt_store::shell_schema::initialize_within(&tx)?;
    grapt_session::inbox::Inbox::ensure_tables(&tx)?;
    grapt_session::subagent::service::ensure_schema_within(&tx)?;
    grapt_engine::auto_resume::ensure_schema_within(&tx)?;
    tx.commit().map_err(FreshSchemaError::Commit)?.discard();
    Ok(())
}
