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

pub(super) struct ReportedCompaction {
    recent: serde_json::Value,
    estimates: Option<crate::continuation::recent::TokenEstimates>,
}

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
    created: i64,
    data: Option<String>,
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
    recent: &std::collections::HashMap<String, ReportedCompaction>,
) -> Result<String, CompactionHistoryError> {
    crate::history_json::rendered_row();
    let created = committed.created;
    let data = committed
        .data
        .as_deref()
        .ok_or(CompactionHistoryError::DescriptorTooLarge)?;
    let value: serde_json::Value = serde_json::from_str(data)?;
    let descriptor = grapt_store::event::session_compaction::decode(&value)
        .map_err(CompactionHistoryError::DescriptorUnreadable)?;
    if descriptor.source_session() != session {
        return Err(CompactionHistoryError::WrongSession);
    }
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
            crate::continuation::se_summary_notice(text.as_str())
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
    cursor: crate::continuation::recent::ChainCursor,
    selected: Vec<u64>,
    values: std::collections::HashMap<String, ReportedCompaction>,
}

impl PageRecent {
    pub(super) fn new(selected: impl Iterator<Item = u64>) -> Self {
        Self {
            cursor: crate::continuation::recent::ChainCursor::new(),
            selected: selected.collect(),
            values: std::collections::HashMap::new(),
        }
    }

    pub(super) fn through(
        &mut self,
        application: &crate::application::application_read::ApplicationRead<'_, '_>,
        session: &SessionId,
        through: u64,
    ) -> Result<&std::collections::HashMap<String, ReportedCompaction>, CompactionHistoryError>
    {
        let artifacts = application.app().executor.artifacts();
        let (cursor, selected) = (&mut self.cursor, &self.selected);
        let rows = crate::continuation::ProductContinuationHost;
        let steps = match application.inbox() {
            ReadInbox::Pinned(inbox) => {
                cursor.selected_through(&*inbox, artifacts, &rows, session, selected, through)
            }
            ReadInbox::Lent(inbox) => {
                cursor.selected_through(&**inbox, artifacts, &rows, session, selected, through)
            }
        }
        .map_err(CompactionHistoryError::RecentLineage)?;
        for step in steps {
            let recent = crate::continuation::public_recent::wire_text(step.recent)
                .map_err(CompactionHistoryError::RecentProjection)?;
            let value = match recent.as_str() {
                Some(text) => serde_json::Value::String(text.into_owned()),
                None => json!({"secode.unit16": recent.internal_b64()}),
            };
            self.values.insert(
                step.event,
                ReportedCompaction {
                    recent: value,
                    estimates: step.token_estimates,
                },
            );
        }
        Ok(&self.values)
    }
}
