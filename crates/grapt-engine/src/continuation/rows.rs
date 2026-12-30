//! The durable tool rows one continuation request reads back, and the
//! structural bounds that read admits. The bounds are a safety net behind
//! token admission: a context past them is refused, never silently
//! shortened.

use grapt_provider::{CodexInputItem, CodexToolText, ToolName};
use grapt_types::{EventSeq, MessageId, ToolCallId, ToolExecution};

use super::artifact_reads;

/// The most tool-call rows one bounded history read returns.
pub const MAX_CONTINUATION_ROWS: usize = grapt_session::MAX_TOOL_CALL_PAGE_ROWS;
/// The most request items one continuation context carries.
pub const MAX_CONTEXT_ITEMS: usize = 4 * MAX_CONTINUATION_ROWS;
/// The most item text bytes one continuation context carries.
pub const MAX_CONTEXT_BYTES: usize = 4 * 1024 * 1024;
/// The most base64 image payload bytes one continuation context carries.
pub const MAX_CONTEXT_IMAGE_BYTES: usize = 16 * 1024 * 1024;
/// The most images one continuation context carries, matching provider validation.
pub const MAX_REQUEST_IMAGES: usize = grapt_provider::MAX_REQUEST_IMAGES;
/// The most Responses reasoning one request carries back. Items are kept
/// oldest first, so a request's reasoning prefix never changes; past the
/// bound a newer item is not replayed, which [`ReasoningOmission`] reports.
/// It bounds bytes, not tokens, and never asks for a compaction: encrypted
/// reasoning costs few tokens for its size, so the token budget does that.
pub const MAX_REASONING_REPLAY_BYTES: usize = 2 * 1024 * 1024;

/// The newest reasoning a request left out past
/// [`MAX_REASONING_REPLAY_BYTES`]: how many items and their bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReasoningOmission {
    pub items: usize,
    pub bytes: usize,
}

impl ReasoningOmission {
    pub(in crate::continuation) fn add(omitted: &mut Option<Self>, bytes: usize) {
        let held = omitted.get_or_insert(Self { items: 0, bytes: 0 });
        held.items = held.items.saturating_add(1);
        held.bytes = held.bytes.saturating_add(bytes);
    }

    /// What the preserved prefix and the history after it left out together.
    pub(in crate::continuation) fn beside(self, other: Option<Self>) -> Self {
        let other = other.unwrap_or(Self { items: 0, bytes: 0 });
        Self {
            items: self.items.saturating_add(other.items),
            bytes: self.bytes.saturating_add(other.bytes),
        }
    }
}

impl std::fmt::Display for ReasoningOmission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (items, bytes) = (self.items, self.bytes);
        write!(
            f,
            "{items} items/{bytes} bytes past {MAX_REASONING_REPLAY_BYTES}"
        )
    }
}
/// The oracle TOOL_OUTPUT_MAX_CHARS, counted in UTF-16 units.
pub const TOOL_OUTPUT_MAX_UNITS: usize = 2_000;
/// The worst UTF-8 length of a unit-truncated tool result: the 2_000 cut
/// units at at most three bytes apiece, the lone high surrogate the cut
/// may leave at four, and the 12-unit marker.
pub const MAX_TRUNCATED_RESULT_BYTES: usize = 1_999 * 3 + 4 + 12;
/// The recent projection's own read budget (SC-COMPACT-02).
pub const MAX_RECENT_MATERIALIZATION_BYTES: usize = 2 * MAX_CONTEXT_BYTES;

pub const TOOL_CALL_LABEL: &str = "[Assistant tool call]: ";
pub const TOOL_RESULT_LABEL: &str = "[Tool result]: ";
pub const TOOL_ERROR_LABEL: &str = "[Tool error]: ";

/// One recorded permission ask associated with a tool call.
#[derive(Debug, Clone)]
pub struct PermissionCall {
    pub input: MessageId,
    pub call: ToolCallId,
    pub tool: ToolName,
}

/// One durable ToolLens projection fact (`session.tool.call.projected.1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredToolProjection {
    pub seq: u64,
    pub message: MessageId,
    pub call: ToolCallId,
    pub lens: grapt_types::tool_lens::LensPin,
    pub wire_tool: ToolName,
    pub canonical: ToolName,
}

/// Permissions, calls, projections, and model-visible outputs for one durable window.
#[derive(Debug)]
pub struct DurableToolHistory {
    pub permissions: Vec<PermissionCall>,
    pub calls: Vec<StoredCall>,
    pub outputs: Vec<StoredOutput>,
    pub projections: std::collections::HashMap<ToolCallId, StoredToolProjection>,
}

/// One recorded tool call, with the identities its durable rows bind.
#[derive(Debug)]
pub struct StoredCall {
    pub seq: u64,
    pub identity_seq: Option<u64>,
    pub message: MessageId,
    pub call: ToolCallId,
    pub tool: Option<ToolName>,
    pub permission_tool: Option<ToolName>,
    pub arguments: CodexToolText,
    pub execution: ToolExecution,
    pub image_read: Option<LocalImageRead>,
}

impl crate::response_order::CallPositions for &[StoredCall] {
    fn sequence(&self, call: &ToolCallId) -> Option<EventSeq> {
        self.iter()
            .find(|held| held.call == *call)
            .map(|held| EventSeq::new(held.seq))
    }

    fn lookup(&self) -> impl Fn(&ToolCallId) -> Option<EventSeq> {
        let mut positions = std::collections::HashMap::with_capacity(self.len());
        for held in *self {
            positions
                .entry(&held.call)
                .or_insert(EventSeq::new(held.seq));
        }
        move |call| positions.get(call).copied()
    }
}

/// Read provenance for public image causes, derived from durable identities.
#[derive(Debug, Clone, Copy)]
pub enum LocalImageRead {
    Permission,
    ExplicitLocalIdentity,
}

/// One durable tool terminal: the model-visible output and its error.
#[derive(Debug)]
pub struct StoredOutput {
    pub seq: u64,
    pub call: ToolCallId,
    pub output: CodexToolText,
    pub error: Option<String>,
    pub failure_reason: Option<grapt_types::ToolFailureReason>,
}

/// The explicit bounds one bounded history read admits: the sequence range
/// and the row ceiling of that read.
#[derive(Debug, Clone, Copy)]
pub struct BoundedWindow {
    pub from: Option<EventSeq>,
    pub until: Option<EventSeq>,
    pub max_rows: usize,
}

/// Why a recent window could not be read. Only a capacity refusal, built
/// where a bound is hit, lets a later start be tried: every other refusal
/// is evidence. Either way the text is the producer's own message.
#[derive(Debug, thiserror::Error)]
pub enum WindowError {
    #[error("{0}")]
    Capacity(&'static str),
    #[error("{0}")]
    CapturedMail(#[from] grapt_session::inbox::operation_mail::PresentedRowsError),
    #[error("{prefix}: {source}")]
    History {
        prefix: &'static str,
        #[source]
        source: grapt_session::HistoryReadError,
    },
    #[error("recent assistant history is malformed: {0}")]
    MalformedHistory(#[source] grapt_session::history::HistoryError),
    #[error("{0}")]
    PromotedInputs(#[from] grapt_session::inbox::promoted_read::PromotedReadError),
    #[error("{0}")]
    Artifact(#[from] artifact_reads::ArtifactReadError),
    #[error("{0}")]
    Tool(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("{0}")]
    Invalid(&'static str),
    #[error("recent conversation entries share sequence {0}")]
    DuplicateSequence(u64),
    #[error("tool {0} terminal has no recorded call in the recent window")]
    TerminalWithoutCall(ToolCallId),
    #[error("tool {0} terminal does not follow its call")]
    TerminalBeforeCall(ToolCallId),
    #[error("tool {0} has more than one durable terminal in the recent window")]
    DuplicateTerminal(ToolCallId),
    #[error("tool {0} has no recorded name for the recent projection")]
    MissingToolName(ToolCallId),
    #[error("tool {0} has no recorded call in the recent window")]
    MissingToolCall(ToolCallId),
}

impl From<&'static str> for WindowError {
    fn from(detail: &'static str) -> Self {
        Self::Invalid(detail)
    }
}

impl WindowError {
    pub(crate) fn is_capacity(&self) -> bool {
        use grapt_session::inbox::operation_mail::PresentedRowsError;
        use grapt_session::HistoryReadError;
        match self {
            Self::Capacity(_)
            | Self::CapturedMail(
                PresentedRowsError::Rows { .. } | PresentedRowsError::SourceBytes { .. },
            )
            | Self::History {
                source: HistoryReadError::WindowDataTooLong { .. },
                ..
            } => true,
            Self::CapturedMail(PresentedRowsError::Failed(_))
            | Self::History {
                source:
                    HistoryReadError::Visibility(_)
                    | HistoryReadError::Store { .. }
                    | HistoryReadError::TooLong { .. }
                    | HistoryReadError::ToolCallPageTooLong { .. }
                    | HistoryReadError::WindowTooLong { .. }
                    | HistoryReadError::AttemptUsageTooLong { .. }
                    | HistoryReadError::Corrupt { .. }
                    | HistoryReadError::Fold(_),
                ..
            }
            | Self::MalformedHistory(_)
            | Self::PromotedInputs(_)
            | Self::Artifact(_)
            | Self::Tool(_)
            | Self::Invalid(_)
            | Self::MissingToolCall(_)
            | Self::MissingToolName(_)
            | Self::DuplicateTerminal(_)
            | Self::TerminalBeforeCall(_)
            | Self::TerminalWithoutCall(_)
            | Self::DuplicateSequence(_) => false,
        }
    }
}

/// Charge one serialized unit of the conversation against the budget,
/// refusing before the fetch when the row cannot fit.
pub fn charge_recent(
    budget: &mut usize,
    charge: usize,
    refusal: &'static str,
) -> Result<(), WindowError> {
    if *budget < charge {
        return Err(WindowError::Capacity(refusal));
    }
    *budget -= charge;
    Ok(())
}

/// Projected content byte totals and image count split between text and image payloads.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ContextBytes {
    pub text: usize,
    pub images: usize,
    pub image_count: usize,
}

impl ContextBytes {
    pub fn checked_add(self, other: Self) -> Option<Self> {
        Some(Self {
            text: self.text.checked_add(other.text)?,
            images: self.images.checked_add(other.images)?,
            image_count: self.image_count.checked_add(other.image_count)?,
        })
    }

    pub fn saturating_add(self, other: Self) -> Self {
        Self {
            text: self.text.saturating_add(other.text),
            images: self.images.saturating_add(other.images),
            image_count: self.image_count.saturating_add(other.image_count),
        }
    }

    pub fn saturating_sub(self, other: Self) -> Self {
        Self {
            text: self.text.saturating_sub(other.text),
            images: self.images.saturating_sub(other.images),
            image_count: self.image_count.saturating_sub(other.image_count),
        }
    }

    pub fn total(self) -> usize {
        self.text.saturating_add(self.images)
    }

    pub fn exceeds_bound(self) -> bool {
        self.text > MAX_CONTEXT_BYTES
            || self.images > MAX_CONTEXT_IMAGE_BYTES
            || self.image_count > MAX_REQUEST_IMAGES
    }
}

/// Non-image text byte size of one projected request item.
pub fn context_item_text_bytes(item: &CodexInputItem) -> usize {
    match item {
        CodexInputItem::EffortUpdate(value) => value.as_str().len(),
        CodexInputItem::Message(message) => message.content.len(),
        CodexInputItem::ImageUser { text: output, .. }
        | CodexInputItem::ImageToolOutput { output, .. } => output.as_str().len(),
        CodexInputItem::CompatibleReasoning(text) => text.as_str().len(),
        CodexInputItem::ProviderReplay(replay) => replay.byte_len(),
        CodexInputItem::ToolCall { arguments, .. }
        | CodexInputItem::TextToolCall {
            input: arguments, ..
        } => arguments.as_str().len(),
        CodexInputItem::ToolOutput { output, .. } => output.as_str().len(),
        CodexInputItem::AssistantResponseStart
        | CodexInputItem::UserTurnStart
        | CodexInputItem::CompactionTrigger => 0,
    }
}

/// Base64 image payload byte size of one projected request item.
pub fn context_item_image_bytes(item: &CodexInputItem) -> usize {
    match item {
        CodexInputItem::ImageUser { images, .. }
        | CodexInputItem::ImageToolOutput { images, .. } => images.byte_len(),
        _ => 0,
    }
}

/// Number of images carried by one projected request item.
pub fn context_item_image_count(item: &CodexInputItem) -> usize {
    match item {
        CodexInputItem::ImageUser { images, .. }
        | CodexInputItem::ImageToolOutput { images, .. } => images.items().len(),
        _ => 0,
    }
}

/// Split text byte, image byte, and image count sizes of one projected request item.
pub fn context_item_sizes(item: &CodexInputItem) -> ContextBytes {
    ContextBytes {
        text: context_item_text_bytes(item),
        images: context_item_image_bytes(item),
        image_count: context_item_image_count(item),
    }
}

/// Combined content byte size (text + image) of one projected request item.
pub fn context_item_bytes(item: &CodexInputItem) -> usize {
    context_item_sizes(item).total()
}

/// Whether `rows`, `prefix_items` and the retained summary/provider items
/// exceed [`MAX_CONTEXT_ITEMS`].
pub fn exceeds_item_bound(
    rows: usize,
    prefix_items: usize,
    summary: Option<&str>,
    provider: &[CodexInputItem],
) -> bool {
    let summary_items = if summary.is_some() { 1 } else { provider.len() };
    rows.saturating_add(prefix_items)
        .saturating_add(summary_items)
        > MAX_CONTEXT_ITEMS
}

pub(super) fn base64_standard(bytes: &[u8]) -> String {
    grapt_types::base64::encode_standard(bytes)
}

pub(super) fn base64_url_safe_no_pad(bytes: &[u8]) -> String {
    grapt_types::base64::encode_url_safe_no_pad(bytes)
}

#[cfg(test)]
mod base64_tests {
    use super::*;
    use base64::Engine as _;

    #[test]
    fn base64_encoders_match_reference_crate() {
        for sample in [
            b"".as_slice(),
            b"f",
            b"fo",
            b"foo",
            b"foob",
            b"fooba",
            b"foobar",
            &[
                0x00, 0x10, 0x83, 0x10, 0x51, 0x87, 0x20, 0x92, 0x8b, 0xfb, 0xef, 0xff,
            ],
        ] {
            assert_eq!(
                base64_standard(sample),
                base64::engine::general_purpose::STANDARD.encode(sample)
            );
            assert_eq!(
                base64_url_safe_no_pad(sample),
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sample)
            );
        }
    }
}
