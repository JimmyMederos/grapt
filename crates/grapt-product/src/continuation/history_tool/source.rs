//! Session-scoped durable reads and tool formatting for context history pages.
use super::*;
use grapt_engine::{CallRow, ListMetadata, Outcome, Source};
use grapt_store::event::session_tool_terminal::MAX_STORED_TERMINAL_BYTES;
use grapt_types::{ArtifactId, EventSeq};

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) fn history(
    store: &EventStore,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    call: Option<&ToolCallId>,
    cursor: Option<u64>,
    offset: Option<u64>,
) -> Result<Vec<u8>, HistoryPageError> {
    history_on(
        store,
        artifacts,
        session,
        HistoryQuery {
            call,
            artifact: None,
            cursor,
            offset,
            limit: None,
        },
    )
}

#[cfg(test)]
pub(crate) fn history_artifact(
    store: &EventStore,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    call: Option<&ToolCallId>,
    artifact: Option<&ArtifactId>,
    offset: Option<u64>,
    limit: Option<usize>,
) -> Result<Vec<u8>, HistoryPageError> {
    history_on(
        store,
        artifacts,
        session,
        HistoryQuery {
            call,
            artifact,
            cursor: None,
            offset,
            limit,
        },
    )
}

pub(crate) async fn history_snapshot(
    gateway: &grapt_session::inbox::InboxGateway,
    artifacts: Arc<FilesystemArtifactStore>,
    request: crate::application::tool_seam::HistorySnapshotRequest,
) -> Result<Vec<u8>, HistoryPageError> {
    gateway
        .read_store(move |store| {
            history_on(
                store,
                &artifacts,
                &request.session,
                HistoryQuery {
                    call: request.call.as_ref(),
                    artifact: request.artifact.as_ref(),
                    cursor: request.cursor,
                    offset: request.offset,
                    limit: request.limit,
                },
            )
        })
        .await
        .map_err(HistoryPageError::GatewayFailed)?
}

/// Resolve one session-owned tool output excerpt strictly through this
/// session's `HistoryVisibility`-filtered durable `session.tool.terminal.1`
/// index. Never reads an unverified `ArtifactId` directly from `ArtifactStore`.
pub(crate) fn resolve_session_artifact_excerpt(
    store: &EventStore,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    call: Option<&ToolCallId>,
    artifact: Option<&ArtifactId>,
    max_bytes: usize,
) -> Option<(ToolCallId, Option<ArtifactId>, String)> {
    let source = SessionHistory {
        store,
        artifacts,
        session,
    };
    let resolved_call = match (call, artifact) {
        (expected_call, Some(art)) => source.resolve_artifact(art, expected_call).ok()?,
        (Some(call_id), None) => call_id.clone(),
        (None, None) => return None,
    };
    let output = source.output(&resolved_call).ok()?;
    let excerpt =
        grapt_engine::continuation::evidence_rehydration::truncate_utf8(&output, max_bytes)
            .to_owned();
    Some((resolved_call, artifact.cloned(), excerpt))
}

struct HistoryQuery<'a> {
    call: Option<&'a ToolCallId>,
    artifact: Option<&'a ArtifactId>,
    cursor: Option<u64>,
    offset: Option<u64>,
    limit: Option<usize>,
}

fn history_on(
    store: &EventStore,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    query: HistoryQuery<'_>,
) -> Result<Vec<u8>, HistoryPageError> {
    let source = SessionHistory {
        store,
        artifacts,
        session,
    };
    grapt_engine::page(
        &source,
        query.call,
        query.artifact,
        query.cursor,
        query.offset,
        query.limit,
    )
    .map_err(HistoryPageError::from)
}

struct SessionHistory<'a> {
    store: &'a EventStore,
    artifacts: &'a FilesystemArtifactStore,
    session: &'a SessionId,
}

impl Source for SessionHistory<'_> {
    type Error = HistorySourceError;

    fn output(&self, call: &ToolCallId) -> Result<String, HistorySourceError> {
        let Self {
            store,
            artifacts,
            session,
        } = *self;
        // An id this session never recorded (a model's guess, such as a
        // copied example) is told how to find a real one.
        let recorded = {
            let window = BoundedWindow {
                from: None,
                until: None,
                max_rows: MAX_CONTINUATION_ROWS,
            };
            stored_calls_for(
                store,
                session,
                artifacts,
                &ProductContinuationHost,
                window,
                Some(call),
                None,
            )?
            .iter()
            .any(|entry| entry.call == *call)
        };
        if recorded {
            let projection = project_tool(store, artifacts, session, call)?;
            if projection.settled {
                return Ok(projection.output);
            }
            // Listed as failed, so fetched as the same notice.
            if names_unreadable_terminal(store, session, call)? {
                return Ok(UNREADABLE_OUTCOME.to_owned());
            }
            Err(HistorySourceError::UnsettledCall(call.clone()))
        } else {
            crate::continuation::nested_terminal::output(store, artifacts, session, call)?
                .ok_or_else(|| HistorySourceError::UnknownCall(call.clone()))
        }
    }

    fn resolve_artifact(
        &self,
        artifact: &ArtifactId,
        expected_call: Option<&ToolCallId>,
    ) -> Result<ToolCallId, HistorySourceError> {
        // SECURITY INVARIANT: resolve `artifact` ONLY through this session's
        // visible durable `session.tool.terminal.1` ownership index; NEVER
        // open an unverified `ArtifactId` directly from `ArtifactStore`.
        if let Some(expected) = expected_call {
            let rows = model_terminals(
                self.store,
                self.session,
                (None, None),
                Some(expected),
                MAX_CONTINUATION_ROWS,
            )
            .map_err(ToolHistoryError::from)?;
            let owns = rows.iter().any(|row| {
                matches!(
                    &row.terminal,
                    StoredTerminal::Readable(fact)
                        if fact.call() == expected
                            && terminal_artifact_id(fact.outcome()) == Some(artifact)
                )
            });
            if owns && self.is_recorded_call(expected)? {
                return Ok(expected.clone());
            }
            return Err(HistorySourceError::UnknownArtifact(artifact.clone()));
        }

        let visible = grapt_store::history_visibility::HistoryVisibility::read(
            self.store.connection(),
            self.session,
        )
        .map_err(HistorySourceError::UnreadableVisibility)?
        .sql("e.seq");
        let max_terminal = i64::try_from(MAX_STORED_TERMINAL_BYTES)
            .map_err(HistorySourceError::ListBoundOutOfRange)?;
        let mut statement = self
            .store
            .connection()
            .prepare(&format!(
                "SELECT e.seq, e.data FROM event e
                 WHERE e.aggregate_family = 'session' AND e.aggregate_id = ?1 AND {visible}
                   AND e.type = 'session.tool.terminal.1'
                   AND typeof(e.data) = 'text' AND json_valid(e.data) = 1
                   AND length(CAST(e.data AS BLOB)) <= ?3
                   AND (
                         (json_type(e.data, '$.outcome.output.id') = 'text'
                          AND json_extract(e.data, '$.outcome.output.id') = ?2)
                      OR (json_type(e.data, '$.outcome.detail.id') = 'text'
                          AND json_extract(e.data, '$.outcome.detail.id') = ?2)
                   )
                   AND CASE
                         WHEN json_extract(e.data, '$.attempt') IS NULL
                           OR json_extract(e.data, '$.call') IS NULL THEN 1
                         ELSE (json_extract(e.data, '$.attempt'), json_extract(e.data, '$.call')) NOT IN (
                             SELECT json_extract(n.data, '$.attempt'), json_extract(n.data, '$.call')
                             FROM event n
                             WHERE n.aggregate_family = 'session'
                               AND n.aggregate_id = ?1
                               AND n.type = 'session.tool.nested.started.1'
                               AND json_valid(n.data)
                               AND json_extract(n.data, '$.attempt') IS NOT NULL
                               AND json_extract(n.data, '$.call') IS NOT NULL)
                       END
                 ORDER BY e.seq DESC LIMIT 64",
            ))
            .map_err(HistorySourceError::ListQueryFailed)?;
        let mapped = statement
            .query_map(
                (self.session.as_str(), artifact.as_str(), max_terminal),
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )
            .map_err(HistorySourceError::ListQueryFailed)?;
        let mut candidates = Vec::new();
        for row in mapped {
            let (seq, data) = row.map_err(HistorySourceError::ListRowFailed)?;
            let seq = u64::try_from(seq).map_err(HistorySourceError::NegativeCallSequence)?;
            candidates.push((seq, data));
        }
        if candidates.is_empty() {
            return Err(HistorySourceError::UnknownArtifact(artifact.clone()));
        }
        let reused = ReusedCalls::read(self.store, self.session).map_err(ToolHistoryError::from)?;
        for (seq, data) in candidates {
            let StoredTerminal::Readable(fact) = StoredTerminal::read(data.as_bytes()) else {
                continue;
            };
            if terminal_artifact_id(fact.outcome()) != Some(artifact) {
                continue;
            }
            let call = reused.label(fact.call(), seq);
            if self.is_recorded_call(&call)? {
                return Ok(call);
            }
        }
        Err(HistorySourceError::UnknownArtifact(artifact.clone()))
    }

    fn calls_after(
        &self,
        cursor: EventSeq,
        limit: usize,
    ) -> Result<Vec<CallRow>, HistorySourceError> {
        let cursor = i64::try_from(cursor.value()).map_err(HistorySourceError::CursorOutOfRange)?;
        let limit = i64::try_from(limit).map_err(HistorySourceError::ListBoundOutOfRange)?;
        let visible = grapt_store::history_visibility::HistoryVisibility::read(
            self.store.connection(),
            self.session,
        )
        .map_err(HistorySourceError::UnreadableVisibility)?
        .sql("e.seq");
        let mut statement = self
            .store
            .connection()
            .prepare(&format!(
                "SELECT e.seq, e.data FROM event e
                 WHERE e.aggregate_family = 'session' AND e.aggregate_id = ?1 AND {visible}
                   AND e.seq > ?2 AND e.type = 'session.content.appended.1'
                   AND CASE
                         WHEN json_valid(e.data) = 0 THEN 1
                         WHEN json_type(e.data, '$.item.kind') IS NOT 'text' THEN 1
                         WHEN json_extract(e.data, '$.item.kind') = 'tool' THEN 1
                         ELSE 0
                       END = 1
                 ORDER BY e.seq LIMIT ?3",
            ))
            .map_err(HistorySourceError::ListQueryFailed)?;
        let mapped = statement
            .query_map((self.session.as_str(), cursor, limit), |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(HistorySourceError::ListQueryFailed)?;
        let mut rows = Vec::new();
        for row in mapped {
            let (seq, data) = row.map_err(HistorySourceError::ListRowFailed)?;
            let seq = u64::try_from(seq).map_err(HistorySourceError::NegativeCallSequence)?;
            rows.push(CallRow {
                seq: EventSeq::new(seq),
                data,
            });
        }
        Ok(rows)
    }

    /// Project metadata without fetching arguments, output, progress or final-file
    /// artifacts. Each existing owner caps its rows independently of session lifetime.
    fn metadata(
        &self,
        seq: EventSeq,
        message: &MessageId,
        target: &ToolCallId,
    ) -> Result<Option<ListMetadata>, HistorySourceError> {
        let session = self.session;
        let call_seq = seq.value();
        let rows = model_terminals(
            self.store,
            session,
            (None, None),
            Some(target),
            MAX_CONTINUATION_ROWS,
        )
        .map_err(ToolHistoryError::from)?;
        let mut terminal = None;
        let mut unreadable = false;
        for row in rows {
            let fact = match row.terminal {
                StoredTerminal::Readable(fact) => fact,
                // A row naming this call that cannot be read keeps the call
                // listed, as failed; it proves no other outcome.
                StoredTerminal::Unreadable { .. } => {
                    unreadable |= row.names_target;
                    continue;
                }
            };
            if fact.call() != target {
                return Err(HistorySourceError::ForeignTerminal);
            }
            if terminal.is_some() {
                return Err(ToolHistoryError::DuplicateTerminal(target.clone()).into());
            }
            terminal = Some(list_terminal(fact.outcome())?);
        }
        let unreadable = unreadable.then(|| (Outcome::Failed, UNREADABLE_OUTCOME.len() as u64));
        let Some((outcome, output_bytes)) = terminal.or(unreadable) else {
            return Ok(None);
        };

        let reused = ReusedCalls::read(self.store, session).map_err(ToolHistoryError::from)?;
        let recorded = reused.recorded(target);
        let identities = tool_identities(
            self.store,
            session,
            (None, None),
            Some(&recorded),
            MAX_CONTINUATION_ROWS,
            &reused,
        )?;
        let permissions = permission_calls_for(
            self.store,
            session,
            &ProductContinuationHost,
            (None, None),
            Some(&recorded),
            MAX_CONTINUATION_ROWS,
            &reused,
        )?;
        let identity = identities.iter().find(|held| held.call == *target);
        if identity.is_some_and(|held| held.message != *message || held.seq >= call_seq) {
            return Err(ToolHistoryError::IdentityOutOfOrder.into());
        }
        let permission = permissions.iter().find(|held| held.call == *target);
        ensure_paired(identity, permission)?;
        let name = identity
            .map(|held| held.tool.as_str())
            .or_else(|| permission.map(|held| held.tool.as_str()))
            .unwrap_or("unavailable tool")
            .to_owned();
        Ok(Some(ListMetadata {
            name,
            outcome,
            output_bytes,
        }))
    }
}

impl SessionHistory<'_> {
    fn is_recorded_call(&self, call: &ToolCallId) -> Result<bool, HistorySourceError> {
        let window = BoundedWindow {
            from: None,
            until: None,
            max_rows: MAX_CONTINUATION_ROWS,
        };
        Ok(stored_calls_for(
            self.store,
            self.session,
            self.artifacts,
            &ProductContinuationHost,
            window,
            Some(call),
            None,
        )?
        .iter()
        .any(|entry| entry.call == *call))
    }
}

fn terminal_artifact_id(outcome: &ToolTerminalOutcome) -> Option<&ArtifactId> {
    match outcome {
        ToolTerminalOutcome::Completed { output } => output.as_ref().map(|a| a.reference().id()),
        ToolTerminalOutcome::Failed { detail, .. } => detail.as_ref().map(|a| a.reference().id()),
        ToolTerminalOutcome::Cancelled { .. } | ToolTerminalOutcome::ResultMissing => None,
    }
}

/// List metadata reports durable result bytes without opening the artifact.
/// A call-targeted history page remains the exact model-visible projection and
/// reports its own exact `totalBytes`, including legacy UTF-8 replacement text.
/// What a listed call whose only terminal row is unreadable reports.
const UNREADABLE_OUTCOME: &str = "The recorded tool outcome is unreadable";

/// Whether a terminal row that names `target` cannot be read.
fn names_unreadable_terminal(
    store: &EventStore,
    session: &SessionId,
    target: &ToolCallId,
) -> Result<bool, HistorySourceError> {
    let rows = model_terminals(
        store,
        session,
        (None, None),
        Some(target),
        MAX_CONTINUATION_ROWS,
    )
    .map_err(ToolHistoryError::from)?;
    Ok(rows
        .iter()
        .any(|row| row.names_target && matches!(row.terminal, StoredTerminal::Unreadable { .. })))
}

fn list_terminal(outcome: &ToolTerminalOutcome) -> Result<(Outcome, u64), HistorySourceError> {
    let rendered = |prefix: String, artifact: Option<&grapt_types::ToolTerminalArtifact>| {
        let prefix =
            u64::try_from(prefix.len()).map_err(HistorySourceError::TerminalPrefixOutOfRange)?;
        match artifact {
            Some(artifact) if artifact.reference().length() > 0 => prefix
                .checked_add(1)
                .and_then(|bytes| bytes.checked_add(artifact.reference().length()))
                .ok_or(HistorySourceError::TerminalBytesOverflow),
            _ => Ok(prefix),
        }
    };
    match outcome {
        ToolTerminalOutcome::Completed { output } => Ok((
            Outcome::Completed,
            output
                .as_ref()
                .map_or(0, |value| value.reference().length()),
        )),
        ToolTerminalOutcome::Failed { reason, detail } => Ok((
            Outcome::Failed,
            rendered(failure_line(*reason), detail.as_ref())?,
        )),
        ToolTerminalOutcome::Cancelled { by } => Ok((
            Outcome::Failed,
            u64::try_from(format!("Tool cancelled: {by:?}").len())
                .map_err(HistorySourceError::CancellationTextOutOfRange)?,
        )),
        ToolTerminalOutcome::ResultMissing => Ok((
            Outcome::Failed,
            u64::try_from("The tool result is missing".len())
                .map_err(HistorySourceError::MissingResultTextOutOfRange)?,
        )),
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum HistoryPageError {
    #[error("{0}")]
    ReadFailed(#[from] grapt_engine::PageError<HistorySourceError>),
    #[error("{0}")]
    GatewayFailed(#[source] grapt_store::gateway::GatewayError),
}

#[cfg(test)]
impl From<HistoryPageError> for String {
    fn from(error: HistoryPageError) -> Self {
        error.to_string()
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum HistorySourceError {
    #[error("{0}")]
    UnreadableVisibility(#[source] grapt_store::history_visibility::VisibilityError),
    #[error("history list query failed: {0}")]
    ListQueryFailed(#[source] rusqlite::Error),
    #[error("history list row failed: {0}")]
    ListRowFailed(#[source] rusqlite::Error),
    #[error("history cursor exceeds SQLite range")]
    CursorOutOfRange(#[source] std::num::TryFromIntError),
    #[error("history list bound invalid")]
    ListBoundOutOfRange(#[source] std::num::TryFromIntError),
    #[error("history call has negative sequence")]
    NegativeCallSequence(#[source] std::num::TryFromIntError),
    #[error("history terminal prefix exceeds u64")]
    TerminalPrefixOutOfRange(#[source] std::num::TryFromIntError),
    #[error("history cancellation text exceeds u64")]
    CancellationTextOutOfRange(#[source] std::num::TryFromIntError),
    #[error("history missing-result text exceeds u64")]
    MissingResultTextOutOfRange(#[source] std::num::TryFromIntError),
    #[error("history list selected a terminal for another tool")]
    ForeignTerminal,
    #[error("history terminal byte count overflowed")]
    TerminalBytesOverflow,
    #[error("tool {0} has no settled outcome")]
    UnsettledCall(ToolCallId),
    #[error("no settled call {0} in this session; list calls with {{}} to find one")]
    UnknownCall(ToolCallId),
    #[error("no settled artifact {0} in this session; list calls with {{}} to find one")]
    UnknownArtifact(ArtifactId),
    #[error("{0}")]
    ToolHistoryUnreadable(#[from] ToolHistoryError),
    #[error("{0}")]
    ToolRowsUnreadable(#[source] Box<grapt_engine::continuation::tool_history::ToolRowsError>),
    #[error("{0}")]
    WindowUnreadable(#[from] recent::WindowError),
    #[error("{0}")]
    NestedOutputUnreadable(#[from] crate::continuation::nested_terminal::NestedOutputError),
}

#[cfg(test)]
impl From<HistorySourceError> for String {
    fn from(error: HistorySourceError) -> Self {
        error.to_string()
    }
}

impl From<grapt_engine::continuation::tool_history::ToolRowsError> for HistorySourceError {
    fn from(error: grapt_engine::continuation::tool_history::ToolRowsError) -> Self {
        Self::ToolRowsUnreadable(Box::new(error))
    }
}
