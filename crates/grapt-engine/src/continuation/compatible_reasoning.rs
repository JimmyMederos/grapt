//! Replay committed reasoning only for the selected endpoint's declared contract.

use grapt_provider::{CodexInputItem, CompactionTarget, CompatibleReasoningReplay};
use grapt_session::history::{AssistantMessage, CapturedContentItem};
use grapt_store::artifact::FilesystemArtifactStore;

use super::artifact_reads;
use super::context_error::{push_context, ContextError};
use super::rows::ContextBytes;

pub(super) fn compatible_reasoning_item(
    (policy, selected_target): (CompatibleReasoningReplay, Option<&CompactionTarget>),
    artifacts: &FilesystemArtifactStore,
    message: &AssistantMessage,
    held: &CapturedContentItem,
    ceiling: u64,
    rows: &mut Vec<(u64, CodexInputItem)>,
    bytes: &mut ContextBytes,
) -> Result<bool, ContextError> {
    if !matches!(held.item.kind(), grapt_types::ContentKind::Reasoning) {
        return Ok(false);
    }
    if policy != CompatibleReasoningReplay::ReasoningContent {
        return Ok(true);
    }
    let Some(target) = selected_target else {
        return Err("compatible reasoning has no selected target".into());
    };
    let selection = message
        .selection
        .as_ref()
        .ok_or("compatible reasoning has no durable selection")?;
    if selection.provider() != target.model().provider()
        || selection.model() != target.model().model()
    {
        return Ok(true);
    }
    let position = held
        .committed
        .as_ref()
        .ok_or("compatible reasoning has no durable position")?;
    if position.seq < ceiling {
        let text = artifact_reads::read_text(
            artifacts,
            held.item.payload(),
            held.disposition,
            "compatible reasoning",
        )?;
        push_context(
            rows,
            bytes,
            position.seq,
            CodexInputItem::CompatibleReasoning(text),
        )?;
    }
    Ok(true)
}
