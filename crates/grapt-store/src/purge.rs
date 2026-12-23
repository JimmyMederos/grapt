//! Physical removal of a deleted Session's rows.
//!
//! `session.deleted` alone only hides a Session: every prompt, title and
//! instruction stays readable in the file. This module removes the rows, in
//! the transaction that appends the tombstone, so a deletion that commits has
//! removed them. `secure_delete` is on for every writer connection, so the
//! freed cells are zeroed in the pages the commit writes. Copies the file and
//! its WAL still hold go with [`EventStore::rewrite_file`], and those in older
//! backups with [`EventStore::discard_migration_backups`].
//!
//! What stays for the aggregate is its tombstone, its sequence cursor and its
//! writer row, none of which carries content. The writer row is retired, so
//! nothing still running can append text to a deleted Session.

use crate::persistence::election::{retire, RETIRED};
use crate::persistence::governed::{GovernedTable, GovernedTransaction};
use crate::write::{EventStore, WriteError};
use crate::AggregateId;
use grapt_types::SessionId;
use rusqlite::{types::ValueRef, Connection};
use serde_json::json;
use std::collections::HashSet;

mod rewrite;
pub use rewrite::RewriteError;

/// The rows of a deleted Session its surviving descendants still read, by
/// event kind at every version. None may carry conversation, except a
/// compaction and the seed, whose text is blanked.
#[derive(Debug, Clone, Copy)]
pub struct InheritedRows<'a> {
    /// The highest sequence a surviving fork inherits history through; negative
    /// when none does.
    pub through: i64,
    /// Kinds kept up to that sequence.
    pub history: &'a [&'a str],
    /// Kinds kept at any sequence.
    pub standing: &'a [&'a str],
}

/// The seed fields that place a Session and limit its descendants. The rest,
/// its title among them, are the user's text or derived from it.
const SEED_FIELDS: &[&str] = &[
    "id",
    "projectID",
    "directory",
    "workspaceID",
    "parentID",
    "agent",
    "model",
    "version",
    "time",
];

/// Digests named by stored rows. Instruction blobs and artifacts share one
/// spelling, 64 lowercase hex digits, wherever a payload nests them.
pub type NamedDigests = HashSet<String>;

const OPERATIONS: &str = "SELECT operation_id FROM subagent_operation WHERE parent_session_id=?1";
const SHELLS: &str = "SELECT operation_id FROM product_shell_binding
     WHERE CASE WHEN json_valid(metadata) THEN json_extract(metadata,'$.sessionID') END = ?1";

/// Rows a Session owns in tables without a plain `session_id` column, children
/// before the rows they reference: the table, the other table its filter reads
/// and the filter. `{operations}` and `{shells}` are the queries above.
///
/// Follow-ups and the runs they started carry identities only, and link the
/// runs of one child into a chain. They belong to the parent of that child, so
/// they outlive whichever sibling sent the message.
const OWNED: &[(&str, &str, &str)] = &[
    (
        "event",
        "form_request",
        "aggregate_family='form' AND aggregate_id IN
         (SELECT id FROM form_request WHERE session_id=?1)",
    ),
    (
        "permission_http_request",
        "permission_request",
        "id IN (SELECT id FROM permission_request WHERE session_id=?1)",
    ),
    (
        "permission_http_rule_revocation",
        "permission_request",
        "permission_id IN (SELECT id FROM permission_request WHERE session_id=?1)",
    ),
    (
        "subagent_run",
        "subagent_operation",
        "operation_id IN ({operations}) OR predecessor_id IN ({operations})",
    ),
    (
        "subagent_followup",
        "subagent_operation",
        "child_session_id IN
         (SELECT child_session_id FROM subagent_operation WHERE parent_session_id=?1)",
    ),
    (
        "subagent_operation",
        "subagent_operation",
        "parent_session_id=?1",
    ),
    (
        "shell_artifact",
        "product_shell_binding",
        "artifact_id IN (SELECT artifact_id FROM shell_operation WHERE operation_id IN ({shells}))",
    ),
    (
        "shell_operation",
        "product_shell_binding",
        "operation_id IN ({shells})",
    ),
    (
        "product_shell_binding",
        "product_shell_binding",
        "operation_id IN ({shells})",
    ),
    (
        "compaction_window_cache",
        "compaction_window_cache",
        "aggregate_family='session' AND aggregate_id=?1",
    ),
    (
        "compaction_cache_watermark",
        "compaction_cache_watermark",
        "aggregate_family='session' AND aggregate_id=?1",
    ),
];

/// Superseded copies of `subagent_operation` a migration set aside. The oldest
/// shape names no Session, so its rows cannot be attributed.
const SUPERSEDED: &[&str] = &[
    "subagent_operation_legacy_synthetic",
    "subagent_operation_pre_delivery_settlement",
];

/// A deleted child's runs stay in its parent's list, as cancelled: the row is
/// how siblings and the parent know the child existed. What it was asked and
/// what it answered go.
const BLANK_CHILD: &str = "UPDATE subagent_operation SET description='(deleted)',
       status='cancelled', reason='interrupted', generation=NULL, output=NULL,
       artifact_id=NULL, artifact_length=NULL, artifact_digest=NULL,
       artifact_disposition=NULL, error=NULL, evidence=NULL,
       delivery_settlement=CASE WHEN delivery_settlement IS NOT NULL THEN 'failed' END
     WHERE child_session_id=?1";

/// Text columns of the imported `session` table. Its rows stay because the
/// immutable list baseline names them as its lineage source.
const IMPORTED_TEXT: &[(&str, &str)] = &[
    ("title", "''"),
    ("slug", "''"),
    ("share_url", "NULL"),
    ("summary_diffs", "NULL"),
    ("metadata", "NULL"),
    ("revert", "NULL"),
    ("permission", "NULL"),
];

impl EventStore {
    /// Remove `session`'s stored rows inside the transaction that deleted it,
    /// keeping its tombstone and whatever `inherited` names. Returns every
    /// digest the rows named, for [`Self::retain_unreferenced_within`].
    pub fn purge_session_within(
        tx: &GovernedTransaction<'_>,
        session: &SessionId,
        inherited: Option<InheritedRows<'_>>,
    ) -> Result<NamedDigests, WriteError> {
        // References between the tables below are settled together at COMMIT.
        tx.pragma_update(None, "defer_foreign_keys", true)?;
        let mut named = NamedDigests::new();
        for (table, reads, filter) in OWNED {
            if !columns(tx, table)?.is_empty() && !columns(tx, reads)?.is_empty() {
                let filter = filter
                    .replace("{operations}", OPERATIONS)
                    .replace("{shells}", SHELLS);
                drain(tx, table, &filter, session, &mut named)?;
            }
        }
        for table in SUPERSEDED {
            for side in ["parent_session_id", "child_session_id"] {
                if columns(tx, table)?.iter().any(|column| column == side) {
                    drain(tx, table, &format!("{side}=?1"), session, &mut named)?;
                }
            }
        }
        if !columns(tx, "subagent_operation")?.is_empty() {
            let child = "child_session_id=?1";
            collect(tx, "subagent_operation", child, session, &mut named)?;
            tx.execute(BLANK_CHILD, [session.as_str()])?;
        }
        for table in tables_with(tx, "session_id")? {
            // Identity and age only, and its own trigger makes it immutable.
            if table != "session_list_legacy_baseline" {
                drain(tx, &table, "session_id=?1", session, &mut named)?;
            }
        }
        blank_imported(tx, session)?;
        purge_events(tx, session, inherited, &mut named)?;
        retire(tx, tx.gate(), &AggregateId::Session(session.clone()))?;
        Ok(named)
    }

    /// The Sessions whose history [`Self::purge_session_within`] removed.
    pub fn purged_sessions_within(
        tx: &GovernedTransaction<'_>,
    ) -> Result<HashSet<String>, WriteError> {
        let mut statement = tx.prepare(
            "SELECT aggregate_id FROM aggregate_writer
             WHERE aggregate_family='session' AND owner_id=?1",
        )?;
        let sessions = statement.query_map([RETIRED], |row| row.get(0))?;
        Ok(sessions.collect::<rusqlite::Result<_>>()?)
    }

    /// Whether [`Self::purge_session_within`] removed `session`'s history, so
    /// what it once recorded can no longer be checked.
    pub fn is_purged(conn: &Connection, session: &SessionId) -> rusqlite::Result<bool> {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM aggregate_writer
             WHERE aggregate_family='session' AND aggregate_id=?1 AND owner_id=?2)",
            [session.as_str(), RETIRED],
            |row| row.get(0),
        )
    }

    /// Drop from `named` every digest a stored row still names, leaving what
    /// nothing in the database refers to. Reads each remaining event once.
    pub fn retain_unreferenced_within(
        tx: &GovernedTransaction<'_>,
        named: &mut NamedDigests,
    ) -> Result<(), WriteError> {
        let mut sources = vec!["SELECT data FROM event WHERE data IS NOT NULL".to_owned()];
        for column in ["artifact_id", "initial_values", "current_values"] {
            for table in tables_with(tx, column)? {
                sources.push(format!(
                    "SELECT \"{column}\" FROM \"{table}\" WHERE \"{column}\" IS NOT NULL"
                ));
            }
        }
        for source in sources {
            let mut statement = tx.prepare(&source)?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                if named.is_empty() {
                    return Ok(());
                }
                visit_digests(bytes(row.get_ref(0)?), |digest| {
                    named.remove(digest);
                });
            }
        }
        Ok(())
    }
}

/// Call `visit` with each run of exactly 64 lowercase hex digits in `text`.
pub fn visit_digests(text: &[u8], mut visit: impl FnMut(&str)) {
    let other = |byte: &u8| !matches!(byte, b'0'..=b'9' | b'a'..=b'f');
    // Such a run covers one of every 64 bytes, so the rest are never read: a
    // deletion scans the whole store for the digests it wants to free.
    let mut at = 63;
    while let Some((before, rest)) = text.split_at_checked(at) {
        let length = rest.iter().position(other).unwrap_or(rest.len());
        if length > 0 {
            let start = before.iter().rposition(other).map_or(0, |last| last + 1);
            let run = text.get(start..at + length).unwrap_or_default();
            if let (64, Ok(digest)) = (run.len(), std::str::from_utf8(run)) {
                visit(digest);
            }
        }
        at += length + 64;
    }
}

fn purge_events(
    tx: &GovernedTransaction<'_>,
    session: &SessionId,
    inherited: Option<InheritedRows<'_>>,
    named: &mut NamedDigests,
) -> Result<(), WriteError> {
    const OWN: &str = "aggregate_family='session' AND aggregate_id=?1";
    collect(tx, "event", OWN, session, named)?;
    let kept = inherited.unwrap_or(InheritedRows {
        through: -1,
        history: &[],
        standing: &[],
    });
    tx.gate().execute(
        tx,
        GovernedTable::Event,
        &format!(
            "DELETE FROM event WHERE {OWN} AND type<>'session.deleted.2'
               AND rtrim(type,'0123456789') NOT IN (SELECT value||'.' FROM json_each(?4))
               AND NOT (seq<=?2 AND
                 rtrim(type,'0123456789') IN (SELECT value||'.' FROM json_each(?3)))"
        ),
        rusqlite::params![
            session.as_str(),
            kept.through,
            json!(kept.history).to_string(),
            json!(kept.standing).to_string()
        ],
    )?;
    tx.gate().execute(
        tx,
        GovernedTable::Event,
        &format!(
            "UPDATE event SET data=json_object('sessionID',?1,'info',json((
               SELECT json_set(json_group_object(field.key,
                   CASE WHEN field.type IN ('object','array') THEN json(field.value)
                     ELSE field.value END),'$.title','')
               FROM json_each(event.data,'$.info') AS field
               WHERE field.key IN (SELECT value FROM json_each(?2)))))
             WHERE {OWN} AND type='session.created.1'"
        ),
        rusqlite::params![session.as_str(), json!(SEED_FIELDS).to_string()],
    )?;
    // A fork needs to know where its parent compacted, never what the summary
    // said. Version 1 is the same boundary spelled with empty text.
    let boundary = json!({
        "sessionID": session.as_str(), "reason": "auto", "text": "", "recent": "",
    });
    tx.gate().execute(
        tx,
        GovernedTable::Event,
        &format!(
            "UPDATE event SET type='session.compaction.ended.1', data=?2
             WHERE {OWN} AND type GLOB 'session.compaction.ended.*'"
        ),
        rusqlite::params![session.as_str(), boundary.to_string()],
    )?;
    Ok(())
}

/// Collect what the matching rows name, then delete them.
fn drain(
    tx: &GovernedTransaction<'_>,
    table: &str,
    filter: &str,
    session: &SessionId,
    named: &mut NamedDigests,
) -> Result<(), WriteError> {
    collect(tx, table, filter, session, named)?;
    let delete = format!("DELETE FROM \"{table}\" WHERE {filter}");
    match GovernedTable::from_name(table) {
        Some(governed) => tx
            .gate()
            .execute(tx, governed, &delete, [session.as_str()])?,
        None => tx.execute(&delete, [session.as_str()])?,
    };
    Ok(())
}

fn collect(
    tx: &GovernedTransaction<'_>,
    table: &str,
    filter: &str,
    session: &SessionId,
    named: &mut NamedDigests,
) -> Result<(), WriteError> {
    let mut statement = tx.prepare(&format!("SELECT * FROM \"{table}\" WHERE {filter}"))?;
    let width = statement.column_count();
    let mut rows = statement.query([session.as_str()])?;
    while let Some(row) = rows.next()? {
        for column in 0..width {
            visit_digests(bytes(row.get_ref(column)?), |digest| {
                named.insert(digest.to_owned());
            });
        }
    }
    Ok(())
}

fn bytes(value: ValueRef<'_>) -> &[u8] {
    match value {
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => bytes,
        ValueRef::Null | ValueRef::Integer(_) | ValueRef::Real(_) => &[],
    }
}

fn blank_imported(tx: &GovernedTransaction<'_>, session: &SessionId) -> Result<(), WriteError> {
    let present = columns(tx, "session")?;
    let assignments: Vec<String> = IMPORTED_TEXT
        .iter()
        .filter(|(column, _)| present.iter().any(|name| name == column))
        .map(|(column, blank)| format!("\"{column}\"={blank}"))
        .collect();
    if !assignments.is_empty() {
        tx.execute(
            &format!(
                "UPDATE \"session\" SET {} WHERE id=?1",
                assignments.join(",")
            ),
            [session.as_str()],
        )?;
    }
    Ok(())
}

fn columns(tx: &GovernedTransaction<'_>, table: &str) -> rusqlite::Result<Vec<String>> {
    let mut statement = tx.prepare("SELECT name FROM pragma_table_info(?1)")?;
    let names = statement.query_map([table], |row| row.get(0))?.collect();
    names
}

fn tables_with(tx: &GovernedTransaction<'_>, column: &str) -> rusqlite::Result<Vec<String>> {
    let mut statement = tx.prepare(
        "SELECT held.name FROM sqlite_schema AS held JOIN pragma_table_info(held.name) AS field
         WHERE held.type='table' AND field.name=?1 ORDER BY held.name",
    )?;
    let names = statement.query_map([column], |row| row.get(0))?.collect();
    names
}

#[cfg(test)]
#[test]
fn a_digest_is_found_wherever_it_lies_and_no_other_length_is() {
    for before in 0..130 {
        for length in [63, 64, 65] {
            let text = [
                ".".repeat(before),
                "a".repeat(length),
                "z".repeat(129 - before),
            ]
            .concat();
            let mut found = Vec::new();
            visit_digests(text.as_bytes(), |digest| found.push(digest.len()));
            assert_eq!(found.len(), usize::from(length == 64), "{before} {length}");
        }
    }
    let digest = "b".repeat(64);
    let mut found = 0;
    visit_digests(
        format!("{digest}-{digest}\u{e9}{digest}").as_bytes(),
        |_| found += 1,
    );
    assert_eq!(found, 3);
}
