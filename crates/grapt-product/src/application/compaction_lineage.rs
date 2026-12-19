//! Process-local, bounded cache of verified compaction lineage prefixes.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use grapt_engine::continuation::artifact_reads::ArtifactDependency;
use grapt_engine::continuation::recent::{ChainCursor, TokenEstimates};
use grapt_store::history_visibility::HistoryVisibility;
use grapt_types::SessionId;

pub(crate) const MAX_CACHED_LINEAGE_SESSIONS: usize = 64;
pub(crate) const MAX_CACHED_LINEAGE_STEPS: usize = 512;
pub(crate) const MAX_CACHED_LINEAGE_SESSION_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const MAX_CACHED_LINEAGE_TOTAL_BYTES: usize = 16 * 1024 * 1024;

/// Public lineage payload materialized for one committed compaction event.
#[derive(Clone)]
pub(crate) struct ReportedCompaction {
    pub(crate) recent: serde_json::Value,
    pub(crate) estimates: Option<TokenEstimates>,
}

impl ReportedCompaction {
    pub(crate) fn approx_bytes(&self) -> usize {
        let recent_bytes = match &self.recent {
            serde_json::Value::String(text) => text.len(),
            serde_json::Value::Object(map) => map
                .values()
                .filter_map(serde_json::Value::as_str)
                .map(str::len)
                .sum(),
            _ => 0,
        };
        recent_bytes.saturating_add(128)
    }
}

/// Complete, bounded verified compaction prefix up through `cursor.after()`.
#[derive(Clone)]
pub(crate) struct CachedPrefix {
    pub(crate) cursor: ChainCursor,
    pub(crate) steps: HashMap<String, Arc<ReportedCompaction>>,
    pub(crate) refs: Vec<(u64, Vec<ArtifactDependency>)>,
    pub(crate) bytes: usize,
}

impl CachedPrefix {
    pub(crate) fn empty() -> Self {
        Self {
            cursor: ChainCursor::new(),
            steps: HashMap::new(),
            refs: Vec::new(),
            bytes: 0,
        }
    }
}

struct CachedLineage {
    visibility: HistoryVisibility,
    prefix: CachedPrefix,
}

#[derive(Default)]
struct LineageEntries {
    sessions: VecDeque<(SessionId, CachedLineage)>,
    total_bytes: usize,
}

impl LineageEntries {
    fn remove_at(&mut self, index: usize) -> Option<(SessionId, CachedLineage)> {
        let removed = self.sessions.remove(index)?;
        self.total_bytes = self.total_bytes.saturating_sub(removed.1.prefix.bytes);
        Some(removed)
    }

    fn push_bounded(&mut self, session: SessionId, lineage: CachedLineage) {
        let incoming = lineage.prefix.bytes;
        while self.sessions.len() >= MAX_CACHED_LINEAGE_SESSIONS
            || self.total_bytes.saturating_add(incoming) > MAX_CACHED_LINEAGE_TOTAL_BYTES
        {
            if self.remove_at(0).is_none() {
                break;
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(incoming);
        self.sessions.push_back((session, lineage));
    }
}

/// Bounded per-Session cache of verified compaction lineage prefixes.
///
/// Keyed by each Session's current [`HistoryVisibility`] so any conversation
/// rewind invalidates the cached prefix immediately. Every warm entry retains
/// its verified `ArtifactRef`s so callers re-validate selection artifacts before
/// serving cached lineage. Never held across SQLite or artifact I/O; failures
/// never enter the cache.
#[derive(Default)]
pub(crate) struct LineageCache {
    entries: Mutex<LineageEntries>,
}

impl LineageCache {
    pub(crate) fn snapshot(
        &self,
        session: &SessionId,
        visibility: &HistoryVisibility,
    ) -> Option<CachedPrefix> {
        let Ok(mut entries) = self.entries.lock() else {
            return None;
        };
        let pos = entries.sessions.iter().position(|(id, _)| id == session)?;
        if entries.sessions[pos].1.visibility != *visibility {
            if visibility.count() >= entries.sessions[pos].1.visibility.count() {
                entries.remove_at(pos);
            }
            return None;
        }
        let entry = entries.remove_at(pos)?;
        let prefix = entry.1.prefix.clone();
        entries.push_bounded(entry.0, entry.1);
        Some(prefix)
    }

    pub(crate) fn invalidate(&self, session: &SessionId) {
        let Ok(mut entries) = self.entries.lock() else {
            return;
        };
        if let Some(pos) = entries.sessions.iter().position(|(id, _)| id == session) {
            entries.remove_at(pos);
        }
    }

    pub(crate) fn store(
        &self,
        session: &SessionId,
        visibility: HistoryVisibility,
        prefix: CachedPrefix,
    ) {
        if prefix.steps.len() > MAX_CACHED_LINEAGE_STEPS
            || prefix.bytes > MAX_CACHED_LINEAGE_SESSION_BYTES
            || prefix.bytes > MAX_CACHED_LINEAGE_TOTAL_BYTES
        {
            return;
        }
        let Ok(mut entries) = self.entries.lock() else {
            return;
        };
        if let Some(pos) = entries.sessions.iter().position(|(id, _)| id == session) {
            if let Some((id, cached)) = entries.remove_at(pos) {
                let replace = if cached.visibility != visibility {
                    visibility.count() >= cached.visibility.count()
                } else {
                    prefix.cursor.after() > cached.prefix.cursor.after()
                };
                if replace {
                    entries.push_bounded(id, CachedLineage { visibility, prefix });
                } else {
                    entries.push_bounded(id, cached);
                }
                return;
            }
        }
        entries.push_bounded(session.clone(), CachedLineage { visibility, prefix });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reported(size: usize) -> Arc<ReportedCompaction> {
        Arc::new(ReportedCompaction {
            recent: serde_json::Value::String("x".repeat(size)),
            estimates: None,
        })
    }

    fn visibility_with_rewinds(
        session: &SessionId,
        count: usize,
    ) -> Result<HistoryVisibility, String> {
        let conn = rusqlite::Connection::open_in_memory().map_err(|e| e.to_string())?;
        conn.execute_batch(
            "CREATE TABLE event (
                id TEXT PRIMARY KEY,
                aggregate_family TEXT NOT NULL,
                aggregate_id TEXT NOT NULL,
                seq INTEGER NOT NULL,
                created INTEGER NOT NULL,
                type TEXT NOT NULL,
                data TEXT NOT NULL
            );",
        )
        .map_err(|e| e.to_string())?;
        for idx in 0..count {
            let p_seq = (idx * 2 + 1) as i64;
            let r_seq = (idx * 2 + 2) as i64;
            let input_id = format!("msg_rw_{idx}");
            let promoted =
                serde_json::json!({ "sessionID": session.as_str(), "inputID": input_id })
                    .to_string();
            let revert = serde_json::json!({
                "sessionID": session.as_str(),
                "to": input_id,
            })
            .to_string();
            conn.execute(
                "INSERT INTO event VALUES (?1,'session',?2,?3,1,'session.input.promoted.1',?4)",
                (format!("evt_p_{idx}"), session.as_str(), p_seq, promoted),
            )
            .map_err(|e| e.to_string())?;
            conn.execute(
                "INSERT INTO event VALUES (?1,'session',?2,?3,2,'session.revert.committed.1',?4)",
                (format!("evt_r_{idx}"), session.as_str(), r_seq, revert),
            )
            .map_err(|e| e.to_string())?;
        }
        HistoryVisibility::read(&conn, session).map_err(|e| e.to_string())
    }

    #[test]
    fn lineage_cache_enforces_rewind_invalidation_caps_and_byte_budget() -> Result<(), String> {
        let cache = LineageCache::default();
        let session = "ses_lineage_cache"
            .parse::<SessionId>()
            .map_err(|e| e.to_string())?;
        let base = visibility_with_rewinds(&session, 0)?;
        let rewound = visibility_with_rewinds(&session, 1)?;
        assert_eq!(base.count(), 0);
        assert_eq!(rewound.count(), 1);

        let entry = reported(256);
        let mut prefix = CachedPrefix::empty();
        prefix.bytes = entry.approx_bytes();
        prefix.steps.insert("evt_1".to_owned(), Arc::clone(&entry));
        cache.store(&session, base.clone(), prefix.clone());

        // Warm hit returns Arc-shared value without deep copying.
        let hit = cache.snapshot(&session, &base).ok_or("expected warm hit")?;
        assert!(Arc::ptr_eq(&hit.steps["evt_1"], &entry));

        // Actual rewind visibility invalidates the cached prefix immediately.
        assert!(cache.snapshot(&session, &rewound).is_none());
        let mut rewound_prefix = CachedPrefix::empty();
        let rw_entry = reported(128);
        rewound_prefix.bytes = rw_entry.approx_bytes();
        rewound_prefix
            .steps
            .insert("evt_rw".to_owned(), Arc::clone(&rw_entry));
        cache.store(&session, rewound.clone(), rewound_prefix);

        // A stale pre-rewind snapshot must not overwrite the post-rewind entry.
        cache.store(&session, base.clone(), prefix.clone());
        let after_stale = cache
            .snapshot(&session, &rewound)
            .ok_or("post-rewind entry lost")?;
        assert!(after_stale.steps.contains_key("evt_rw"));
        assert!(!after_stale.steps.contains_key("evt_1"));

        // 513-step prefix is refused by MAX_CACHED_LINEAGE_STEPS.
        let mut too_many = CachedPrefix::empty();
        for idx in 0..=MAX_CACHED_LINEAGE_STEPS {
            too_many
                .steps
                .insert(format!("evt_many_{idx}"), reported(8));
        }
        too_many.bytes = 1024;
        let many_session = "ses_too_many"
            .parse::<SessionId>()
            .map_err(|e| e.to_string())?;
        cache.store(&many_session, base.clone(), too_many);
        assert!(cache.snapshot(&many_session, &base).is_none());

        // Over-budget single session is refused by MAX_CACHED_LINEAGE_SESSION_BYTES.
        let mut huge = CachedPrefix::empty();
        huge.steps.insert("evt_huge".to_owned(), reported(64));
        huge.bytes = MAX_CACHED_LINEAGE_SESSION_BYTES + 1;
        cache.store(&many_session, base.clone(), huge);
        assert!(cache.snapshot(&many_session, &base).is_none());

        // Total byte budget evicts oldest sessions to stay within 16 MiB.
        let chunk_bytes = MAX_CACHED_LINEAGE_SESSION_BYTES;
        let sessions_needed = (MAX_CACHED_LINEAGE_TOTAL_BYTES / chunk_bytes) + 2;
        for idx in 0..sessions_needed {
            let sid = format!("ses_budget_{idx}")
                .parse::<SessionId>()
                .map_err(|e| e.to_string())?;
            let mut p = CachedPrefix::empty();
            p.steps.insert(format!("evt_b_{idx}"), reported(64));
            p.bytes = chunk_bytes;
            cache.store(&sid, base.clone(), p);
        }
        let first_budget = "ses_budget_0"
            .parse::<SessionId>()
            .map_err(|e| e.to_string())?;
        assert!(cache.snapshot(&first_budget, &base).is_none());
        let last_budget = format!("ses_budget_{}", sessions_needed - 1)
            .parse::<SessionId>()
            .map_err(|e| e.to_string())?;
        assert!(cache.snapshot(&last_budget, &base).is_some());
        Ok(())
    }
}
