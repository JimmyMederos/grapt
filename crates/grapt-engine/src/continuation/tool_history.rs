//! Durable tool-call, permission-ask, identity and terminal-output history
//! reconstruction shared by continuation request assembly, compaction recent
//! projections, and product history views.

use std::collections::{HashMap, HashSet};

use grapt_provider::ToolName;
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::session_event_queries::{scoped_rows, Scope};
use grapt_store::write::EventStore;
use grapt_types::{EventSeq, MessageId, SessionId, ToolCallId, ToolExecution};

use super::artifact_reads::{read_text as read_artifact_text, ArtifactReadError};
use super::reused::{ReusedCalls, ReusedCallsError};
use super::rows::{
    charge_recent, BoundedWindow, DurableToolHistory, LocalImageRead, PermissionCall, StoredCall,
    StoredOutput, StoredToolProjection, WindowError, MAX_CONTINUATION_ROWS, TOOL_CALL_LABEL,
};
use super::tool_outputs::{PermissionAskRow, ToolOutputAssemblyError, ToolOutputFormatHost};
use super::tool_policies::{
    tool_matches_permission, EDIT_TOOL, READ_TOOL, SHELL_TOOL, VIEW_IMAGE_TOOL, WRITE_TOOL,
};

#[cfg(test)]
thread_local! {
    pub(super) static PERMISSION_QUERIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) mod selected;
mod window;
pub use window::ToolRead;
pub(super) use window::ToolWindow;

#[derive(Debug)]
pub struct ToolIdentity {
    pub seq: u64,
    pub message: MessageId,
    pub call: ToolCallId,
    pub tool: ToolName,
    pub execution: ToolExecution,
    pub explicit_execution: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum ToolRowsError {
    #[error("tool {0} has duplicate durable ToolCalled content")]
    DuplicateCall(ToolCallId),
    #[error("tool identity does not precede its own assistant call")]
    IdentityOutOfOrder,
    #[error("tool identity conflicts with its permission action")]
    IdentityPermissionConflict,
    #[error("{0}")]
    WindowUnreadable(#[from] WindowError),
    #[error("{0}")]
    QueryFailed(#[from] grapt_store::session_event_queries::SessionQueryError),
    #[error("{0}")]
    ArtifactUnreadable(#[from] ArtifactReadError),
    #[error("{0}")]
    ReusedCalls(#[from] ReusedCallsError),
    #[error("{0}")]
    OutputAssembly(#[from] ToolOutputAssemblyError),
    #[error("permission ask is not JSON: {0}")]
    AskJson(#[source] serde_json::Error),
    #[error("permission ask is corrupt: {0}")]
    AskDecode(#[source] Box<dyn std::error::Error + Send + Sync + 'static>),
    #[error("tool identity is not JSON: {0}")]
    IdentityJson(#[source] serde_json::Error),
    #[error("{0}")]
    IdentityDecode(#[source] grapt_store::event::session_tool_identity::IdentityError),
    #[error("tool projection is not JSON: {0}")]
    ProjectionJson(#[source] serde_json::Error),
    #[error("{0}")]
    ProjectionDecode(#[source] grapt_store::event::session_tool_projection::ProjectionError),
    #[error("duplicate recorded tool projection")]
    DuplicateProjection,
    #[error("tool projection conflicts with its durable identity or sequence order")]
    ProjectionMismatch,
    #[error("permission source messageID is invalid")]
    InvalidSourceMessage(#[source] grapt_types::IdError),
    #[error("permission.asked.2 was not decoded")]
    UndecodedAsk,
    #[error("tool identity belongs to another Session")]
    ForeignIdentity,
    #[error("duplicate recorded tool identity")]
    DuplicateIdentity,
    #[error("recorded tool name is invalid")]
    InvalidToolName,
    #[error("tool identities exceed the history row bound")]
    IdentityRowBound,
    #[error("duplicate recorded tool identity across versions")]
    DuplicateVersionedIdentity,
    #[error("permission source is not an object")]
    SourceNotObject,
    #[error("permission source type is absent")]
    MissingSourceType,
    #[error("tool permission source has unknown or missing fields")]
    InvalidSourceFields,
    #[error("permission source messageID is absent")]
    MissingSourceMessage,
    #[error("permission source callID is absent")]
    MissingSourceCall,
    #[error("permission source callID is invalid")]
    InvalidSourceCall,
    #[error("tool {0} has duplicate permission asks")]
    DuplicateAsk(ToolCallId),
    #[error("tool {call} has unusable durable action {action:?}")]
    InvalidAction { call: ToolCallId, action: String },
}

/// A tool-history fault inside a recent window is a window refusal that is
/// never a capacity one, so a later start is not tried.
impl From<ToolRowsError> for WindowError {
    fn from(error: ToolRowsError) -> Self {
        Self::Tool(Box::new(error))
    }
}

#[cfg(any(test, feature = "testkit"))]
impl From<ToolRowsError> for String {
    fn from(error: ToolRowsError) -> Self {
        error.to_string()
    }
}

pub fn permission_calls<'a>(
    source: impl Into<ToolRead<'a>>,
    session: &SessionId,
    host: &dyn ToolOutputFormatHost,
    from: Option<EventSeq>,
    until: Option<EventSeq>,
) -> Result<Vec<PermissionCall>, ToolRowsError> {
    let source = source.into();
    let labels = source.labels(session)?;
    permission_calls_for(
        source.store,
        session,
        host,
        (from, until),
        None,
        MAX_CONTINUATION_ROWS,
        &labels,
    )
}

/// `target` is a recorded id; each ask is labelled with the call it belongs to.
pub fn permission_calls_for(
    store: &EventStore,
    session: &SessionId,
    host: &dyn ToolOutputFormatHost,
    (from, until): (Option<EventSeq>, Option<EventSeq>),
    target: Option<&ToolCallId>,
    max_rows: usize,
    reused: &ReusedCalls,
) -> Result<Vec<PermissionCall>, ToolRowsError> {
    #[cfg(test)]
    PERMISSION_QUERIES.set(PERMISSION_QUERIES.get() + 1);
    let rows = scoped_rows(
        store,
        session,
        "permission.asked.2",
        from,
        until,
        Scope::Call(target, "$.source.callID"),
        max_rows,
    )?;
    decode_permission_calls(host, rows, reused)
}

pub fn decode_permission_calls(
    host: &dyn ToolOutputFormatHost,
    rows: Vec<(u64, String)>,
    reused: &ReusedCalls,
) -> Result<Vec<PermissionCall>, ToolRowsError> {
    let mut calls: Vec<PermissionCall> = Vec::new();
    for (seq, data) in rows {
        let value = serde_json::from_str(&data).map_err(ToolRowsError::AskJson)?;
        let row = host
            .decode_permission_ask(&value)
            .map_err(ToolRowsError::AskDecode)?
            .ok_or(ToolRowsError::UndecodedAsk)?;
        let PermissionAskRow::Asked { action, source } = row else {
            continue;
        };
        let Some(source) = source else {
            continue;
        };
        let Some((message, call)) = tool_source(&source)? else {
            continue;
        };
        let call = reused.label(&call, seq);
        if calls.iter().any(|existing| existing.call == call) {
            return Err(ToolRowsError::DuplicateAsk(call));
        }
        let tool = tool_name(&action, &call)?;
        calls.push(PermissionCall {
            input: message,
            call,
            tool,
        });
    }
    Ok(calls)
}

/// The tool a recorded permission was asked for.
///
/// The built-in actions are their own vocabulary and keep their mappings. An
/// MCP tool's durable action IS its published qualified name, so it is carried
/// through and VALIDATED rather than matched against a list.
pub fn tool_name(action: &str, call: &ToolCallId) -> Result<ToolName, ToolRowsError> {
    let name = match action {
        "read" => READ_TOOL,
        "write" | "fs.modify" => EDIT_TOOL,
        "fs.create" | "fs.overwrite" => WRITE_TOOL,
        "shell" => SHELL_TOOL,
        recorded => recorded,
    };
    ToolName::new(name).ok_or_else(|| ToolRowsError::InvalidAction {
        call: call.clone(),
        action: action.to_owned(),
    })
}

pub fn tool_source(
    value: &serde_json::Value,
) -> Result<Option<(MessageId, ToolCallId)>, ToolRowsError> {
    let object = value.as_object().ok_or(ToolRowsError::SourceNotObject)?;
    let kind = object
        .get("type")
        .and_then(serde_json::Value::as_str)
        .ok_or(ToolRowsError::MissingSourceType)?;
    if kind != "tool" {
        return Ok(None);
    }
    if object.len() != 3 {
        return Err(ToolRowsError::InvalidSourceFields);
    }
    let message = object
        .get("messageID")
        .and_then(serde_json::Value::as_str)
        .ok_or(ToolRowsError::MissingSourceMessage)?
        .parse::<MessageId>()
        .map_err(ToolRowsError::InvalidSourceMessage)?;
    let call = ToolCallId::new(
        object
            .get("callID")
            .and_then(serde_json::Value::as_str)
            .ok_or(ToolRowsError::MissingSourceCall)?,
    )
    .ok_or(ToolRowsError::InvalidSourceCall)?;
    Ok(Some((message, call)))
}

/// `target` is a recorded id; each identity is labelled with its own call.
pub fn tool_identities(
    store: &EventStore,
    session: &SessionId,
    (from, until): (Option<EventSeq>, Option<EventSeq>),
    target: Option<&ToolCallId>,
    max_rows: usize,
    reused: &ReusedCalls,
) -> Result<Vec<ToolIdentity>, ToolRowsError> {
    let mut identities = Vec::new();
    for (version, kind) in [
        (1, "session.tool.input.started.1"),
        (2, "session.tool.input.started.2"),
    ] {
        let rows = scoped_rows(
            store,
            session,
            kind,
            from,
            until,
            Scope::Call(target, "$.callID"),
            max_rows,
        )?;
        let decoded = decode_tool_identities(session, rows, version, reused)?;
        identities = merge_identities(identities, decoded, max_rows)?;
    }
    Ok(identities)
}

/// Read durable `session.tool.call.projected.1` records for the requested window.
pub fn tool_projections<'a>(
    source: impl Into<ToolRead<'a>>,
    session: &SessionId,
    (from, until): (Option<EventSeq>, Option<EventSeq>),
    max_rows: usize,
) -> Result<HashMap<ToolCallId, StoredToolProjection>, ToolRowsError> {
    let source = source.into();
    let rows = scoped_rows(
        source.store,
        session,
        "session.tool.call.projected.1",
        from,
        until,
        Scope::Call(None, "$.callID"),
        max_rows,
    )?;
    if rows.is_empty() {
        return Ok(HashMap::new());
    }
    let reused = source.labels(session)?;
    let mut projections = HashMap::new();
    for (seq, raw) in rows {
        let value = serde_json::from_str(&raw).map_err(ToolRowsError::ProjectionJson)?;
        let data = grapt_store::event::session_tool_projection::decode(1, &value)
            .map_err(ToolRowsError::ProjectionDecode)?;
        if data.session != *session {
            return Err(ToolRowsError::ForeignIdentity);
        }
        let call = reused.label(&data.call, seq);
        let wire_tool =
            ToolName::new(data.wire_tool.as_str()).ok_or(ToolRowsError::InvalidToolName)?;
        let canonical =
            ToolName::new(data.canonical.as_str()).ok_or(ToolRowsError::InvalidToolName)?;
        let stored = StoredToolProjection {
            seq,
            message: data.message,
            call: call.clone(),
            lens: data.lens,
            wire_tool,
            canonical,
        };
        if projections.insert(call, stored).is_some() {
            return Err(ToolRowsError::DuplicateProjection);
        }
    }
    Ok(projections)
}

pub fn decode_tool_identities(
    session: &SessionId,
    rows: Vec<(u64, String)>,
    version: u32,
    reused: &ReusedCalls,
) -> Result<Vec<ToolIdentity>, ToolRowsError> {
    let mut identities: Vec<ToolIdentity> = Vec::new();
    for (seq, raw) in rows {
        let value = serde_json::from_str(&raw).map_err(ToolRowsError::IdentityJson)?;
        let data = grapt_store::event::session_tool_identity::decode(version, &value)
            .map_err(ToolRowsError::IdentityDecode)?;
        if data.session != *session {
            return Err(ToolRowsError::ForeignIdentity);
        }
        let call = reused.label(&data.call, seq);
        if identities.iter().any(|held| held.call == call) {
            return Err(ToolRowsError::DuplicateIdentity);
        }
        identities.push(ToolIdentity {
            seq,
            message: data.message,
            call,
            tool: ToolName::new(data.tool.as_str()).ok_or(ToolRowsError::InvalidToolName)?,
            execution: data.execution,
            explicit_execution: version == 2,
        });
    }
    Ok(identities)
}

pub fn merge_identities(
    mut local: Vec<ToolIdentity>,
    hosted: Vec<ToolIdentity>,
    maximum: usize,
) -> Result<Vec<ToolIdentity>, ToolRowsError> {
    if local.len().saturating_add(hosted.len()) > maximum {
        return Err(ToolRowsError::IdentityRowBound);
    }
    for identity in hosted {
        if local.iter().any(|held| held.call == identity.call) {
            return Err(ToolRowsError::DuplicateVersionedIdentity);
        }
        local.push(identity);
    }
    Ok(local)
}

/// The identity and the ask recorded for one call must name the same tool.
pub fn ensure_paired(
    identity: Option<&ToolIdentity>,
    permission: Option<&PermissionCall>,
) -> Result<(), ToolRowsError> {
    match identity.zip(permission) {
        Some((identity, ask)) if !tool_matches_permission(&identity.tool, &ask.tool) => {
            Err(ToolRowsError::IdentityPermissionConflict)
        }
        _ => Ok(()),
    }
}

pub fn stored_calls<'a>(
    store: impl Into<ToolRead<'a>>,
    session: &SessionId,
    artifacts: &FilesystemArtifactStore,
    host: &dyn ToolOutputFormatHost,
    from: Option<EventSeq>,
    until: Option<EventSeq>,
) -> Result<Vec<StoredCall>, ToolRowsError> {
    let source = store.into();
    let window = BoundedWindow {
        from,
        until,
        max_rows: MAX_CONTINUATION_ROWS,
    };
    ToolWindow::read(source, session, artifacts, host, window)
        .map_err(ToolRowsError::from)
        .map_err(WindowError::from)?
        .read_calls(None, None, source.asks(session, window))
        .map_err(ToolRowsError::from)
}

pub fn stored_calls_for(
    store: &EventStore,
    session: &SessionId,
    artifacts: &FilesystemArtifactStore,
    host: &dyn ToolOutputFormatHost,
    window: BoundedWindow,
    target: Option<&ToolCallId>,
    budget: Option<&mut usize>,
) -> Result<Vec<StoredCall>, WindowError> {
    ToolWindow::read(store.into(), session, artifacts, host, window)
        .map_err(ToolRowsError::from)?
        .calls(target, budget)
}

pub fn assemble_calls(
    page: grapt_session::SessionToolCallPage,
    permissions: impl AsRef<[PermissionCall]>,
    identities: Vec<ToolIdentity>,
    artifacts: &FilesystemArtifactStore,
    budget: Option<&mut usize>,
    reused: &ReusedCalls,
) -> Result<Vec<StoredCall>, WindowError> {
    let rows = page.rows().iter().map(|row| CallContent {
        seq: row.committed().seq,
        call: row.call(),
        message: row.message(),
        payload: row.payload(),
        disposition: row.disposition(),
    });
    assemble_content(
        rows,
        permissions.as_ref(),
        identities,
        artifacts,
        budget,
        reused,
    )
}

pub(super) struct CallContent<'a> {
    pub seq: u64,
    pub call: &'a ToolCallId,
    pub message: &'a MessageId,
    pub payload: &'a grapt_types::ArtifactRef,
    pub disposition: grapt_types::CaptureDisposition,
}

pub(super) fn assemble_content<'a>(
    rows: impl ExactSizeIterator<Item = CallContent<'a>>,
    permissions: &[PermissionCall],
    identities: Vec<ToolIdentity>,
    artifacts: &FilesystemArtifactStore,
    mut budget: Option<&mut usize>,
    reused: &ReusedCalls,
) -> Result<Vec<StoredCall>, WindowError> {
    let identities_by_call: HashMap<&ToolCallId, &ToolIdentity> = identities
        .iter()
        .map(|identity| (&identity.call, identity))
        .collect();
    let permissions_by_call: HashMap<&ToolCallId, &PermissionCall> = permissions
        .iter()
        .map(|permission| (&permission.call, permission))
        .collect();
    let mut seen = HashSet::new();
    let mut calls = Vec::with_capacity(rows.len());
    for row in rows {
        let call = reused.label(row.call, row.seq);
        if !seen.insert(call.clone()) {
            return Err(ToolRowsError::DuplicateCall(call).into());
        }
        let identity = identities_by_call.get(&call).copied();
        if identity.is_some_and(|held| held.message != *row.message || held.seq >= row.seq) {
            return Err(ToolRowsError::IdentityOutOfOrder.into());
        }
        let permission = permissions_by_call.get(&call).copied();
        ensure_paired(identity, permission)?;
        let tool = identity
            .map(|held| held.tool.clone())
            .or_else(|| permission.map(|held| held.tool.clone()));
        if let Some(budget) = budget.as_mut() {
            let charge = TOOL_CALL_LABEL
                .len()
                .checked_add(tool.as_ref().map_or(0, |name| name.as_str().len()))
                .and_then(|value| value.checked_add(1))
                .and_then(|value| value.checked_add(row.payload.length() as usize))
                .and_then(|value| value.checked_add(1))
                .ok_or("recent tool calls overflow the request context bound")?;
            charge_recent(
                budget,
                charge,
                "recent tool calls exceed the request context bound",
            )?;
        }
        let arguments =
            read_artifact_text(artifacts, row.payload, row.disposition, "tool arguments")?;
        calls.push(StoredCall {
            seq: row.seq,
            identity_seq: identity.map(|held| held.seq),
            message: row.message.clone(),
            call,
            tool,
            permission_tool: permission.map(|held| held.tool.clone()),
            arguments,
            execution: identity.map_or(ToolExecution::Local, |identity| identity.execution),
            image_read: local_image_read(identity, permission),
        });
    }
    Ok(calls)
}

fn local_image_read(
    identity: Option<&ToolIdentity>,
    permission: Option<&PermissionCall>,
) -> Option<LocalImageRead> {
    let identity = identity?;
    if identity.execution != ToolExecution::Local
        || !matches!(identity.tool.as_str(), VIEW_IMAGE_TOOL | READ_TOOL)
    {
        return None;
    }
    match permission.map(|held| held.tool.as_str()) {
        Some("read") => Some(LocalImageRead::Permission),
        // Explicit local identities postdate builtin-first routing: a modern
        // local view_image cannot resolve to MCP/plugin code. Legacy v1 calls
        // lack that fact and still need the recorded read permission.
        None if identity.explicit_execution => Some(LocalImageRead::ExplicitLocalIdentity),
        _ => None,
    }
}

pub fn stored_outputs_projected<'a>(
    store: impl Into<ToolRead<'a>>,
    session: &SessionId,
    artifacts: &FilesystemArtifactStore,
    host: &dyn ToolOutputFormatHost,
    from: Option<EventSeq>,
    until: Option<EventSeq>,
    calls: &[StoredCall],
) -> Result<Vec<StoredOutput>, ToolRowsError> {
    ToolWindow::read(
        store.into(),
        session,
        artifacts,
        host,
        BoundedWindow {
            from,
            until,
            max_rows: MAX_CONTINUATION_ROWS,
        },
    )?
    .projected(calls)
}

pub fn stored_outputs_for<'a>(
    store: impl Into<ToolRead<'a>>,
    session: &SessionId,
    artifacts: &FilesystemArtifactStore,
    host: &dyn ToolOutputFormatHost,
    window: BoundedWindow,
    target: Option<&ToolCallId>,
    budget: Option<(&mut usize, &[StoredCall])>,
) -> Result<Vec<StoredOutput>, WindowError> {
    ToolWindow::read(store.into(), session, artifacts, host, window)
        .map_err(ToolRowsError::from)?
        .outputs(target, budget)
}

pub fn durable_tool_rows(
    store: &EventStore,
    session: &SessionId,
    artifacts: &FilesystemArtifactStore,
    host: &dyn ToolOutputFormatHost,
    from: Option<EventSeq>,
    until: Option<EventSeq>,
) -> Result<DurableToolHistory, ToolRowsError> {
    let reader = ToolWindow::read(
        store.into(),
        session,
        artifacts,
        host,
        BoundedWindow {
            from,
            until,
            max_rows: MAX_CONTINUATION_ROWS,
        },
    )?;
    let source = reader.shared();
    let permissions = permission_calls(source, session, host, from, until)?;
    let mut with_asks = source;
    with_asks.permissions = Some(&permissions);
    let calls = stored_calls(with_asks, session, artifacts, host, from, until)?;
    let outputs = stored_outputs_projected(source, session, artifacts, host, from, until, &calls)?;
    let projections = tool_projections(source, session, (from, until), MAX_CONTINUATION_ROWS)?;
    validate_projections(&calls, &projections)?;
    Ok(DurableToolHistory {
        permissions,
        calls,
        outputs,
        projections,
    })
}

fn validate_projections(
    calls: &[StoredCall],
    projections: &HashMap<ToolCallId, StoredToolProjection>,
) -> Result<(), ToolRowsError> {
    if projections.is_empty() {
        return Ok(());
    }
    let calls_by_id: HashMap<&ToolCallId, &StoredCall> =
        calls.iter().map(|call| (&call.call, call)).collect();
    for (call_id, projection) in projections {
        let Some(call) = calls_by_id.get(call_id).copied() else {
            return Err(ToolRowsError::ProjectionMismatch);
        };
        let identity_precedes = call
            .identity_seq
            .is_some_and(|identity_seq| projection.seq > identity_seq);
        if projection.message != call.message
            || call.tool.as_ref() != Some(&projection.canonical)
            || !identity_precedes
            || projection.seq >= call.seq
        {
            return Err(ToolRowsError::ProjectionMismatch);
        }
    }
    Ok(())
}
