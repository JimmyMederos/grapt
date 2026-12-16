//! Final attachments derive from committed child receipts, never guest IDs.

use grapt_store::artifact::{ArtifactStore, FilesystemArtifactStore, ReadBudget};
use grapt_store::event::session_tool_terminal::StoredTerminal;
use grapt_store::session_event_queries::{scoped_rows, scoped_terminals, Scope, ScopedTerminal};
use grapt_store::write::EventStore;
use grapt_types::{
    ArtifactDigest, ArtifactId, ArtifactRef, SessionId, ToolCallId, ToolTerminalOutcome,
};

use super::artifact_reads::{fetch_bytes, ArtifactReadError};
use super::rows::MAX_CONTINUATION_ROWS;

pub struct FinalFile {
    pub reference: ArtifactRef,
    pub mime: String,
}

impl std::fmt::Debug for FinalFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FinalFile(<redacted>)")
    }
}

pub fn collect(
    store: &EventStore,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    parent: &ToolCallId,
    mut report_diagnostic: impl FnMut(String),
) -> Result<Vec<FinalFile>, AttachmentError> {
    let mut children = Vec::new();
    for (_, data) in scoped_rows(
        store,
        session,
        "session.tool.nested.started.1",
        None,
        None,
        Scope::Call(Some(parent), "$.parent"),
        MAX_CONTINUATION_ROWS,
    )? {
        let value = serde_json::from_str(&data).map_err(AttachmentError::InvalidAdmissionJson)?;
        let fact = grapt_store::event::session_tool_nested::decode(&value)
            .map_err(AttachmentError::CorruptAdmission)?;
        if fact.parent() == parent {
            let key = (fact.attempt().clone(), fact.call().clone());
            if children.contains(&key) || children.len() >= 64 {
                return Err(AttachmentError::AdmissionBoundOrDuplicate);
            }
            children.push(key);
        }
    }
    if children.is_empty() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    let mut settled = std::collections::BTreeSet::new();
    let mut bytes = 0u64;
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
        let Some(ordinal) = children
            .iter()
            .position(|key| key == &(fact.attempt().clone(), fact.call().clone()))
        else {
            continue;
        };
        if !settled.insert(ordinal) {
            return Err(AttachmentError::DuplicateTerminal);
        }
        let ToolTerminalOutcome::Completed {
            output: Some(output),
        } = fact.outcome()
        else {
            continue;
        };
        let label = "nested machine output";
        let raw = match fetch_bytes(artifacts, output.reference(), output.disposition(), label)? {
            Ok(raw) => raw,
            // An output the store cannot produce costs only its own files.
            Err(error) => {
                report_diagnostic(format!(
                    "{label} of {} is unreadable; its files are omitted: {error}",
                    fact.call()
                ));
                continue;
            }
        };
        for file in listed_files(&raw, fact.call(), &mut report_diagnostic) {
            bytes = bytes.saturating_add(file.reference.length());
            if files.len() >= 32 || bytes > 512 * 1024 {
                return Err(AttachmentError::AggregationBound);
            }
            let metadata = artifacts
                .stat(file.reference.id())
                .map_err(AttachmentError::FailedStat)?;
            if metadata.digest() != file.reference.digest()
                || metadata.length() != file.reference.length()
                || !metadata.disposition().is_complete()
                || !metadata.sensitivity().is_secret_bearing()
            {
                return Err(AttachmentError::ProvenanceMismatch);
            }
            files.push((ordinal, file));
        }
    }
    files.sort_by_key(|(ordinal, _)| *ordinal);
    Ok(files.into_iter().map(|(_, file)| file).collect())
}

/// The files one nested machine output lists. A malformed output, like an
/// unreadable one, costs only its own files, and a malformed entry only itself.
fn listed_files(
    raw: &[u8],
    call: &ToolCallId,
    report_diagnostic: &mut impl FnMut(String),
) -> Vec<FinalFile> {
    let label = "nested machine output";
    let value = serde_json::from_slice::<serde_json::Value>(raw).ok();
    let Some(rows) = value
        .as_ref()
        .and_then(|value| value.get("artifacts"))
        .and_then(serde_json::Value::as_array)
    else {
        report_diagnostic(format!(
            "{label} of {call} is malformed; its files are omitted"
        ));
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| {
            decode(row)
                .map_err(|error| {
                    report_diagnostic(format!(
                        "{label} of {call} lists a malformed file, which is omitted: {error}"
                    ));
                })
                .ok()
        })
        .collect()
}

pub fn content(
    file: &FinalFile,
    store: &FilesystemArtifactStore,
) -> Result<String, AttachmentError> {
    let budget = ReadBudget::new(64 * 1024).ok_or(AttachmentError::InvalidReadBudget)?;
    let mut bytes = Vec::new();
    let mut offset = 0;
    loop {
        let page = store
            .fetch(&file.reference, offset, budget)
            .map_err(AttachmentError::FailedFetch)?;
        if bytes.len().saturating_add(page.bytes().len()) > 64 * 1024 {
            return Err(AttachmentError::ReadBound);
        }
        bytes.extend_from_slice(page.bytes());
        match page.next_offset() {
            Some(next) if next > offset => offset = next,
            None => break,
            _ => return Err(AttachmentError::StalledRead),
        }
    }
    if bytes.len() as u64 != file.reference.length() {
        return Err(AttachmentError::LengthMismatch);
    }
    let uri = format!(
        "data:{};base64,{}",
        file.mime,
        super::rows::base64_standard(&bytes)
    );
    let uri = serde_json::to_string(&uri).map_err(AttachmentError::FailedUriEncoding)?;
    let mime = serde_json::to_string(&file.mime).map_err(AttachmentError::FailedMimeEncoding)?;
    let name = serde_json::to_string(file.reference.id().as_str())
        .map_err(AttachmentError::FailedNameEncoding)?;
    Ok(format!(
        "{{\"type\":\"file\",\"uri\":{uri},\"mime\":{mime},\"name\":{name}}}"
    ))
}

fn decode(value: &serde_json::Value) -> Result<FinalFile, AttachmentError> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Wire {
        id: String,
        digest: String,
        length: u64,
        #[serde(rename = "mimeType")]
        mime: String,
        sensitivity: String,
    }
    let wire: Wire =
        serde_json::from_value(value.clone()).map_err(AttachmentError::CorruptReference)?;
    if wire.id.len() > 256
        || wire.digest.len() > 128
        || wire.sensitivity != "secret-bearing"
        || wire.length > 64 * 1024
        || wire.mime.is_empty()
        || wire.mime.len() > 256
    {
        return Err(AttachmentError::ReferenceBoundOrSensitivity);
    }
    Ok(FinalFile {
        reference: ArtifactRef::new(
            ArtifactId::new(wire.id).ok_or(AttachmentError::InvalidId)?,
            wire.length,
            ArtifactDigest::new(wire.digest).ok_or(AttachmentError::InvalidDigest)?,
        ),
        mime: wire.mime,
    })
}

#[derive(Debug, thiserror::Error)]
pub enum AttachmentError {
    #[error("{0}")]
    QueryFailed(#[from] grapt_store::session_event_queries::SessionQueryError),
    #[error("{0}")]
    UnreadableOutput(#[from] ArtifactReadError),
    #[error("nested admission is not JSON")]
    InvalidAdmissionJson(#[source] serde_json::Error),
    #[error("nested admission corrupt")]
    CorruptAdmission(#[source] grapt_store::event::session_tool_terminal::PayloadError),
    #[error("attachment metadata unreadable")]
    FailedStat(#[source] grapt_store::artifact::StatError),
    #[error("attachment bytes unreadable")]
    FailedFetch(#[source] grapt_store::artifact::FetchError),
    #[error("attachment URI encoding")]
    FailedUriEncoding(#[source] serde_json::Error),
    #[error("attachment MIME encoding")]
    FailedMimeEncoding(#[source] serde_json::Error),
    #[error("attachment name encoding")]
    FailedNameEncoding(#[source] serde_json::Error),
    #[error("attachment reference corrupt")]
    CorruptReference(#[source] serde_json::Error),
    #[error("nested attachment admission bound or duplicate")]
    AdmissionBoundOrDuplicate,
    #[error("nested attachment terminal duplicated")]
    DuplicateTerminal,
    #[error("final attachment aggregation bound exceeded")]
    AggregationBound,
    #[error("attachment provenance disagrees")]
    ProvenanceMismatch,
    #[error("attachment read bound")]
    InvalidReadBudget,
    #[error("attachment read bound exceeded")]
    ReadBound,
    #[error("attachment read failed to advance")]
    StalledRead,
    #[error("attachment length disagrees")]
    LengthMismatch,
    #[error("attachment id invalid")]
    InvalidId,
    #[error("attachment digest invalid")]
    InvalidDigest,
    #[error("attachment reference exceeds bounds or loses sensitivity")]
    ReferenceBoundOrSensitivity,
}

#[cfg(any(test, feature = "testkit"))]
impl From<AttachmentError> for String {
    fn from(error: AttachmentError) -> Self {
        error.to_string()
    }
}
