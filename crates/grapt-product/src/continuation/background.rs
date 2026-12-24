//! Bounded, own-Session recovery from the existing captured terminal results.
//! No new durable writes, process probes, replay, or command authority.
use super::*;
use crate::tools::{terminal_recovery::Record, TerminalRegistry};
use grapt_store::gateway::GatewayError;

const SCAN_RESULTS: usize = 64;
const KEEP_COMMANDS: usize = 8;
const NOTICE_BYTES: usize = 16 * 1024;

struct Candidate {
    seq: i64,
    call: ToolCallId,
    native: Native,
}

/// The native calls that may leave a command behind.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Native {
    Terminal,
    /// A terminal call within another tool's.
    Nested,
    /// A one-shot command, which leaves one only as a handle it returned.
    Shell,
}

/// A snapshot per execution keeps the harness note stable throughout its
/// provider requests. Old observations remain available after compaction.
pub(crate) async fn notice_snapshot(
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
pub(crate) fn notice(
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
    let mut candidates = calls(store, session, Native::Terminal, None)?;
    let truncated = candidates.len() > SCAN_RESULTS;
    candidates.truncate(SCAN_RESULTS);
    // Apart, so that ordinary commands do not crowd a terminal out. This
    // service records the end of every one its own calls left running.
    let mut shells = calls(store, session, Native::Shell, live.began_ms())?;
    shells.truncate(SCAN_RESULTS);
    candidates.append(&mut shells);
    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.seq));
    let selected = candidates
        .iter()
        .filter(|candidate| candidate.native != Native::Nested)
        .map(|candidate| candidate.call.clone())
        .collect::<Vec<_>>();
    let mut projections = ToolProjection::read_batches_from(store, artifacts, session, &selected);
    let mut seen = std::collections::BTreeSet::new();
    let mut records = Vec::new();
    for Candidate { call, native, .. } in candidates {
        let output = if native == Native::Nested {
            let Some(output) = super::nested_terminal::output(store, artifacts, session, &call)?
            else {
                continue;
            };
            output
        } else {
            let projection = projections.remove(&call).unwrap_or_else(|| {
                super::history_tool::project_tool(store, artifacts, session, &call)
            });
            let projection = match projection {
                // Most of these left nothing running, so one that cannot be
                // read is no reason to refuse the turn.
                Err(_) if native == Native::Shell => continue,
                projection => projection?,
            };
            let named = match native {
                Native::Shell => {
                    projection.name == "shell" && Record::is_handle(&projection.output)
                }
                Native::Terminal | Native::Nested => matches!(
                    projection.name.as_str(),
                    "exec_command" | "write_stdin" | "request_sandbox_access"
                ),
            };
            if projection.execution != grapt_types::ToolExecution::Local
                || !named
                || projection
                    .permission_tool
                    .as_ref()
                    .is_some_and(|tool| !matches!(tool.as_str(), "shell" | "shell.poll"))
            {
                continue;
            }
            projection.output
        };
        let Some(record) = Record::decode(&call, &output)? else {
            continue;
        };
        // Newest observation of a command wins, even if it is final. An old
        // running report never resurrects a command whose exit was observed.
        if !seen.insert(record.operation.clone())
            || !record.pending()
            || live.contains(session, &record.operation)
            || (native == Native::Shell && end_recorded(store, session, &record.operation)?)
        {
            continue;
        }
        records.push(record);
    }
    render(records, truncated)
}

/// Whether `session` was given the record of the end of its command `task`.
fn end_recorded(
    store: &EventStore,
    session: &SessionId,
    task: &grapt_types::OperationId,
) -> Result<bool, BackgroundRecoveryError> {
    store
        .connection()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM session_pending WHERE session_id = ?1 AND id = ?2)
                 OR EXISTS(SELECT 1 FROM session_message WHERE session_id = ?1 AND id = ?2)",
            (session.as_str(), crate::background_shell::record_id(task)),
            |row| row.get(0),
        )
        .map_err(BackgroundRecoveryError::Sqlite)
}

/// Select `native` identities, not arbitrary recent tools: source reads
/// must not push an unfinished command out of recovery. JSON/byte/row limits
/// are checked before decoding, and history visibility preserves rewind.
fn calls(
    store: &EventStore,
    session: &SessionId,
    native: Native,
    before_ms: Option<i64>,
) -> Result<Vec<Candidate>, BackgroundRecoveryError> {
    let (names, nested) = match native {
        Native::Shell => ("'shell'", ""),
        Native::Terminal | Native::Nested => (
            "'exec_command','write_stdin'",
            ",'session.tool.nested.started.1'",
        ),
    };
    let connection = store.connection();
    let visible = grapt_store::history_visibility::HistoryVisibility::read(connection, session)
        .map_err(BackgroundRecoveryError::UnreadableVisibility)?
        .sql("e.seq");
    let mut query = connection
        .prepare(&format!(
            "SELECT e.type, CASE WHEN length(CAST(e.data AS BLOB)) <= 32768 THEN e.data END, e.seq
         FROM event e WHERE e.aggregate_family='session' AND e.aggregate_id=?1
         AND {visible} AND e.type IN ('session.tool.input.started.1','session.tool.input.started.2'{nested})
         AND e.created < ?3
         AND CASE WHEN json_valid(e.data)=0 THEN 1
                  WHEN e.type='session.tool.nested.started.1'
                       THEN CASE WHEN json_type(e.data, '$.tool') IS NOT 'text' THEN 1
                                 ELSE json_extract(e.data, '$.tool') IN ({names}) END
                  WHEN json_extract(e.data, '$.execution')='provider_hosted' THEN 0
                  WHEN json_type(e.data, '$.name') IS NOT 'text' THEN 1
                  ELSE json_extract(e.data, '$.name') IN ({names}) END
         ORDER BY e.seq DESC LIMIT ?2"
        ))
        .map_err(BackgroundRecoveryError::Sqlite)?;
    let scan = (SCAN_RESULTS + 1) as i64;
    let rows = query
        .query_map(
            (session.as_str(), scan, before_ms.unwrap_or(i64::MAX)),
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )
        .map_err(BackgroundRecoveryError::Sqlite)?;
    let mut calls = Vec::new();
    for row in rows {
        let (kind, raw, seq) = row.map_err(BackgroundRecoveryError::Sqlite)?;
        let raw = raw.ok_or(BackgroundRecoveryError::IdentityTooLarge)?;
        let value =
            serde_json::from_str(&raw).map_err(BackgroundRecoveryError::InvalidIdentityJson)?;
        if kind == "session.tool.nested.started.1" {
            let fact = grapt_store::event::session_tool_nested::decode(&value)
                .map_err(BackgroundRecoveryError::CorruptNestedIdentity)?;
            calls.push(Candidate {
                seq,
                call: fact.call().clone(),
                native: Native::Nested,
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
                    seq,
                    call: identity.call,
                    native,
                });
            }
        }
    }
    Ok(calls)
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
pub(crate) enum BackgroundRecoveryError {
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
    #[error("terminal recovery identity exceeds 32 KiB")]
    IdentityTooLarge,
    #[error("terminal recovery identity belongs to another session")]
    ForeignIdentity,
    #[error("terminal recovery notice exceeds 16 KiB")]
    NoticeTooLarge,
    #[error("{0}")]
    NestedOutputUnreadable(#[from] super::nested_terminal::NestedOutputError),
    #[error("{0}")]
    UnreadableToolHistory(#[from] super::history_tool::ToolHistoryError),
    #[error("{0}")]
    MalformedRecoveryRecord(#[from] crate::tools::terminal_recovery::DecodeError),
}

#[cfg(test)]
impl From<BackgroundRecoveryError> for String {
    fn from(error: BackgroundRecoveryError) -> Self {
        error.to_string()
    }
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
            records.push(
                Record::decode(&call, &output)
                    .map_err(BackgroundRecoveryError::from)?
                    .ok_or("record")?,
            );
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
