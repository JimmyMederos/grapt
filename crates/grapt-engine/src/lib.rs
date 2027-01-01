//! The model-turn core below the product: what a turn reads back of its own
//! tool history, how request items are ordered, and how usage and cost are
//! accounted from durable facts.
//!
//! - The crate root pages a Session's tool history over a reader the product
//!   binds to one Session ([`Source`]); it owns the page bounds, not storage.
//! - [`response_order`] groups request items by their originating response.
//! - [`cache_accounting`] measures prompt-cache hits from prefix and usage facts.
//! - [`usage_accounting`] prices usage and reports it for operators, read-only.
//!
//! Nothing here serves HTTP, spawns processes, or talks to StateEngine.

#![forbid(unsafe_code)]

pub mod auto_resume;
pub mod cache_accounting;
pub mod cache_attribution;
pub mod call_repair;
pub mod checkpoint;
pub mod context_diagnostics;
pub mod file_undo;
#[cfg(test)]
#[path = "../../../test-support/test_clock.rs"]
mod test_clock;
/// What a continuation request reads back from durable history: captured
/// artifacts, the retained compaction boundary, the public recent value,
/// output-truncation recovery, unknown-effect notices and the durable tool
/// rows those reads share.
pub mod continuation {
    pub mod admission;
    pub mod artifact_reads;
    pub mod compaction_recovery;
    mod compatible_reasoning;
    pub mod context_error;
    pub mod deterministic_fallback;
    pub mod effort;
    pub mod evidence_rehydration;
    pub mod files;
    pub mod history_coordinates;
    pub mod mail;
    pub mod orphaned_effects;
    pub mod output_bounding;
    pub mod output_recovery;
    pub mod prefix_preservation;
    pub mod protected_minimum;
    pub mod recent;
    pub mod recovery_reference;
    pub mod repetition;
    pub mod request_context;
    pub mod retained;
    pub mod retained_facts;
    pub mod retained_users;
    pub mod reused;
    pub mod rows;
    pub mod shell_preview;
    pub mod structural;
    pub mod summarization;
    pub mod summary_owner;
    #[cfg(test)]
    mod tests;
    pub mod tool_history;
    pub mod tool_outputs;
    pub mod tool_policies;
    pub mod unknown_effects;
    pub mod user_input;
    pub mod user_shell;
    pub mod working_set;
}
/// Pure execution-side projections and terminal interrupt truth below wire publication.
pub mod execution {
    pub mod block_events;
    pub mod interrupt_truth;
}
pub mod response_order;
mod tool_json;
pub mod tool_lens;
pub mod usage_accounting;
pub mod wake_custody;
pub mod working_state;

use grapt_types::{ArtifactId, EventSeq, MessageId, ToolCallId};

const LIST_ROWS: usize = 32;
pub const HISTORY_OUTPUT_PAGE_BYTES: usize = 64 * 1024;
const OUTPUT_PAGE_BYTES: usize = HISTORY_OUTPUT_PAGE_BYTES;

#[derive(Debug)]
pub struct CallRow {
    pub seq: EventSeq,
    pub data: String,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Completed,
    Failed,
}

#[derive(Debug)]
pub struct ListMetadata {
    pub name: String,
    pub outcome: Outcome,
    pub output_bytes: u64,
}

/// The application binds this reader to one session and owns tool formatting.
/// Reads must retain their existing durable validation and artifact bounds.
pub trait Source {
    type Error: std::error::Error + 'static;

    fn output(&self, call: &ToolCallId) -> Result<String, Self::Error>;
    /// Resolve a session-owned durable terminal `artifact` to its settled
    /// `ToolCallId` in this session. When `expected_call` is provided, verify
    /// that exact call owns `artifact`. Implementations MUST resolve only
    /// through this session's durable `session.tool.terminal.1` index and
    /// never read an arbitrary `ArtifactId` directly from `ArtifactStore`.
    fn resolve_artifact(
        &self,
        artifact: &ArtifactId,
        expected_call: Option<&ToolCallId>,
    ) -> Result<ToolCallId, Self::Error>;
    /// Read at most `limit` candidate rows, ordered by sequence after `cursor`.
    /// Metadata is projected only for the selected page, never its lookahead row.
    fn calls_after(&self, cursor: EventSeq, limit: usize) -> Result<Vec<CallRow>, Self::Error>;
    fn metadata(
        &self,
        seq: EventSeq,
        message: &MessageId,
        call: &ToolCallId,
    ) -> Result<Option<ListMetadata>, Self::Error>;
}

/// Recover one output page (by `call`, `artifact`, or both), or list one
/// bounded page of settled top-level calls. A listing cursor is deliberately
/// ignored when a call or artifact is requested.
pub fn page<S: Source>(
    source: &S,
    call: Option<&ToolCallId>,
    artifact: Option<&ArtifactId>,
    cursor: Option<u64>,
    offset: Option<u64>,
    limit: Option<usize>,
) -> Result<Vec<u8>, PageError<S::Error>> {
    let resolved_call = match (call, artifact) {
        (expected_call, Some(artifact)) => Some(
            source
                .resolve_artifact(artifact, expected_call)
                .map_err(PageError::SourceFailed)?,
        ),
        (Some(call), None) => Some(call.clone()),
        (None, None) => None,
    };
    if let Some(resolved_call) = resolved_call {
        let page_bytes = match limit {
            Some(value) if (1..=OUTPUT_PAGE_BYTES).contains(&value) => value,
            Some(_) => return Err(PageError::InvalidLimit),
            None => OUTPUT_PAGE_BYTES,
        };
        let output = source
            .output(&resolved_call)
            .map_err(PageError::SourceFailed)?;
        let offset = usize::try_from(offset.unwrap_or(0)).map_err(PageError::OffsetOutOfRange)?;
        if offset > output.len() {
            return Err(PageError::OffsetPastOutput {
                offset,
                total: output.len(),
            });
        }
        if !output.is_char_boundary(offset) {
            return Err(PageError::SplitCharacter);
        }
        let mut end = offset.saturating_add(page_bytes).min(output.len());
        while end > offset && !output.is_char_boundary(end) {
            end = end.checked_sub(1).ok_or(PageError::BoundaryUnderflow)?;
        }
        if end == offset && offset < output.len() {
            let step = output[offset..].chars().next().map_or(0, char::len_utf8);
            end = offset.saturating_add(step).min(output.len());
        }
        let mut payload = serde_json::json!({
            "call": resolved_call.as_str(),
            "content": &output[offset..end],
            "totalBytes": output.len(),
            "offset": offset,
            "nextOffset": (end < output.len()).then_some(end),
        });
        if let (Some(art), Some(obj)) = (artifact, payload.as_object_mut()) {
            obj.insert(
                "artifact".to_owned(),
                serde_json::Value::String(art.as_str().to_owned()),
            );
        }
        return serde_json::to_vec(&payload).map_err(PageError::EncodeFailed);
    }
    if offset.is_some() {
        return Err(PageError::OffsetWithoutCall);
    }
    if limit.is_some() {
        return Err(PageError::LimitWithoutTarget);
    }
    let rows = source
        .calls_after(EventSeq::new(cursor.unwrap_or(0)), LIST_ROWS + 1)
        .map_err(PageError::SourceFailed)?;
    let has_more = rows.len() > LIST_ROWS;
    let mut calls = Vec::with_capacity(rows.len().min(LIST_ROWS));
    let mut next_cursor = None;
    for row in rows.into_iter().take(LIST_ROWS) {
        let value = serde_json::from_str(&row.data).map_err(PageError::InvalidJson)?;
        let fact = grapt_store::event::session_message::decode_appended(&value)
            .map_err(PageError::CorruptCall)?;
        let grapt_types::ContentKind::Tool { call } = fact.item().kind() else {
            return Err(PageError::NonToolContent);
        };
        if let Some(metadata) = source
            .metadata(row.seq, fact.message(), call)
            .map_err(PageError::SourceFailed)?
        {
            calls.push(serde_json::json!({
                "call": call.as_str(),
                "tool": metadata.name,
                "outcome": metadata.outcome,
                "outputBytes": metadata.output_bytes,
            }));
        }
        next_cursor = Some(row.seq.value());
    }
    serde_json::to_vec(&serde_json::json!({
        "calls": calls,
        "nextCursor": has_more.then_some(next_cursor).flatten(),
    }))
    .map_err(PageError::EncodeFailed)
}

#[derive(Debug, thiserror::Error)]
pub enum PageError<E: std::error::Error + 'static> {
    #[error("{0}")]
    SourceFailed(#[source] E),
    #[error("history output offset exceeds this platform")]
    OffsetOutOfRange(#[source] std::num::TryFromIntError),
    #[error("history output offset {offset} exceeds total {total} bytes")]
    OffsetPastOutput { offset: usize, total: usize },
    #[error("history output offset is not a UTF-8 boundary")]
    SplitCharacter,
    #[error("history output boundary underflow")]
    BoundaryUnderflow,
    #[error("history output offset requires a call or artifact identity")]
    OffsetWithoutCall,
    #[error("history output limit requires a call or artifact identity")]
    LimitWithoutTarget,
    #[error("history output limit must be between 1 and {HISTORY_OUTPUT_PAGE_BYTES} bytes")]
    InvalidLimit,
    #[error("history list selected non-tool content")]
    NonToolContent,
    #[error("{0}")]
    EncodeFailed(#[source] serde_json::Error),
    #[error("history call is not JSON: {0}")]
    InvalidJson(#[source] serde_json::Error),
    #[error("history call is corrupt: {0}")]
    CorruptCall(#[source] grapt_store::event::session_message::PayloadError),
}
