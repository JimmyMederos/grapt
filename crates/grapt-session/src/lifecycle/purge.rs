//! What a deleted Session leaves behind, decided once per deletion.
//!
//! A deletion removes the Session's rows, then every instruction blob and
//! artifact file nothing else names. Descendants are the exception: a fork
//! copies its conversation but reads instructions, usage already billed to its
//! parent and its own ancestry through the parent's log, and every child is
//! limited by its parent's permissions. While one survives those rows stay,
//! without conversation text, and go with the last of them.
//!
//! The files go after the commit. What a deletion owes is recorded before it,
//! and [`finish_erasure`] settles every record, whichever process left it.

use super::SessionLifecycleError;
use grapt_store::artifact::{FilesystemArtifactStore, Owed};
use grapt_store::purge::{visit_digests, InheritedRows, NamedDigests};
use grapt_store::{EventStore, GovernedTransaction};
use grapt_types::SessionId;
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

/// What limits the permissions of every descendant, fork or subagent, and what
/// chooses the prompt-cache lifetime of one not yet pinned, as
/// [`crate::SessionStore::ancestor`] reads it.
const STANDING: &[&str] = &[
    "session.created",
    "session.agent.selected",
    "session.preset.selected",
    "session.launched",
    "session.prompt-cache.pinned",
];

/// The files a deletion leaves to remove once it has committed.
pub(super) struct Orphans {
    files: NamedDigests,
    erased: HashSet<String>,
}

impl Orphans {
    /// Delete them now, while the thread that commits events is this one, so
    /// the check that nothing names them still stands. Whatever stays, for any
    /// reason, stays recorded for [`finish_erasure`].
    pub(super) fn remove(&self, artifacts: &FilesystemArtifactStore) {
        // The deletion has committed: a file that will not go is not its
        // failure, and the caller's next step tries again and reports it.
        let _retried = artifacts.reclaim(&self.files, &self.erased);
    }
}

/// Remove `session`, whose tombstone `tx` has just appended, and any already
/// deleted ancestor it was the last descendant to need, and record what is
/// left to do after `tx` commits.
pub(super) fn purge(
    tx: &GovernedTransaction<'_>,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    derived: NamedDigests,
) -> Result<Orphans, SessionLifecycleError> {
    let family = Family::read(tx)?;
    let mut named = derived;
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
    let files = orphans(tx, artifacts, named)?;
    let blobs: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='instruction_blob')",
        [],
        |row| row.get(0),
    )?;
    for digest in files.iter().filter(|_| blobs) {
        tx.execute("DELETE FROM instruction_blob WHERE hash=?1", [digest])?;
    }
    artifacts
        .owe(session, &files)
        .map_err(SessionLifecycleError::Artifacts)?;
    Ok(Orphans {
        files,
        erased: EventStore::purged_sessions_within(tx)?,
    })
}

/// What deletions still owe after an attempt to finish them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Owing {
    Nothing,
    /// Files that other unfinished work may still name, or whose other users
    /// are busy.
    Files,
    /// The database file still holds deleted rows; a reader is in the way.
    Rows,
}

/// Do what deletions still owe: remove files nothing names any more, remove
/// the migration backups that hold deleted Sessions, and rewrite the database
/// file. A deletion that never committed owes nothing, and its Session keeps
/// everything. `forget` drops what the caller keeps about the files given it,
/// which are gone; it returns false when it must be asked again. Run this on
/// the thread that commits events, and again later until it answers
/// [`Owing::Nothing`].
pub fn finish_erasure(
    store: &mut EventStore,
    artifacts: &FilesystemArtifactStore,
    forget: impl FnOnce(&NamedDigests) -> std::io::Result<bool>,
) -> Result<Owing, SessionLifecycleError> {
    let mut committed = Vec::new();
    let mut unreadable = false;
    for owed in artifacts.owed().map_err(SessionLifecycleError::Artifacts)? {
        let Some(session) = &owed.session else {
            unreadable = true;
            artifacts
                .set_aside(&owed)
                .map_err(SessionLifecycleError::Artifacts)?;
            continue;
        };
        // Set by the transaction that deleted the rows, so true exactly when
        // that committed. Only this thread writes, so it holds below too.
        if EventStore::is_purged(store.connection(), session)? {
            committed.push(owed);
        } else {
            artifacts
                .settle(&owed)
                .map_err(SessionLifecycleError::Artifacts)?;
        }
    }
    // Neither may keep the other from being tried.
    let files = finish_files(store, artifacts, &committed, forget);
    let rows = finish_rows(store, artifacts, &committed);
    let owing = match (files?, rows?) {
        (_, false) => Owing::Rows,
        (false, true) => Owing::Files,
        (true, true) => Owing::Nothing,
    };
    if unreadable {
        return Err(SessionLifecycleError::UnreadableRecord);
    }
    Ok(owing)
}

fn finish_files(
    store: &mut EventStore,
    artifacts: &FilesystemArtifactStore,
    owed: &[Owed],
    forget: impl FnOnce(&NamedDigests) -> std::io::Result<bool>,
) -> Result<bool, SessionLifecycleError> {
    if owed.iter().all(|owed| owed.files.is_none()) {
        return Ok(true);
    }
    let named: NamedDigests = owed
        .iter()
        .filter_map(|owed| owed.files.as_ref())
        .flatten()
        .cloned()
        .collect();
    // A row written since may name one again. This reads only; dropping it
    // changes nothing.
    let tx = store.governed_transaction()?;
    let mut files = orphans(&tx, artifacts, named)?;
    let erased = EventStore::purged_sessions_within(&tx)?;
    drop(tx);
    let kept = artifacts
        .reclaim(&files, &erased)
        .map_err(SessionLifecycleError::Artifacts)?;
    files.retain(|digest| !kept.contains(digest));
    if !forget(&files).map_err(SessionLifecycleError::Artifacts)? {
        return Ok(false);
    }
    let mut finished = true;
    for owed in owed {
        match &owed.files {
            Some(files) if files.is_disjoint(&kept) => artifacts
                .settle(owed)
                .map_err(SessionLifecycleError::Artifacts)?,
            Some(_) => finished = false,
            None => {}
        }
    }
    Ok(finished)
}

fn finish_rows(
    store: &EventStore,
    artifacts: &FilesystemArtifactStore,
    owed: &[Owed],
) -> Result<bool, SessionLifecycleError> {
    let mut rewrites = owed.iter().filter(|owed| owed.files.is_none()).peekable();
    if rewrites.peek().is_none() {
        return Ok(true);
    }
    // A backup that will not go is no reason to leave the text in the file.
    let discarded = store.discard_migration_backups();
    let rewritten = store.rewrite_file()?;
    discarded?;
    if !rewritten {
        return Ok(false);
    }
    for owed in rewrites {
        artifacts
            .settle(owed)
            .map_err(SessionLifecycleError::Artifacts)?;
    }
    Ok(true)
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

/// What `named` leads to, through stored contents too, that no row leads to.
fn orphans(
    tx: &GovernedTransaction<'_>,
    artifacts: &FilesystemArtifactStore,
    named: NamedDigests,
) -> Result<NamedDigests, SessionLifecycleError> {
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
    Ok(orphans)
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
            .map_err(SessionLifecycleError::Artifacts)?
        {
            if reached.insert(nested.clone()) {
                pending.push(nested);
            }
        }
    }
    Ok(reached)
}
