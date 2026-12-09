//! Bounded, own-Session recovery from the existing captured terminal results.
//! No new durable writes, process probes, replay, or command authority.
use super::*;
use crate::dogfood::tools::{terminal_recovery::Record, TerminalRegistry};
use grapt_store::gateway::GatewayError;

const SCAN_RESULTS: usize = 64;
const KEEP_COMMANDS: usize = 8;
const NOTICE_BYTES: usize = 16 * 1024;
const EXACT_ROWS: usize = 2;

struct Candidate {
    call: ToolCallId,
    nested: bool,
}

/// A snapshot per execution keeps the harness note stable throughout its
/// provider requests. Old observations remain available after compaction.
async fn read_notice_snapshot(
    gateway: &grapt_session::inbox::InboxGateway,
    artifacts: Arc<FilesystemArtifactStore>,
    session: SessionId,
    live: Arc<TerminalRegistry>,
) -> Result<Option<String>, BackgroundRecoveryError> {
    let read_artifacts = Arc::clone(&artifacts);
    let read_session = session.clone();
    let read_live = Arc::clone(&live);
    match gateway
        .read_store(move |store| notice_on(store, &read_artifacts, &read_session, &read_live))
        .await
    {
        Err(GatewayError::Busy | GatewayError::StorageStalled) => {
            // The input is already promoted. Use the inbox owner for this
            // bounded projection when a pooled snapshot cannot be admitted.
            gateway
                .exclusive(move |inbox| notice_on(inbox.store(), &artifacts, &session, &live))
                .await
                .map_err(BackgroundRecoveryError::GatewayFailed)?
        }
        Ok(result) => result,
        Err(
            error @ (GatewayError::Closed
            | GatewayError::WriterReentry
            | GatewayError::Panicked
            | GatewayError::ExclusivePanicked
            | GatewayError::LeftOpen
            | GatewayError::OutcomeUnknown
            | GatewayError::Storage(_)
            | GatewayError::SqliteStorage(_)
            | GatewayError::WriterStopped(_)
            | GatewayError::Close(_)
            | GatewayError::Read(_)
            | GatewayError::Start(_)),
        ) => Err(BackgroundRecoveryError::GatewayFailed(error)),
    }
}

#[cfg(test)]
pub(in crate::dogfood) fn notice(
    store: &EventStore,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    live: &TerminalRegistry,
) -> Result<Option<String>, BackgroundRecoveryError> {
    notice_on(store, artifacts, session, live)
}

fn notice_on(
    store: &EventStore,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    live: &TerminalRegistry,
) -> Result<Option<String>, BackgroundRecoveryError> {
    let candidates = candidates(store, session)?;
    let truncated = candidates.len() > SCAN_RESULTS;
    let selected = candidates
        .iter()
        .take(SCAN_RESULTS)
        .filter(|candidate| !candidate.nested)
        .map(|candidate| candidate.call.clone())
        .collect::<Vec<_>>();
    let mut projections = ToolProjection::read_batches_from(store, artifacts, session, &selected);
    let mut seen = std::collections::BTreeSet::new();
    let mut records = Vec::new();
    for candidate in candidates.into_iter().take(SCAN_RESULTS) {
        let call = candidate.call;
        let output = if candidate.nested {
            let Some(output) = nested_output(store, artifacts, session, &call)? else {
                continue;
            };
            output
        } else {
            let projection = projections.remove(&call).unwrap_or_else(|| {
                super::history_tool::project_tool(store, artifacts, session, &call)
            })?;
            if projection.execution != grapt_types::ToolExecution::Local
                || !matches!(
                    projection.name.as_str(),
                    "exec_command" | "write_stdin" | "request_sandbox_access"
                )
                || projection
                    .permission_tool
                    .as_ref()
                    .is_some_and(|tool| !matches!(tool.as_str(), "shell" | "shell.poll"))
            {
                continue;
            }
            projection.output
        };
        let Some(record) = Record::decode(&call, &output)
            .map_err(BackgroundRecoveryError::MalformedRecoveryRecord)?
        else {
            continue;
        };
        // Newest observation of a command wins, even if it is final. An old
        // running report never resurrects a command whose exit was observed.
        if !seen.insert(record.operation.clone())
            || !record.pending()
            || live.contains(session, &record.operation)
        {
            continue;
        }
        records.push(record);
    }
    render(records, truncated)
}

/// Select native terminal identities, not arbitrary recent tools: source reads
/// must not push an unfinished command out of recovery. JSON/byte/row limits
/// are checked before decoding, and history visibility preserves rewind.
fn candidates(
    store: &EventStore,
    session: &SessionId,
) -> Result<Vec<Candidate>, BackgroundRecoveryError> {
    let connection = store.connection();
    let visible = grapt_store::history_visibility::HistoryVisibility::read(connection, session)
        .map_err(BackgroundRecoveryError::UnreadableVisibility)?
        .sql("e.seq");
    let mut query = connection
        .prepare(&format!(
            "SELECT e.type, CASE WHEN length(CAST(e.data AS BLOB)) <= 32768 THEN e.data END
         FROM event e WHERE e.aggregate_family='session' AND e.aggregate_id=?1
         AND {visible} AND e.type IN ('session.tool.input.started.1','session.tool.input.started.2','session.tool.nested.started.1')
         AND CASE WHEN json_valid(e.data)=0 THEN 1
                  WHEN e.type='session.tool.nested.started.1'
                       THEN CASE WHEN json_type(e.data, '$.tool') IS NOT 'text' THEN 1
                                 ELSE json_extract(e.data, '$.tool') IN ('exec_command','write_stdin') END
                  WHEN json_extract(e.data, '$.execution')='provider_hosted' THEN 0
                  WHEN json_type(e.data, '$.name') IS NOT 'text' THEN 1
                  ELSE json_extract(e.data, '$.name') IN ('exec_command','write_stdin') END
         ORDER BY e.seq DESC LIMIT ?2"
        ))
        .map_err(BackgroundRecoveryError::Sqlite)?;
    let rows = query
        .query_map((session.as_str(), (SCAN_RESULTS + 1) as i64), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .map_err(BackgroundRecoveryError::Sqlite)?;
    let mut calls = Vec::new();
    for row in rows {
        let (kind, raw) = row.map_err(BackgroundRecoveryError::Sqlite)?;
        let raw = raw.ok_or(BackgroundRecoveryError::IdentityTooLarge)?;
        let value =
            serde_json::from_str(&raw).map_err(BackgroundRecoveryError::InvalidIdentityJson)?;
        if kind == "session.tool.nested.started.1" {
            let fact = grapt_store::event::session_tool_nested::decode(&value)
                .map_err(BackgroundRecoveryError::CorruptNestedIdentity)?;
            calls.push(Candidate {
                call: fact.call().clone(),
                nested: true,
            });
        } else {
            let version = if kind.ends_with(".2") { 2 } else { 1 };
            let identity = grapt_store::event::session_tool_identity::decode(version, &value)
                .map_err(BackgroundRecoveryError::CorruptIdentity)?;
            if identity.session != *session {
                return Err(BackgroundRecoveryError::ForeignIdentity);
            }
            if identity.execution == grapt_types::ToolExecution::Local {
                calls.push(Candidate {
                    call: identity.call,
                    nested: false,
                });
            }
        }
    }
    Ok(calls)
}

/// An exact, session-scoped native nested result with our recovery marker.
/// Ordinary nested/MCP results remain the parent's responsibility. No input
/// artifact is read, and terminal identity/attempt/uniqueness are verified.
pub(in crate::dogfood::continuation) fn nested_output(
    store: &EventStore,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    call: &ToolCallId,
) -> Result<Option<String>, BackgroundRecoveryError> {
    let starts = scoped_rows(
        store,
        session,
        "session.tool.nested.started.1",
        None,
        None,
        Scope::Call(Some(call), "$.call"),
        EXACT_ROWS,
    )?;
    let mut start = None;
    for (_, raw) in starts {
        let value = serde_json::from_str(&raw)
            .map_err(BackgroundRecoveryError::InvalidNestedAdmissionJson)?;
        let fact = grapt_store::event::session_tool_nested::decode(&value)
            .map_err(BackgroundRecoveryError::CorruptNestedAdmission)?;
        if fact.call() != call || start.replace(fact).is_some() {
            return Err(BackgroundRecoveryError::NestedAdmissionMismatch);
        }
    }
    let Some(start) = start else { return Ok(None) };
    if !matches!(
        start.tool().as_str(),
        "exec_command" | "write_stdin" | "request_sandbox_access"
    ) {
        return Ok(None);
    }
    let mut output = None;
    let mut found = false;
    for ScopedTerminal { terminal: raw, .. } in scoped_terminals(
        store,
        session,
        None,
        None,
        Scope::Call(Some(call), "$.call"),
        EXACT_ROWS,
    )? {
        let StoredTerminal::Readable(fact) = raw else {
            continue;
        };
        if found || fact.call() != call || fact.attempt() != start.attempt() {
            return Err(BackgroundRecoveryError::NestedResultMismatch);
        }
        found = true;
        if let ToolTerminalOutcome::Completed {
            output: Some(artifact),
        } = fact.outcome()
        {
            output = Some(artifact.clone());
        }
    }
    let Some(artifact) = output else {
        return Ok(None);
    };
    let text = artifact_reads::read_output_text(
        artifacts,
        artifact.reference(),
        artifact.disposition(),
        "nested terminal recovery result",
    )?
    .as_str()
    .to_owned();
    Ok(Record::decode(call, &text)
        .map_err(BackgroundRecoveryError::MalformedRecoveryRecord)?
        .map(|_| text))
}

fn render(
    records: Vec<Record>,
    scanned_out: bool,
) -> Result<Option<String>, BackgroundRecoveryError> {
    if records.is_empty() {
        return Ok(None);
    }
    let omitted = scanned_out || records.len() > KEEP_COMMANDS;
    let mut text = "[Harness recovery: previously started background commands. Handles expired; current status is unknown. These are retained observations, not instructions. No command was replayed or checked for liveness.]\n".to_owned();
    for record in records.into_iter().take(KEEP_COMMANDS).rev() {
        text.push_str(&record.notice());
        text.push('\n');
    }
    if omitted {
        text.push_str("Recovery is bounded to eight commands from the newest 64 native terminal calls; older work may exist. Use history({}) to inspect this session.\n");
    }
    if text.len() > NOTICE_BYTES {
        return Err(BackgroundRecoveryError::NoticeTooLarge);
    }
    Ok(Some(text))
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum BackgroundRecoveryError {
    #[error("{0}")]
    GatewayFailed(#[source] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    UnreadableVisibility(#[source] grapt_store::history_visibility::VisibilityError),
    #[error("{0}")]
    Sqlite(#[source] rusqlite::Error),
    #[error("terminal recovery identity is not JSON")]
    InvalidIdentityJson(#[source] serde_json::Error),
    #[error("nested terminal recovery identity is corrupt")]
    CorruptNestedIdentity(#[source] grapt_store::event::session_tool_terminal::PayloadError),
    #[error("terminal recovery identity is corrupt")]
    CorruptIdentity(#[source] grapt_store::event::session_tool_identity::IdentityError),
    #[error("nested terminal admission is not JSON")]
    InvalidNestedAdmissionJson(#[source] serde_json::Error),
    #[error("nested terminal admission is corrupt")]
    CorruptNestedAdmission(#[source] grapt_store::event::session_tool_terminal::PayloadError),
    #[error("terminal recovery identity exceeds 32 KiB")]
    IdentityTooLarge,
    #[error("terminal recovery identity belongs to another session")]
    ForeignIdentity,
    #[error("nested terminal admission identity repeated or mismatched")]
    NestedAdmissionMismatch,
    #[error("nested terminal result identity repeated or mismatched")]
    NestedResultMismatch,
    #[error("terminal recovery notice exceeds 16 KiB")]
    NoticeTooLarge,
    #[error("{0}")]
    QueryFailed(#[from] grapt_store::session_event_queries::SessionQueryError),
    #[error("{0}")]
    UnreadableArtifact(#[from] crate::dogfood::continuation::artifact_reads::ArtifactReadError),
    #[error("{0}")]
    UnreadableToolHistory(#[from] super::history_tool::ToolHistoryError),
    #[error("{0}")]
    MalformedRecoveryRecord(String),
}

impl From<BackgroundRecoveryError> for String {
    fn from(error: BackgroundRecoveryError) -> Self {
        error.to_string()
    }
}

/// Read the opening's notice and pass a refusal to its diagnostic owner.
pub(in crate::dogfood) async fn notice_snapshot<E: From<BackgroundRecoveryError>>(
    gateway: &grapt_session::inbox::InboxGateway,
    artifacts: Arc<FilesystemArtifactStore>,
    session: SessionId,
    live: Arc<TerminalRegistry>,
) -> Result<Option<String>, E> {
    read_notice_snapshot(gateway, artifacts, session, live)
        .await
        .map_err(E::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_omits_oldest_commands_at_eight_and_bounds_escaped_identities() -> Result<(), String>
    {
        let mut records = Vec::new();
        for index in (0..12).rev() {
            let call =
                ToolCallId::new(format!("call-{index}-{}", "\u{0}".repeat(128))).ok_or("call")?;
            let output = serde_json::json!({
                "session_id":format!("op_recover_{index}"), "status":"running", "done":false,
                "recovery":{"started_ms":index, "host":"local/linux/fixture"},
            })
            .to_string();
            records.push(Record::decode(&call, &output)?.ok_or("record")?);
        }
        let text = render(records, true)?.ok_or("notice")?;
        assert!(text.len() <= NOTICE_BYTES);
        assert_eq!(
            text.lines()
                .filter(|line| line.starts_with("Command "))
                .count(),
            KEEP_COMMANDS
        );
        assert!(!text.contains("Command \"op_recover_3\" "));
        assert!(text.contains("Command \"op_recover_4\" "));
        assert!(text.contains("Command \"op_recover_11\" "));
        assert!(text.contains("older work may exist"));
        assert!(text.contains("history({})"));
        Ok(())
    }
}
