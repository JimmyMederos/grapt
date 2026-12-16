//! Read durable nested effects which still need reconciliation.

use grapt_store::event::session_tool_terminal::StoredTerminal;
use grapt_store::EventStore;
use grapt_types::{SessionId, ToolCallId};

/// What a Session blocked by an orphaned nested start tells its user: the run
/// that was lost, and the way out.
pub const ORPHANED_REFUSAL: &str = "an earlier tool run was lost before its result was recorded; run /reconcile to record it as unknown and continue";

/// Why a Session cannot proceed without reconciling orphaned nested effects.
#[derive(Debug)]
pub enum OrphanedEffectsError {
    Scan(OrphanScan),
    Orphaned,
}

impl std::fmt::Display for OrphanedEffectsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Scan(scan) => scan.fmt(formatter),
            Self::Orphaned => formatter.write_str(ORPHANED_REFUSAL),
        }
    }
}

impl std::error::Error for OrphanedEffectsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Scan(scan) => Some(scan),
            Self::Orphaned => None,
        }
    }
}

impl From<OrphanScan> for OrphanedEffectsError {
    fn from(scan: OrphanScan) -> Self {
        Self::Scan(scan)
    }
}

impl From<OrphanedEffectsError> for String {
    fn from(error: OrphanedEffectsError) -> Self {
        error.to_string()
    }
}

pub fn require_resolved_effects(
    store: &EventStore,
    session: &SessionId,
) -> Result<(), OrphanedEffectsError> {
    if orphaned_nested(store, session)?.is_empty() {
        Ok(())
    } else {
        Err(OrphanedEffectsError::Orphaned)
    }
}

/// Why a Session's lost tool runs could not be listed.
#[derive(Debug, thiserror::Error)]
pub enum OrphanScan {
    /// The history could not be read just now; a later read may succeed.
    #[error("{0}")]
    Unreadable(#[source] rusqlite::Error),
    /// The history is corrupt or holds more than reconciliation may settle;
    /// `/reconcile` refuses it the same way.
    #[error("{0}")]
    Unsettleable(String),
}

impl From<OrphanScan> for String {
    fn from(scan: OrphanScan) -> Self {
        scan.to_string()
    }
}

/// Nested starts with no terminal, oldest first: what process loss left
/// running. An unknown outcome is a terminal; it settles admission, not the
/// effect, so the model sees its notice and undo keeps its own preconditions.
pub fn orphaned_nested(
    store: &EventStore,
    session: &SessionId,
) -> Result<Vec<(grapt_types::PhysicalAttemptId, ToolCallId)>, OrphanScan> {
    let unsettleable = |reason: &str| OrphanScan::Unsettleable(reason.to_owned());
    // One streaming cursor, no transcript cut and no lifetime-sized collection:
    // only unresolved starts are held, each with its seq for ordering. A
    // larger unresolved set than reconciliation may settle is itself
    // quarantine, never permission to discard.
    let mut pending = std::collections::BTreeMap::new();
    let terminal = grapt_store::stored_terminal::bounded_column("data");
    let mut statement = store
        .connection()
        .prepare(&format!(
            "SELECT seq, type, CASE WHEN type = 'session.tool.terminal.1' THEN NULL ELSE data END,
                CASE WHEN type = 'session.tool.terminal.1' THEN {terminal} END
         FROM event WHERE aggregate_family = 'session'
         AND aggregate_id = ?1 AND type IN ('session.tool.nested.started.1', 'session.tool.terminal.1')
         ORDER BY seq"
        ))
        .map_err(OrphanScan::Unreadable)?;
    let mapped = statement
        .query_map([session.as_str()], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(2)?,
                grapt_store::stored_terminal::classify_optional(row, 3)?,
            ))
        })
        .map_err(OrphanScan::Unreadable)?;
    for row in mapped {
        let (seq, nested, terminal) = row.map_err(OrphanScan::Unreadable)?;
        if seq < 0 {
            return Err(unsettleable("tool effect has negative sequence"));
        }
        if let Some(data) = nested {
            let value = serde_json::from_str(&data)
                .map_err(|_| unsettleable("nested admission is not JSON"))?;
            let fact = grapt_store::event::session_tool_nested::decode(&value)
                .map_err(|_| unsettleable("nested admission is corrupt"))?;
            let key = (fact.attempt().clone(), fact.call().clone());
            if pending.insert(key, seq).is_some() {
                return Err(unsettleable("nested admission is duplicated"));
            }
            if pending.len() > grapt_runtime::MAX_ORPHANED_NESTED {
                return Err(unsettleable(
                    "unresolved nested effects exceed what /reconcile may settle; this session cannot continue",
                ));
            }
        } else if let Some(StoredTerminal::Readable(fact)) = terminal {
            // An unreadable terminal settles nothing: its start stays an
            // orphan, which /reconcile settles once with an unknown effect.
            pending.remove(&(fact.attempt().clone(), fact.call().clone()));
        }
    }
    let mut order: Vec<_> = pending.into_iter().collect();
    order.sort_by_key(|(_, seq)| *seq);
    Ok(order.into_iter().map(|(key, _)| key).collect())
}
