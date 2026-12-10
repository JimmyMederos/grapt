//! Status-only views of native nested admissions; no payload reads or retained cache.
use super::*;
use grapt_api::wire::{ToolProgressEntry, ToolProgressMetadata, ToolProgressStatus};

pub(in crate::dogfood) fn parent(
    store: &EventStore,
    session: &SessionId,
    call: &ToolCallId,
) -> Result<Option<ToolCallId>, ProgressError> {
    let mut parent = None;
    for (_, data) in scoped_rows(
        store,
        session,
        "session.tool.nested.started.1",
        None,
        None,
        Scope::Call(Some(call), "$.call"),
        MAX_CONTINUATION_ROWS,
    )? {
        let value = serde_json::from_str(&data).map_err(ProgressError::InvalidAdmissionJson)?;
        let fact = grapt_store::event::session_tool_nested::decode(&value)
            .map_err(ProgressError::CorruptAdmission)?;
        if fact.call() == call {
            if parent.is_some() {
                return Err(ProgressError::DuplicateCall);
            }
            parent = Some(fact.parent().clone());
        }
    }
    Ok(parent)
}

/// The visible model call owns both the row and its assistant message.
pub(in crate::dogfood) fn owner(
    store: &EventStore,
    session: &SessionId,
    call: &ToolCallId,
) -> Result<Option<(ToolCallId, MessageId)>, ProgressError> {
    let display = parent(store, session, call)?.unwrap_or_else(|| call.clone());
    let page = grapt_session::SessionHistoryStore::over(store)
        .tool_call_page_for(session, &display)
        .map_err(ProgressError::UnreadableHistory)?;
    match page.rows() {
        [row] if row.call() == &display => Ok(Some((display, row.message().clone()))),
        [] => Ok(None),
        _ => Err(ProgressError::AmbiguousOwnership),
    }
}

pub(in crate::dogfood) fn snapshot(
    store: &EventStore,
    session: &SessionId,
    parent: &ToolCallId,
    live: bool,
) -> Result<Option<ToolProgressMetadata>, ProgressError> {
    let mut calls = Vec::new();
    for (_, data) in scoped_rows(
        store,
        session,
        "session.tool.nested.started.1",
        None,
        None,
        Scope::Call(Some(parent), "$.parent"),
        MAX_CONTINUATION_ROWS,
    )? {
        let value = serde_json::from_str(&data).map_err(ProgressError::InvalidAdmissionJson)?;
        let fact = grapt_store::event::session_tool_nested::decode(&value)
            .map_err(ProgressError::CorruptAdmission)?;
        if fact.parent() == parent {
            if calls.len() >= 64 || calls.iter().any(|(call, _, _)| call == fact.call()) {
                return Err(ProgressError::AdmissionBoundOrDuplicate);
            }
            calls.push((
                fact.call().clone(),
                fact.tool().as_str().to_owned(),
                ToolProgressStatus::Running,
            ));
        }
    }
    if calls.is_empty() {
        return Ok(None);
    }
    let mut parent_done = false;
    let mut closed = std::collections::BTreeSet::new();
    for ScopedTerminal { terminal: data, .. } in scoped_terminals(
        store,
        session,
        None,
        None,
        Scope::Composition(parent),
        MAX_CONTINUATION_ROWS,
    )? {
        let StoredTerminal::Readable(fact) = data else {
            continue;
        };
        if fact.call() == parent {
            parent_done = true;
        }
        if let Some((_, _, status)) = calls.iter_mut().find(|(call, _, _)| call == fact.call()) {
            if !closed.insert(fact.call().clone()) {
                return Err(ProgressError::DuplicateTerminal);
            }
            *status = if matches!(fact.outcome(), ToolTerminalOutcome::Completed { .. }) {
                ToolProgressStatus::Completed
            } else {
                ToolProgressStatus::Error
            };
        }
    }
    if live && parent_done {
        return Ok(None);
    }
    let entries = calls
        .into_iter()
        .map(|(_, tool, status)| {
            ToolProgressEntry::new(
                &tool,
                if parent_done && status == ToolProgressStatus::Running {
                    ToolProgressStatus::Error
                } else {
                    status
                },
            )
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(ProgressError::InvalidMetadata)?;
    ToolProgressMetadata::new(entries)
        .map(Some)
        .map_err(ProgressError::InvalidMetadata)
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum ProgressError {
    #[error("{0}")]
    QueryFailed(#[from] grapt_store::session_event_queries::SessionQueryError),
    #[error("nested admission is not JSON")]
    InvalidAdmissionJson(#[source] serde_json::Error),
    #[error("nested admission corrupt")]
    CorruptAdmission(#[source] grapt_store::event::session_tool_terminal::PayloadError),
    #[error("nested call identity repeated")]
    DuplicateCall,
    #[error("progress call ownership is ambiguous")]
    AmbiguousOwnership,
    #[error("nested progress admission bound or duplicate")]
    AdmissionBoundOrDuplicate,
    #[error("nested terminal duplicated")]
    DuplicateTerminal,
    #[error("{0}")]
    UnreadableHistory(#[source] grapt_session::HistoryReadError),
    #[error("{0}")]
    InvalidMetadata(&'static str),
}

// Live publication reports progress failures as diagnostic text.
impl From<ProgressError> for String {
    fn from(error: ProgressError) -> Self {
        error.to_string()
    }
}
