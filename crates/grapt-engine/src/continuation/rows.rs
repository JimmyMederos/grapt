//! The durable tool rows one continuation request reads back, and the
//! structural bounds that read admits. The bounds are a safety net behind
//! token admission: a context past them is refused, never silently
//! shortened.

use grapt_provider::{CodexInputItem, CodexToolText, ToolName};
use grapt_types::{EventSeq, MessageId, ToolCallId, ToolExecution};

/// The most tool-call rows one bounded history read returns.
pub const MAX_CONTINUATION_ROWS: usize = grapt_session::MAX_TOOL_CALL_PAGE_ROWS;
/// The most request items one continuation context carries.
pub const MAX_CONTEXT_ITEMS: usize = 4 * MAX_CONTINUATION_ROWS;
/// The most item bytes one continuation context carries.
pub const MAX_CONTEXT_BYTES: usize = 4 * 1024 * 1024;

/// One recorded tool call, with the identities its durable rows bind.
#[derive(Debug)]
pub struct StoredCall {
    pub seq: u64,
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
}

/// The explicit bounds one bounded history read admits: the sequence range
/// and the row ceiling of that read.
#[derive(Debug, Clone, Copy)]
pub struct BoundedWindow {
    pub from: Option<EventSeq>,
    pub until: Option<EventSeq>,
    pub max_rows: usize,
}

/// Content byte size of one projected request item, as bounded by the
/// continuation context limit.
pub fn context_item_bytes(item: &CodexInputItem) -> usize {
    match item {
        CodexInputItem::EffortUpdate(value) => value.as_str().len(),
        CodexInputItem::Message(message) => message.content.len(),
        CodexInputItem::ImageUser {
            text: output,
            images,
        }
        | CodexInputItem::ImageToolOutput { output, images, .. } => {
            output.as_str().len().saturating_add(images.byte_len())
        }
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
