//! Replay compaction lineage in bounded batches, retaining only selected public rows.
use grapt_session::inbox::Inbox;
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_types::{CaptureDisposition, RetainedHistory, SessionId};

#[cfg(feature = "testkit")]
use super::CHAIN_STEPS;
use super::{
    read_artifact_text, window::window_recent, RecentProjectionError, Selection,
    MAX_DESCRIPTOR_BYTES, MAX_RECENT_ID_BYTES, MAX_SELECTION_BYTES,
};
use crate::continuation::retained;
use crate::continuation::rows::MAX_CONTINUATION_ROWS;
use crate::continuation::tool_outputs::ToolOutputFormatHost;

/// Existing admission estimates, distinct from provider call usage.
#[derive(Debug, Clone)]
pub struct TokenEstimates {
    pub before: u64,
    pub after: Option<u64>,
    pub basis: &'static str,
}

/// A validated compaction state in durable order.
#[derive(Debug)]
pub struct ChainStep {
    pub seq: u64,
    /// The committed `session.compaction.ended.2` event identity.
    pub event: String,
    /// Every artifact (selection, assistant text/reasoning, tool inputs/outputs)
    /// verified during this step, or `None` if dependency tracking overflowed.
    pub artifact_deps: Option<Vec<crate::continuation::artifact_reads::ArtifactDependency>>,
    /// The selection's retained cut: the window start for the next step.
    pub from: u64,
    /// The public recent value this step published.
    /// UTF-16 units that fit one DTO string.
    pub recent: Vec<u16>,
    pub token_estimates: Option<TokenEstimates>,
}

/// The runtime needs the latest state, never an accumulated lifetime vector.
pub fn recent_chain<S: grapt_session::inbox::ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    host: &dyn ToolOutputFormatHost,
    session: &SessionId,
) -> Result<Vec<ChainStep>, RecentLineageError> {
    let mut latest = Vec::with_capacity(1);
    ChainCursor::new().visit(
        (inbox, artifacts, host, session),
        i64::MAX,
        MAX_CONTINUATION_ROWS,
        |step, _| {
            latest.clear();
            latest.push(step);
        },
    )?;
    Ok(latest)
}

/// Read-local replay state: advancing a page never reconstructs its prefix.
#[derive(Debug, Clone)]
pub struct ChainCursor {
    after: i64,
    window_from: u64,
    previous_recent: Vec<u16>,
}

impl Default for ChainCursor {
    fn default() -> Self {
        Self::new()
    }
}

impl ChainCursor {
    pub fn new() -> Self {
        Self {
            after: -1,
            window_from: 0,
            previous_recent: Vec::new(),
        }
    }

    pub fn after(&self) -> i64 {
        self.after
    }

    /// Stream every newly replayed step through `through` without buffering lifetime history.
    pub fn visit_through<S: grapt_session::inbox::ExposedStore>(
        &mut self,
        inbox: &Inbox<S>,
        artifacts: &FilesystemArtifactStore,
        host: &dyn ToolOutputFormatHost,
        session: &SessionId,
        (through, batch): (u64, usize),
        mut take: impl FnMut(ChainStep, &ChainCursor),
    ) -> Result<(), RecentLineageError> {
        let through = i64::try_from(through).map_err(RecentLineageError::CoordinateOutOfRange)?;
        self.visit(
            (inbox, artifacts, host, session),
            through,
            batch.max(1),
            &mut take,
        )
    }

    fn visit<S: grapt_session::inbox::ExposedStore>(
        &mut self,
        (inbox, artifacts, rows, session): Reader<'_, S>,
        through: i64,
        batch: usize,
        mut take: impl FnMut(ChainStep, &ChainCursor),
    ) -> Result<(), RecentLineageError> {
        if through <= self.after {
            return Ok(());
        }
        let visible = grapt_store::history_visibility::HistoryVisibility::read(
            inbox.store().connection(),
            session,
        )
        .map_err(RecentLineageError::UnreadableVisibility)?
        .sql("seq");
        let sql_batch = i64::try_from(batch).map_err(RecentLineageError::CoordinateOutOfRange)?;
        loop {
            let mut statement = inbox.store().connection().prepare(&format!(
            "SELECT CASE WHEN length(CAST(id AS BLOB)) <= {MAX_RECENT_ID_BYTES} THEN id END, seq,
             CASE WHEN length(CAST(data AS BLOB)) <= {MAX_DESCRIPTOR_BYTES} THEN data END
             FROM event WHERE aggregate_family='session' AND aggregate_id=?1 AND {visible}
             AND type='session.compaction.ended.2' AND (seq>?2 OR seq<0) AND seq<=?3 ORDER BY seq LIMIT ?4"))
            .map_err(RecentLineageError::Sqlite)?;
            let events = statement
                .query_map((session.as_str(), self.after, through, sql_batch), |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                })
                .map_err(RecentLineageError::Sqlite)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(RecentLineageError::Sqlite)?;
            let count = events.len();
            for (event, seq, data) in events {
                let event = event.ok_or(RecentLineageError::EventIdTooLarge)?;
                const MAX_STEP_ARTIFACT_DEPS: usize = 512;
                let (step_result, artifact_deps) =
                    crate::continuation::artifact_reads::record_dependencies(
                        MAX_STEP_ARTIFACT_DEPS,
                        || {
                            chain_step(
                                (inbox, artifacts, rows, session),
                                &event,
                                (seq, data),
                                self.window_from,
                                &self.previous_recent,
                            )
                        },
                    );
                let mut step = step_result.map_err(|source| RecentLineageError::InvalidStep {
                    event,
                    source: Box::new(source),
                })?;
                step.artifact_deps = artifact_deps;
                self.window_from = step.from;
                self.previous_recent = step.recent.clone();
                self.after = seq;
                take(step, self);
            }
            if count < batch {
                return Ok(());
            }
        }
    }
}

/// What one lineage replay reads: the inbox, its artifacts, the window's
/// tool rows and the Session.
type Reader<'a, S> = (
    &'a Inbox<S>,
    &'a FilesystemArtifactStore,
    &'a dyn ToolOutputFormatHost,
    &'a SessionId,
);

/// One committed compaction's lineage step, after the steps before it.
fn chain_step<S: grapt_session::inbox::ExposedStore>(
    (inbox, artifacts, rows, session): Reader<'_, S>,
    event: &str,
    (seq, data): (i64, Option<String>),
    window_from: u64,
    previous_recent: &[u16],
) -> Result<ChainStep, RecentLineageError> {
    #[cfg(feature = "testkit")]
    CHAIN_STEPS.with(|steps| steps.set(steps.get() + 1));
    let seq = u64::try_from(seq).map_err(RecentLineageError::NegativeSequence)?;
    let data = data.ok_or(RecentLineageError::DescriptorTooLarge)?;
    let value: serde_json::Value =
        serde_json::from_str(&data).map_err(RecentLineageError::InvalidDescriptorJson)?;
    let descriptor = grapt_store::event::session_compaction::decode(&value)
        .map_err(RecentLineageError::CorruptDescriptor)?;
    if descriptor.source_session() != session {
        return Err(RecentLineageError::ForeignSession);
    }
    let RetainedHistory::DeterministicSelection {
        descriptor: selection_ref,
    } = descriptor.retained()
    else {
        return Err(RecentLineageError::MissingSelection);
    };
    if descriptor.baseline() != selection_ref
        || descriptor.next_request().context() != selection_ref
    {
        return Err(RecentLineageError::SelectionMismatch);
    }
    if selection_ref.length() > MAX_SELECTION_BYTES {
        return Err(RecentLineageError::SelectionTooLarge);
    }
    let raw = read_artifact_text(
        artifacts,
        selection_ref,
        CaptureDisposition::Complete,
        "retained selection",
    )
    .map_err(RecentLineageError::UnreadableSelection)?;
    let selection =
        Selection::decode(raw.as_str()).map_err(RecentLineageError::CorruptSelection)?;
    if &selection.session != session
        || &selection.compaction != descriptor.id()
        || selection.from > selection.source_head
        || selection.source_head >= seq
    {
        return Err(RecentLineageError::ForeignSelection);
    }
    if selection.from < window_from {
        return Err(RecentLineageError::RegressedLineage);
    }
    let public = window_recent(
        inbox,
        artifacts,
        rows,
        session,
        window_from,
        selection.source_head,
        previous_recent,
    )?;
    Ok(ChainStep {
        seq,
        event: event.to_owned(),
        artifact_deps: None,
        from: selection.from,
        recent: public,
        token_estimates: selection
            .admission
            .as_ref()
            // Structural limits may count rows or bytes rather than tokens.
            .filter(|admission| {
                matches!(admission.estimate_basis, "confirmed-prefix" | "estimated")
            })
            .map(|admission| TokenEstimates {
                before: admission.estimate,
                after: admission.rebuilt_estimate,
                basis: admission.estimate_basis,
            }),
    })
}

#[derive(Debug, thiserror::Error)]
pub enum RecentLineageError {
    #[error("{0}")]
    CoordinateOutOfRange(#[source] std::num::TryFromIntError),
    #[error("{0}")]
    UnreadableVisibility(#[source] grapt_store::history_visibility::VisibilityError),
    #[error("{0}")]
    Sqlite(#[source] rusqlite::Error),
    #[error("recent lineage has a negative sequence")]
    NegativeSequence(#[source] std::num::TryFromIntError),
    #[error("compaction descriptor exceeds its public bound")]
    DescriptorTooLarge,
    #[error("compaction descriptor names another Session")]
    ForeignSession,
    #[error("committed context has no deterministic selection")]
    MissingSelection,
    #[error("retained baseline and request context disagree with selection")]
    SelectionMismatch,
    #[error("retained selection exceeds its artifact bound")]
    SelectionTooLarge,
    #[error("retained selection does not bind the committed lineage")]
    ForeignSelection,
    #[error("recent lineage regressed across a committed compaction")]
    RegressedLineage,
    #[error(
        "recent compaction event identity exceeds its {}-byte read bound",
        MAX_RECENT_ID_BYTES
    )]
    EventIdTooLarge,
    #[error("compaction {event}: {source}")]
    InvalidStep {
        event: String,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("compaction descriptor is not JSON: {0}")]
    InvalidDescriptorJson(#[source] serde_json::Error),
    #[error("compaction descriptor is unreadable: {0}")]
    CorruptDescriptor(#[source] grapt_store::event::PayloadError),
    #[error("recent retained selection is unreadable: {0}")]
    UnreadableSelection(#[source] crate::continuation::artifact_reads::ArtifactReadError),
    #[error("retained selection is malformed: {0}")]
    CorruptSelection(#[source] retained::SelectionDecodeError),
    #[error("{0}")]
    UnreadableWindow(#[from] RecentProjectionError),
}
