//! Why a request context could not be assembled (SC-REL-07a).
//!
//! Only a capacity refusal is something compaction can answer, so the plan
//! decides compaction from this type and never from an error's text. Each
//! producer names the bound it hit, in that bound's own unit, with what it
//! observed. Any other failure (unreadable history, corruption, a broken
//! exchange) retains its original error where the owner provides one. Capacity
//! is never inferred from diagnostic text.
//!
//! `Display` keeps every message byte-identical to the strings these
//! producers returned before, so the refusal a user reads is unchanged.

use std::fmt;

use grapt_provider::CodexInputItem;

use super::artifact_reads::ArtifactReadError;
use super::mail::MailReplayError;
use super::output_recovery::OutputRecoveryError;
use super::recovery_reference::RecoveryReferenceError;
use super::retained::RetainedError;
use super::retained_users::{self, RetainedUsersError};
use super::rows::{
    context_item_sizes, exceeds_item_bound, ContextBytes, MAX_CONTEXT_BYTES,
    MAX_CONTEXT_IMAGE_BYTES, MAX_CONTEXT_ITEMS, MAX_REQUEST_IMAGES,
};
use super::structural::StructuralReadError;
use super::tool_history::ToolRowsError;
use super::unknown_effects::UnknownEffectsError;
use super::user_input::UserInputError;

/// The bound a request context exceeded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bound {
    /// The assembled conversation itself, in bytes or items.
    Conversation,
    /// Rows plus response-group boundaries, before efforts are counted.
    ResponseGroups,
    /// The retained summary and facts added to the history after the cut.
    SummaryAndRetained,
    /// Captured agent mail, by rows or by its shared source-byte budget.
    CapturedMail,
}

/// The unit a [`Capacity`] counts in. Bytes, image bytes, images, and items are never mixed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    Bytes,
    ImageBytes,
    Images,
    Items,
}

/// A refusal compaction can answer: `observed` exceeded `limit`, both in `unit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capacity {
    pub bound: Bound,
    pub unit: Unit,
    pub observed: u64,
    pub limit: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum ContextError {
    #[error("{0}")]
    Capacity(Capacity),
    #[error("{0}")]
    Failed(String),
    #[error("{0}")]
    RetainedUnreadable(#[from] RetainedError),
    #[error("{0}")]
    UnreadableInput(#[from] grapt_session::inbox::InboxError),
    #[error("{0}")]
    UserImageUnreadable(#[from] UserInputError),
    #[error("{0}")]
    StructuralReadFailed(#[from] StructuralReadError),
    #[error("{0}")]
    ToolHistoryUnreadable(#[from] ToolRowsError),
    #[error("{0}")]
    MalformedAssistantHistory(#[from] grapt_session::HistoryError),
    #[error("{0}")]
    MailUnreadable(#[from] MailReplayError),
    #[error("{0}")]
    CapturedMailUnreadable(#[from] grapt_session::inbox::operation_mail::OperationMailError),
    #[error("{0}")]
    RecoveryAdvisoryUnreadable(#[from] OutputRecoveryError),
    #[error("{0}")]
    RetainedUsersUnreadable(#[from] RetainedUsersError),
    #[error("{0}")]
    RecoveryReferenceUnreadable(#[from] RecoveryReferenceError),
    #[error("{0}")]
    ArtifactUnreadable(#[from] ArtifactReadError),
    #[error("{0}")]
    ReplayInvalid(#[from] grapt_provider::ReplayError),
    #[error("{0}")]
    OutputTextTooLarge(#[from] grapt_provider::CodexToolTextTooLarge),
    #[error("{0}")]
    UnknownEffectsUnreadable(#[from] UnknownEffectsError),
    #[error("{0}")]
    ForkOriginUnreadable(#[from] grapt_session::SessionStoreError),
    #[error("{0}")]
    SubagentContextUnreadable(#[from] grapt_session::subagent::SubagentError),
    #[error("{0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0}")]
    GatewayFailed(#[from] grapt_store::gateway::GatewayError),
    #[error("conversation user history is unreadable: {0}")]
    UserHistoryUnreadable(#[source] grapt_session::inbox::InboxError),
    #[error("conversation assistant history is unreadable: {0}")]
    AssistantHistoryUnreadable(#[source] grapt_session::HistoryReadError),
    #[error("tool input association is unreadable: {0}")]
    ToolInputAssociationUnreadable(#[source] grapt_session::inbox::InboxError),
    #[error("{0}")]
    ExecutionStartUnreadable(#[from] grapt_store::session_event_queries::SessionQueryError),
    #[error("tool execution input is unreadable: {0}")]
    ExecutionInputUnreadable(#[source] grapt_session::inbox::InboxError),
    #[error("current input delivery is unreadable: {0}")]
    CurrentInputDeliveryUnreadable(#[source] rusqlite::Error),
    #[error("local execution has a negative sequence")]
    NegativeExecutionSequence(#[source] std::num::TryFromIntError),
}

const CONVERSATION: &str = "conversation exceeds bounded request context; compaction required";
const RESPONSE_GROUPS: &str = "response groups exceed the request item bound";
const SUMMARY_AND_RETAINED: &str = "summary and retained history exceed the request bound";

impl ContextError {
    pub(crate) fn capacity(bound: Bound, unit: Unit, observed: usize, limit: usize) -> Self {
        let wide = |value: usize| u64::try_from(value).unwrap_or(u64::MAX);
        Self::Capacity(Capacity {
            bound,
            unit,
            observed: wide(observed),
            limit: wide(limit),
        })
    }

    /// `observed` text bytes past the request's byte bound.
    pub(crate) fn over_bytes(bound: Bound, observed: usize) -> Self {
        Self::capacity(bound, Unit::Bytes, observed, MAX_CONTEXT_BYTES)
    }

    /// `observed` image payload bytes past the request's image byte bound.
    pub(crate) fn over_image_bytes(bound: Bound, observed: usize) -> Self {
        Self::capacity(bound, Unit::ImageBytes, observed, MAX_CONTEXT_IMAGE_BYTES)
    }

    /// `observed` images past the request's image count bound.
    pub(crate) fn over_images(bound: Bound, observed: usize) -> Self {
        Self::capacity(bound, Unit::Images, observed, MAX_REQUEST_IMAGES)
    }

    /// `observed` items past the request's item bound.
    pub(crate) fn over_items(bound: Bound, observed: usize) -> Self {
        Self::capacity(bound, Unit::Items, observed, MAX_CONTEXT_ITEMS)
    }

    /// The compaction this refusal asks for; `None` for every other failure.
    pub fn compaction_trigger(&self) -> Option<grapt_types::CompactionTrigger> {
        self.capacity_bound()
            .map(|_| grapt_types::CompactionTrigger::StructuralBound)
    }

    pub fn capacity_bound(&self) -> Option<Capacity> {
        match self {
            Self::Capacity(capacity) => Some(*capacity),
            Self::Failed(_)
            | Self::RetainedUnreadable(_)
            | Self::UnreadableInput(_)
            | Self::UserImageUnreadable(_)
            | Self::StructuralReadFailed(_)
            | Self::ToolHistoryUnreadable(_)
            | Self::MalformedAssistantHistory(_)
            | Self::MailUnreadable(_)
            | Self::CapturedMailUnreadable(_)
            | Self::RecoveryAdvisoryUnreadable(_)
            | Self::RetainedUsersUnreadable(_)
            | Self::RecoveryReferenceUnreadable(_)
            | Self::ArtifactUnreadable(_)
            | Self::ReplayInvalid(_)
            | Self::OutputTextTooLarge(_)
            | Self::UnknownEffectsUnreadable(_)
            | Self::ForkOriginUnreadable(_)
            | Self::SubagentContextUnreadable(_)
            | Self::Sqlite(_)
            | Self::GatewayFailed(_)
            | Self::UserHistoryUnreadable(_)
            | Self::AssistantHistoryUnreadable(_)
            | Self::ToolInputAssociationUnreadable(_)
            | Self::ExecutionStartUnreadable(_)
            | Self::ExecutionInputUnreadable(_)
            | Self::CurrentInputDeliveryUnreadable(_)
            | Self::NegativeExecutionSequence(_) => None,
        }
    }
}

pub(crate) fn push_context(
    rows: &mut Vec<(u64, CodexInputItem)>,
    bytes: &mut ContextBytes,
    seq: u64,
    item: CodexInputItem,
) -> Result<(), ContextError> {
    let length = context_item_sizes(&item);
    let next = bytes
        .checked_add(length)
        .ok_or("conversation byte count overflowed")?;
    if next.text > MAX_CONTEXT_BYTES {
        return Err(ContextError::over_bytes(Bound::Conversation, next.text));
    }
    if next.images > MAX_CONTEXT_IMAGE_BYTES {
        return Err(ContextError::over_image_bytes(
            Bound::Conversation,
            next.images,
        ));
    }
    if next.image_count > MAX_REQUEST_IMAGES {
        return Err(ContextError::over_images(
            Bound::Conversation,
            next.image_count,
        ));
    }
    if rows.len() >= MAX_CONTEXT_ITEMS {
        return Err(ContextError::over_items(
            Bound::Conversation,
            rows.len().saturating_add(1),
        ));
    }
    *bytes = next;
    rows.push((seq, item));
    Ok(())
}

/// The retained summary, its facts and the history after the cut, within all
/// bounds: a summary-plus-retained overflow in the unit it exceeds.
fn retained_fit_inner(
    bytes: ContextBytes,
    items: usize,
    prefix: &[CodexInputItem],
    summary: Option<&str>,
    provider: &[CodexInputItem],
    original_users: bool,
) -> Result<(), ContextError> {
    let summary_sizes = summary.map_or_else(
        || {
            provider
                .iter()
                .map(context_item_sizes)
                .fold(ContextBytes::default(), ContextBytes::saturating_add)
        },
        |summary| ContextBytes {
            text: retained_users::labelled_summary(summary, original_users).len(),
            images: 0,
            image_count: 0,
        },
    );
    let prefix_sizes = prefix
        .iter()
        .map(context_item_sizes)
        .fold(ContextBytes::default(), ContextBytes::saturating_add);
    let retained_sizes = bytes
        .saturating_add(summary_sizes)
        .saturating_add(prefix_sizes);
    if retained_sizes.text > MAX_CONTEXT_BYTES {
        return Err(ContextError::over_bytes(
            Bound::SummaryAndRetained,
            retained_sizes.text,
        ));
    }
    if retained_sizes.images > MAX_CONTEXT_IMAGE_BYTES {
        return Err(ContextError::over_image_bytes(
            Bound::SummaryAndRetained,
            retained_sizes.images,
        ));
    }
    if retained_sizes.image_count > MAX_REQUEST_IMAGES {
        return Err(ContextError::over_images(
            Bound::SummaryAndRetained,
            retained_sizes.image_count,
        ));
    }
    if exceeds_item_bound(items, prefix.len(), summary, provider) {
        let retained = retained_items(items, prefix.len(), summary, provider);
        return Err(ContextError::over_items(
            Bound::SummaryAndRetained,
            retained,
        ));
    }
    Ok(())
}

#[cfg(feature = "testkit")]
pub fn retained_fit(
    bytes: ContextBytes,
    items: usize,
    prefix: &[CodexInputItem],
    summary: Option<&str>,
    provider: &[CodexInputItem],
    original_users: bool,
) -> Result<(), ContextError> {
    retained_fit_inner(bytes, items, prefix, summary, provider, original_users)
}

#[cfg(not(feature = "testkit"))]
pub(crate) fn retained_fit(
    bytes: ContextBytes,
    items: usize,
    prefix: &[CodexInputItem],
    summary: Option<&str>,
    provider: &[CodexInputItem],
    original_users: bool,
) -> Result<(), ContextError> {
    retained_fit_inner(bytes, items, prefix, summary, provider, original_users)
}

/// Retained rows plus the facts item and the summary's own items (one for a
/// text summary, each committed item for a provider compaction).
pub(crate) fn retained_items(
    rows: usize,
    prefix_items: usize,
    summary: Option<&str>,
    provider: &[CodexInputItem],
) -> usize {
    let summary_items = if summary.is_some() { 1 } else { provider.len() };
    rows.saturating_add(prefix_items)
        .saturating_add(summary_items)
}

impl fmt::Display for Capacity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self.bound {
            Bound::Conversation | Bound::CapturedMail => CONVERSATION,
            Bound::ResponseGroups => RESPONSE_GROUPS,
            Bound::SummaryAndRetained => SUMMARY_AND_RETAINED,
        })
    }
}

impl From<String> for ContextError {
    fn from(detail: String) -> Self {
        Self::Failed(detail)
    }
}

impl From<&str> for ContextError {
    fn from(detail: &str) -> Self {
        Self::Failed(detail.to_owned())
    }
}

impl From<grapt_session::inbox::operation_mail::PresentedRowsError> for ContextError {
    fn from(error: grapt_session::inbox::operation_mail::PresentedRowsError) -> Self {
        use grapt_session::inbox::operation_mail::PresentedRowsError;
        match error {
            PresentedRowsError::Rows { limit } => Self::capacity(
                Bound::CapturedMail,
                Unit::Items,
                limit.saturating_add(1),
                limit,
            ),
            // The next source body needs `charge` and the shared budget has
            // only `remaining` left.
            PresentedRowsError::SourceBytes { charge, remaining } => {
                Self::capacity(Bound::CapturedMail, Unit::Bytes, charge, remaining)
            }
            PresentedRowsError::Failed(error) => Self::CapturedMailUnreadable(error),
        }
    }
}

#[cfg(any(test, feature = "testkit"))]
impl From<ContextError> for String {
    fn from(error: ContextError) -> Self {
        error.to_string()
    }
}

#[cfg(test)]
mod tests;
