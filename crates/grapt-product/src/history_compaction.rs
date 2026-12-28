//! Completed compactions as public Session history.
//!
//! Each committed `session.compaction.ended.2` descriptor is one
//! `compaction` message at its own durable sequence. The descriptor retains
//! history by reference rather than copying a transcript: `recent` is the
//! oracle's bounded public value for the compacted window, re-materialized at
//! replay through the same projection the live path publishes, so history
//! agrees with the live notice. The durable identity the descriptor joins
//! (compaction, context window, epoch and trigger) is carried in `metadata`.

use crate::application::application_read::ReadInbox;
use grapt_api::wire::SessionMessageCompactionCompletedDto;
use grapt_types::{CaptureDisposition, CompactionSummary, CompactionTrigger, SessionId};
use serde_json::json;

use crate::continuation::recent::MAX_RECENT_ID_BYTES;

#[derive(Debug, thiserror::Error)]
pub(crate) enum CompactionHistoryError {
    #[error("{0}")]
    SequenceOverflow(#[source] std::num::TryFromIntError),
    #[error("{0}")]
    Visibility(#[from] grapt_store::history_visibility::VisibilityError),
    #[error("{0}")]
    Query(#[from] rusqlite::Error),
    #[error("recent compaction event identity exceeds its {MAX_RECENT_ID_BYTES}-byte read bound")]
    EventIdTooLong,
    #[error("compaction descriptor has a negative sequence")]
    NegativeSequence,
    #[error("compaction event identity has no prefix")]
    MissingEventPrefix,
    #[error("compaction descriptor exceeds its public bound")]
    DescriptorTooLarge,
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("compaction descriptor is unreadable: {0}")]
    DescriptorUnreadable(#[source] grapt_store::event::session_compaction::PayloadError),
    #[error("compaction descriptor names another Session")]
    WrongSession,
    #[error("compaction summary exceeds its public bound")]
    SummaryTooLarge,
    #[error("{0}")]
    SummaryArtifact(#[from] crate::continuation::ArtifactReadError),
    #[error("{0}")]
    ProviderNotice(#[from] grapt_engine::continuation::retained::ProviderCompactionNoticeError),
    #[error("compaction recent lineage is missing a committed descriptor")]
    MissingRecentLineage,
    #[error("compaction recent lineage is unreadable: {0}")]
    RecentLineage(#[source] grapt_engine::continuation::recent::RecentLineageError),
    #[error("compaction recent lineage is unreadable: {0}")]
    RecentProjection(#[source] grapt_engine::continuation::recent::RecentProjectionError),
}

pub(super) use crate::application::compaction_lineage::ReportedCompaction;
pub(super) type RecentMap = std::collections::HashMap<String, Arc<ReportedCompaction>>;
use crate::application::compaction_lineage::{
    CachedPrefix, MAX_CACHED_LINEAGE_SESSION_BYTES, MAX_CACHED_LINEAGE_STEPS,
};
use std::sync::Arc;

/// Summary text is bounded like the retained context that reads it back.
const MAX_PUBLIC_SUMMARY_BYTES: u64 = 256 * 1024;
const MAX_DESCRIPTOR_BYTES: usize = 1024 * 1024;

/// A committed compaction descriptor as history indexes it: located and
/// identified, read and rendered only when a page selects it.
pub(super) struct CommittedCompaction {
    pub(super) seq: u64,
    /// The public row id, `msg_` and the event identity's suffix.
    pub(super) id: String,
    event: String,
    pub(super) created: i64,
    data: Option<String>,
}

impl CommittedCompaction {
    fn descriptor(
        &self,
        session: &SessionId,
    ) -> Result<grapt_types::CompactionDescriptor, CompactionHistoryError> {
        let data = self
            .data
            .as_deref()
            .ok_or(CompactionHistoryError::DescriptorTooLarge)?;
        let value: serde_json::Value = serde_json::from_str(data)?;
        let descriptor = grapt_store::event::session_compaction::decode(&value)
            .map_err(CompactionHistoryError::DescriptorUnreadable)?;
        if descriptor.source_session() != session {
            return Err(CompactionHistoryError::WrongSession);
        }
        Ok(descriptor)
    }

    // Inspect the descriptor only. Actual artifact and descriptor errors
    // still belong to the renderer when its row is reached.
    pub(super) fn summary_exceeds_wire_limit(&self, session: &SessionId) -> bool {
        self.descriptor(session)
            .is_ok_and(|descriptor| match descriptor.summary() {
                CompactionSummary::ClientReadable { artifact } => {
                    summary_too_long(artifact.length(), descriptor.retention_policy().as_str()
                        == grapt_engine::continuation::retained::DETERMINISTIC_FALLBACK_RETENTION_POLICY)
                }
                CompactionSummary::ProviderBound { .. } => false,
            })
    }
}

fn summary_too_long(bytes: u64, deterministic: bool) -> bool {
    let prefix = crate::continuation::se_summary_notice("", deterministic).len();
    bytes > grapt_types::protocol::MAX_DTO_STRING_BYTES.saturating_sub(prefix) as u64
}

/// One selected descriptor, independent of the number of prior compactions.
pub(super) fn compaction_at(
    application: &crate::application::application_read::ApplicationRead<'_, '_>,
    session: &SessionId,
    sequence: u64,
) -> Result<Option<CommittedCompaction>, CompactionHistoryError> {
    let sequence = i64::try_from(sequence).map_err(CompactionHistoryError::SequenceOverflow)?;
    let rows = {
        let inbox = application.inbox();
        let visible = grapt_store::history_visibility::HistoryVisibility::read(
            inbox.store().connection(),
            session,
        )?
        .sql("seq");
        let mut statement = inbox.store().connection().prepare(&format!(
            "SELECT COALESCE(length(CAST(id AS BLOB)), -1), id, seq, created,
             CASE WHEN length(CAST(data AS BLOB)) <= {MAX_DESCRIPTOR_BYTES} THEN data
             ELSE NULL END
             FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
             AND {visible} AND type = 'session.compaction.ended.2' AND seq=?2 LIMIT 1"
        ))?;
        let rows = statement.query_map((session.as_str(), sequence), |row| {
            let event_id_len = row.get::<_, i64>(0)?;
            let id = if event_id_len <= MAX_RECENT_ID_BYTES as i64 {
                Some(row.get::<_, String>(1)?)
            } else {
                None
            };
            Ok((
                id,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    let mut rows = rows
        .into_iter()
        .map(|(event, seq, created, data)| {
            let event = event.ok_or(CompactionHistoryError::EventIdTooLong)?;
            let seq = u64::try_from(seq).map_err(|_| CompactionHistoryError::NegativeSequence)?;
            let suffix = event
                .strip_prefix("evt_")
                .ok_or(CompactionHistoryError::MissingEventPrefix)?;
            Ok(CommittedCompaction {
                seq,
                id: format!("msg_{suffix}"),
                event,
                created,
                data,
            })
        })
        .collect::<Result<Vec<_>, CompactionHistoryError>>()?;
    Ok(rows.pop())
}

/// One committed compaction as its public `compaction` row.
pub(super) fn compaction_json(
    application: &crate::application::application_read::ApplicationRead<'_, '_>,
    session: &SessionId,
    committed: &CommittedCompaction,
    recent: &RecentMap,
) -> Result<String, CompactionHistoryError> {
    crate::history_json::rendered_row();
    let created = committed.created;
    let descriptor = committed.descriptor(session)?;
    let deterministic = descriptor.retention_policy().as_str()
        == grapt_engine::continuation::retained::DETERMINISTIC_FALLBACK_RETENTION_POLICY;
    // A provider compaction has no readable text: its row states the
    // fact and its counts, never a silent gap.
    let summary = match descriptor.summary() {
        CompactionSummary::ClientReadable { artifact } => {
            if artifact.length() > MAX_PUBLIC_SUMMARY_BYTES {
                return Err(CompactionHistoryError::SummaryTooLarge);
            }
            let text = crate::continuation::read_artifact_text(
                application.app().executor.artifacts(),
                artifact,
                CaptureDisposition::Complete,
                "compaction summary",
            )?;
            crate::continuation::se_summary_notice(text.as_str(), deterministic)
        }
        CompactionSummary::ProviderBound { .. } => crate::continuation::provider_compaction_notice(
            application.app().executor.artifacts(),
            &descriptor,
        )?,
    };
    let reason = match descriptor.trigger() {
        CompactionTrigger::UserRequested => "manual",
        _ => "auto",
    };
    let reported = recent
        .get(&committed.event)
        .ok_or(CompactionHistoryError::MissingRecentLineage)?;
    let mut row = json!({
        "type": "compaction",
        "status": "completed",
        "id": committed.id,
        "metadata": {
            "compactionID": descriptor.id().as_str(),
            "contextWindowID": descriptor.target_window().as_str(),
            "epoch": descriptor.target_epoch().value(),
            "trigger": trigger_name(descriptor.trigger()),
        },
        "time": {"created": created},
        "reason": reason,
        "summary": summary.as_str(),
        "recent": reported.recent.clone(),
    });
    if deterministic {
        row["metadata"]["deterministicFallback"] = true.into();
    }
    if let Some(estimates) = &reported.estimates {
        let mut totals = json!({"before": estimates.before.to_string(), "basis": estimates.basis});
        if let Some(after) = estimates.after {
            totals["after"] = after.to_string().into();
        }
        row["metadata"]["tokenEstimates"] = totals;
    }
    // The row keeps the lossless unit object for boundary values
    // and stays strict through the page pipeline; the frozen
    // string wire form is produced exactly once, by the final DTO
    // serialization. Emit the row text in frozen field order:
    // the public decoder is tag-first, and a bare Value would
    // sort its keys and lose the tag.
    let _message: SessionMessageCompactionCompletedDto = serde_json::from_value(row.clone())?;
    let id = serde_json::to_string(&row["id"])?;
    let metadata = serde_json::to_string(&row["metadata"])?;
    let summary = serde_json::to_string(&row["summary"])?;
    let recent = serde_json::to_string(&row["recent"])?;
    Ok(format!(
        "{{\"type\":\"compaction\",\"status\":\"completed\",\"id\":{id},\"metadata\":{metadata},\"time\":{{\"created\":{created}}},\"reason\":\"{reason}\",\"summary\":{summary},\"recent\":{recent}}}"
    ))
}

const fn trigger_name(trigger: CompactionTrigger) -> &'static str {
    match trigger {
        CompactionTrigger::ContextOverflow => "context-overflow",
        CompactionTrigger::PolicyThreshold => "policy-threshold",
        CompactionTrigger::UserRequested => "user-requested",
        CompactionTrigger::EmergencyHeadroom => "emergency-headroom",
        CompactionTrigger::StructuralBound => "structural-bound",
    }
}

/// A page retains only its selected lineage values and one replay position.
/// Later descriptors are read only when the next candidate reaches them.
pub(super) struct PageRecent {
    visibility: Option<grapt_store::history_visibility::HistoryVisibility>,
    cursor: crate::continuation::recent::ChainCursor,
    selected: Vec<u64>,
    values: std::collections::HashMap<String, Arc<ReportedCompaction>>,
    verified_through: u64,
    cache_prefix: Option<CachedPrefix>,
    cache_open: bool,
}

impl PageRecent {
    pub(super) fn new(selected: impl Iterator<Item = u64>) -> Self {
        Self {
            visibility: None,
            cursor: crate::continuation::recent::ChainCursor::new(),
            selected: selected.collect(),
            values: std::collections::HashMap::new(),
            verified_through: 0,
            cache_prefix: None,
            cache_open: true,
        }
    }

    pub(super) fn through(
        &mut self,
        application: &crate::application::application_read::ApplicationRead<'_, '_>,
        session: &SessionId,
        through: u64,
    ) -> Result<&RecentMap, CompactionHistoryError> {
        let visibility = {
            let inbox = application.inbox();
            grapt_store::history_visibility::HistoryVisibility::read(
                inbox.store().connection(),
                session,
            )?
        };
        let artifacts = application.app().executor.artifacts();
        if self.visibility.as_ref() != Some(&visibility) {
            self.seed_from_cache(application, artifacts, session, &visibility, through);
        } else if let Some(prefix) = &self.cache_prefix {
            if !validate_cached_refs(artifacts, &prefix.refs, self.verified_through, through) {
                application
                    .app()
                    .store
                    .compaction_lineage
                    .invalidate(session);
                self.reset_cold(visibility.clone());
            } else {
                self.verified_through = self.verified_through.max(through);
            }
        }
        let rows = crate::continuation::ProductContinuationHost;
        let batch = self.selected.len().max(1);
        let mut projection_error: Option<CompactionHistoryError> = None;
        let mut cache_advanced = false;
        let selected = &self.selected;
        let values = &mut self.values;
        let cache_prefix = &mut self.cache_prefix;
        let cache_open = &mut self.cache_open;
        let mut on_step =
            |step: crate::continuation::recent::ChainStep,
             cursor: &crate::continuation::recent::ChainCursor| {
                if projection_error.is_some() {
                    return;
                }
                match record_lineage_step(
                    step,
                    cursor,
                    selected,
                    values,
                    cache_prefix,
                    cache_open,
                    &mut cache_advanced,
                ) {
                    Ok(()) => {}
                    Err(error) => projection_error = Some(error),
                }
            };
        let visit_result = match application.inbox() {
            ReadInbox::Pinned(inbox) => self.cursor.visit_through(
                &*inbox,
                artifacts,
                &rows,
                session,
                (through, batch),
                &mut on_step,
            ),
            ReadInbox::Lent(inbox) => self.cursor.visit_through(
                &**inbox,
                artifacts,
                &rows,
                session,
                (through, batch),
                &mut on_step,
            ),
        };
        if let Some(error) = projection_error {
            return Err(error);
        }
        visit_result.map_err(CompactionHistoryError::RecentLineage)?;
        self.verified_through = self.verified_through.max(through);
        if cache_advanced {
            if let Some(prefix) = self.cache_prefix.clone() {
                application
                    .app()
                    .store
                    .compaction_lineage
                    .store(session, visibility, prefix);
            }
        }
        Ok(&self.values)
    }

    fn seed_from_cache(
        &mut self,
        application: &crate::application::application_read::ApplicationRead<'_, '_>,
        artifacts: &grapt_store::artifact::FilesystemArtifactStore,
        session: &SessionId,
        visibility: &grapt_store::history_visibility::HistoryVisibility,
        through: u64,
    ) {
        if let Some(prefix) = application
            .app()
            .store
            .compaction_lineage
            .snapshot(session, visibility)
        {
            if validate_cached_refs(artifacts, &prefix.refs, 0, through) {
                self.cursor = prefix.cursor.clone();
                self.values = prefix.steps.clone();
                self.cache_open = prefix.steps.len() < MAX_CACHED_LINEAGE_STEPS
                    && prefix.bytes < MAX_CACHED_LINEAGE_SESSION_BYTES;
                self.cache_prefix = Some(prefix);
                self.verified_through = through;
                self.visibility = Some(visibility.clone());
                return;
            }
            application
                .app()
                .store
                .compaction_lineage
                .invalidate(session);
        }
        self.reset_cold(visibility.clone());
    }

    fn reset_cold(&mut self, visibility: grapt_store::history_visibility::HistoryVisibility) {
        self.cursor = crate::continuation::recent::ChainCursor::new();
        self.values.clear();
        self.verified_through = 0;
        self.cache_prefix = None;
        self.cache_open = true;
        self.visibility = Some(visibility);
    }
}

fn validate_cached_refs(
    artifacts: &grapt_store::artifact::FilesystemArtifactStore,
    refs: &[(
        u64,
        Vec<grapt_engine::continuation::artifact_reads::ArtifactDependency>,
    )],
    after: u64,
    through: u64,
) -> bool {
    let mut verified = std::collections::HashSet::new();
    refs.iter()
        .filter(|(seq, _)| *seq > after && *seq <= through)
        .flat_map(|(_, deps)| deps.iter())
        .all(|dep| {
            let is_whole = matches!(
                dep,
                grapt_engine::continuation::artifact_reads::ArtifactDependency::Whole { .. }
            );
            if !verified.insert((dep.id().clone(), is_whole)) {
                return true;
            }
            dep.validate(artifacts)
        })
}

fn record_lineage_step(
    step: crate::continuation::recent::ChainStep,
    cursor: &crate::continuation::recent::ChainCursor,
    selected: &[u64],
    values: &mut RecentMap,
    cache_prefix: &mut Option<CachedPrefix>,
    cache_open: &mut bool,
    cache_advanced: &mut bool,
) -> Result<(), CompactionHistoryError> {
    let want_selected = selected.contains(&step.seq);
    if !want_selected && !*cache_open {
        return Ok(());
    }
    let recent = crate::continuation::public_recent::wire_text(step.recent)
        .map_err(CompactionHistoryError::RecentProjection)?;
    let value = match recent.as_str() {
        Some(text) => serde_json::Value::String(text.into_owned()),
        None => json!({"secode.unit16": recent.internal_b64()}),
    };
    let reported = Arc::new(ReportedCompaction {
        recent: value,
        estimates: step.token_estimates,
    });
    if want_selected {
        values.insert(step.event.clone(), Arc::clone(&reported));
    }
    if *cache_open {
        let Some(deps) = step.artifact_deps else {
            *cache_open = false;
            return Ok(());
        };
        let prefix = cache_prefix.get_or_insert_with(CachedPrefix::empty);
        let dep_bytes = deps.len().saturating_mul(160);
        let step_bytes = reported.approx_bytes().saturating_add(dep_bytes);
        if prefix.steps.len() < MAX_CACHED_LINEAGE_STEPS
            && prefix.bytes.saturating_add(step_bytes) <= MAX_CACHED_LINEAGE_SESSION_BYTES
        {
            prefix.bytes = prefix.bytes.saturating_add(step_bytes);
            prefix.cursor = cursor.clone();
            prefix.refs.push((step.seq, deps));
            prefix.steps.insert(step.event, reported);
            *cache_advanced = true;
        } else {
            *cache_open = false;
        }
    }
    Ok(())
}

#[cfg(test)]
mod summary_bounds {
    #[test]
    fn history_summary_includes_the_public_notice_in_the_string_limit() {
        for deterministic in [false, true] {
            let prefix = crate::continuation::se_summary_notice("", deterministic);
            let limit = (grapt_types::protocol::MAX_DTO_STRING_BYTES - prefix.len()) as u64;
            assert!(!super::summary_too_long(limit, deterministic));
            assert!(super::summary_too_long(limit + 1, deterministic));
        }
        assert!(super::summary_too_long(262_009, true));
        assert!(!super::summary_too_long(262_112, false));
    }
}
