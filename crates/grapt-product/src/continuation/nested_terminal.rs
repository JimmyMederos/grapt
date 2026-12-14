//! The captured result of a native nested terminal call, read only when it
//! carries the background-command recovery marker. Background recovery and
//! the history tool both read it; neither owns the other.
use super::*;
use crate::tools::terminal_recovery::Record;

const EXACT_ROWS: usize = 2;

/// An exact, session-scoped native nested result with our recovery marker.
/// Ordinary nested/MCP results remain the parent's responsibility. No input
/// artifact is read, and terminal identity/attempt/uniqueness are verified.
pub(super) fn output(
    store: &EventStore,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    call: &ToolCallId,
) -> Result<Option<String>, NestedOutputError> {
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
        let value = serde_json::from_str(&raw).map_err(NestedOutputError::InvalidAdmissionJson)?;
        let fact = grapt_store::event::session_tool_nested::decode(&value)
            .map_err(NestedOutputError::CorruptAdmission)?;
        if fact.call() != call || start.replace(fact).is_some() {
            return Err(NestedOutputError::AdmissionMismatch);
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
            return Err(NestedOutputError::ResultMismatch);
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
    Ok(Record::decode(call, &text)?.map(|_| text))
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum NestedOutputError {
    #[error("nested terminal admission is not JSON")]
    InvalidAdmissionJson(#[source] serde_json::Error),
    #[error("nested terminal admission is corrupt")]
    CorruptAdmission(#[source] grapt_store::event::session_tool_terminal::PayloadError),
    #[error("nested terminal admission identity repeated or mismatched")]
    AdmissionMismatch,
    #[error("nested terminal result identity repeated or mismatched")]
    ResultMismatch,
    #[error("{0}")]
    QueryFailed(#[from] grapt_store::session_event_queries::SessionQueryError),
    #[error("{0}")]
    UnreadableArtifact(#[from] artifact_reads::ArtifactReadError),
    #[error("{0}")]
    MalformedRecoveryRecord(#[from] crate::tools::terminal_recovery::DecodeError),
}
