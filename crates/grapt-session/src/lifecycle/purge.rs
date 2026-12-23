//! What a deleted Session leaves behind, decided once per deletion.
//!
//! A deletion removes the Session's rows, then every instruction blob and
//! artifact file nothing else names. Descendants are the exception: a fork
//! copies its conversation but reads instructions, usage already billed to its
//! parent and its own ancestry through the parent's log, and every child is
//! limited by its parent's permissions. While one survives those rows stay,
//! without conversation text, and go with the last of them.

use super::SessionLifecycleError;
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::purge::{visit_digests, InheritedRows, NamedDigests};
use grapt_store::{EventStore, GovernedTransaction};
use grapt_types::{SessionId, Timestamp};
use std::collections::{HashMap, HashSet};

/// What a fork reads from an ancestor's log up to where it forked: ancestry,
/// the instruction fold, and the attempts and usage its copy must not bill
/// again.
const HISTORY: &[&str] = &[
    "session.forked",
    "session.instructions.updated",
    "session.compaction.ended",
    "session.moved",
    "session.revert.committed",
    "session.input.promoted",
    "session.assistant-message.opened",
    "session.usage.observed",
];

/// What limits the permissions of every descendant, fork or subagent, as
/// [`crate::SessionStore::ancestor`] reads it.
const STANDING: &[&str] = &[
    "session.created",
    "session.agent.selected",
    "session.preset.selected",
];

/// Remove `session`, whose tombstone `tx` has just appended, and any already
/// deleted ancestor it was the last descendant to need. Files go before the
/// commit: a failure rolls the deletion back and the user can repeat it, where
/// the other order could report success and strand the text.
pub(super) fn purge(
    tx: &GovernedTransaction<'_>,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    last_event: Timestamp,
) -> Result<(), SessionLifecycleError> {
    let family = Family::read(tx)?;
    let mut named = NamedDigests::new();
    let mut visited = HashSet::new();
    let mut next = Some(session.as_str());
    while let Some(target) = next.filter(|target| visited.insert(*target)) {
        if target == session.as_str() || family.purged.contains(target) {
            let inherited = family.inherited.get(target).map(|through| InheritedRows {
                through: *through,
                history: HISTORY,
                standing: STANDING,
            });
            let target = target
                .parse()
                .map_err(|_| SessionLifecycleError::Identity)?;
            named.extend(EventStore::purge_session_within(tx, &target, inherited)?);
        }
        next = family
            .parents
            .get(target)
            .map(|(parent, _)| parent.as_str());
    }
    reclaim(tx, artifacts, named, last_event)
}

/// Every Session's parent, and what each deletion must leave its descendants.
struct Family {
    /// Child to its parent, and the parent sequence it inherits history
    /// through: negative for a subagent or a fork of nothing.
    parents: HashMap<String, (String, i64)>,
    /// Sessions a deletion already erased. One the offline cleanup only
    /// tombstoned keeps its rows and is never listed.
    purged: HashSet<String>,
    /// The highest sequence a surviving descendant still reads, by ancestor.
    inherited: HashMap<String, i64>,
}

impl Family {
    fn read(tx: &GovernedTransaction<'_>) -> Result<Self, SessionLifecycleError> {
        let mut statement = tx.prepare(
            "SELECT aggregate_id FROM event WHERE aggregate_family='session'
               AND type IN ('session.deleted.1','session.deleted.2')",
        )?;
        let deleted: HashSet<String> = statement
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        let mut statement = tx.prepare(
            "SELECT aggregate_id,
               CASE WHEN json_valid(data) THEN
                 COALESCE(json_extract(data,'$.parentID'), json_extract(data,'$.info.parentID')) END,
               CASE WHEN json_valid(data) THEN json_extract(data,'$.parentSeq') END
             FROM event WHERE aggregate_family='session'
               AND type IN ('session.created.1','session.forked.2')",
        )?;
        let mut parents: HashMap<String, (String, i64)> = HashMap::new();
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            // One Session's damaged row must not keep another from being deleted.
            let Ok(parent) = row.get::<_, String>(1) else {
                continue;
            };
            // A fork's seed names the same parent, without a sequence.
            let through = row.get(2).unwrap_or(-1);
            let link = parents
                .entry(row.get(0)?)
                .or_insert_with(|| (parent.clone(), through));
            if through > link.1 {
                *link = (parent, through);
            }
        }
        let mut inherited: HashMap<String, i64> = HashMap::new();
        for survivor in parents.keys().filter(|child| !deleted.contains(*child)) {
            let mut climbed = HashSet::new();
            let mut child = survivor;
            let mut forked = true;
            while let Some((parent, through)) = parents.get(child).filter(|_| climbed.insert(child))
            {
                // Past a child that inherited nothing, only limits carry on.
                forked &= *through >= 0;
                let through = if forked { *through } else { -1 };
                let held = inherited.entry(parent.clone()).or_insert(through);
                *held = through.max(*held);
                child = parent;
            }
        }
        Ok(Self {
            parents,
            purged: EventStore::purged_sessions_within(tx)?,
            inherited,
        })
    }
}

/// Delete the blobs and artifact files only the purged rows led to.
fn reclaim(
    tx: &GovernedTransaction<'_>,
    artifacts: &FilesystemArtifactStore,
    named: NamedDigests,
    last_event: Timestamp,
) -> Result<(), SessionLifecycleError> {
    let reached = reachable(artifacts, named)?;
    let mut orphans = reached.clone();
    EventStore::retain_unreferenced_within(tx, &mut orphans)?;
    // An artifact that stays keeps the artifacts it names.
    let mut kept: NamedDigests = reached.difference(&orphans).cloned().collect();
    if !orphans.is_empty() {
        // Undo manifests and nested tool results name files no row names.
        let mut statement = tx.prepare(
            "SELECT data FROM event WHERE aggregate_family='session'
               AND (type='session.patch.receipt.1' OR (type='session.tool.terminal.1'
                 AND aggregate_id IN (SELECT aggregate_id FROM event
                   WHERE aggregate_family='session' AND type='session.tool.nested.started.1')))",
        )?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            if let rusqlite::types::ValueRef::Text(data) = row.get_ref(0)? {
                visit_digests(data, |digest| {
                    kept.insert(digest.to_owned());
                });
            }
        }
    }
    for digest in reachable(artifacts, kept)? {
        orphans.remove(&digest);
    }
    let blobs: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='instruction_blob')",
        [],
        |row| row.get(0),
    )?;
    for digest in orphans.iter().filter(|_| blobs) {
        tx.execute("DELETE FROM instruction_blob WHERE hash=?1", [digest])?;
    }
    Ok(artifacts.reclaim(&orphans, last_event)?)
}

/// `named` and every artifact reachable from it through stored contents.
fn reachable(
    artifacts: &FilesystemArtifactStore,
    named: NamedDigests,
) -> Result<NamedDigests, SessionLifecycleError> {
    let mut pending: Vec<String> = named.iter().cloned().collect();
    let mut reached = named;
    while let Some(digest) = pending.pop() {
        for nested in artifacts
            .named_within(&digest)
            .map_err(grapt_store::artifact::ReclaimError::File)?
        {
            if reached.insert(nested.clone()) {
                pending.push(nested);
            }
        }
    }
    Ok(reached)
}
