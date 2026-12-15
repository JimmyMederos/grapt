//! Strictly-decoded READS of the operation table.
//!
//! Separated from `service.rs` because they are the half that takes no
//! transaction: every one of them answers a question about a stored operation
//! and writes nothing. Keeping them beside the transitions made one file carry
//! two different responsibilities, and the file grew past this workspace's
//! module ceiling saying so.
//!
//! They still fail closed exactly as the transitions do — each goes through the
//! same strict `decode_row`, so a malformed persisted value is `Corruption`
//! here too and no caller ever acts on a raw string.

use super::*;

/// The generation THIS runtime should start operations under.
///
/// One past the highest any operation has ever recorded, so a process that
/// replaces another cannot reuse its predecessor's generation and cannot be
/// mistaken for it by [`settle_dead_generation_on`]. Derived from the
/// durable rows rather than kept as separate state: a counter that could
/// drift from the rows it describes would be a second, disagreeable truth.
pub fn next_generation_on(store: &EventStore) -> Result<RuntimeGeneration, SubagentError> {
    let connection = store.connection();
    let installed: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master
             WHERE type = 'table' AND name = 'subagent_operation')",
        [],
        |row| row.get(0),
    )?;
    if !installed {
        return Ok(RuntimeGeneration::new(1));
    }
    let highest: Option<i64> = connection.query_row(
        "SELECT MAX(MAX(COALESCE(generation, 0), COALESCE(run_generation, 0)))
             FROM subagent_operation",
        [],
        |row| row.get(0),
    )?;
    let highest = u64::try_from(highest.unwrap_or(0))
        .unwrap_or(0)
        .max(followup::highest_generation(connection)?);
    Ok(RuntimeGeneration::new(highest.saturating_add(1)))
}

/// The operation this Session is the CHILD of, if it is one.
///
/// This is the read that lets a caller ask "is this Session somebody's
/// subagent child?" before treating it as an ordinary Session. The
/// admission already records `child_session_id`; nothing until now could
/// ask the question in that direction, which is why a child could be
/// addressed exactly like any other Session.
///
/// A child has one initial operation and may have explicitly bound
/// successors. Every retained link is checked; unrelated duplicate rows,
/// missing predecessors and malformed state refuse instead of selecting
/// an arbitrary latest operation.
///
/// Reads against a store where no operation has ever been admitted: the
/// table is installed by [`ensure_schema_on`] at the first admission,
/// and its absence means precisely that no Session is a child.
pub fn child_operation_on(
    store: &EventStore,
    child: &SessionId,
) -> Result<Option<(SubagentOperationId, OperationStatus)>, SubagentError> {
    Ok(child_context_on(store, child)?.map(|context| (context.operation, context.status)))
}

/// Resolve a child through the durable owner, including its immutable parent
/// and delivery mode. Unlinked child bindings and malformed runs refuse.
pub fn child_context_on(
    store: &EventStore,
    child: &SessionId,
) -> Result<Option<ChildOperationContext>, SubagentError> {
    followup::child_context_within(store.connection(), child)
}
