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

use super::*;
use std::fmt;

/// The bound a request context exceeded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::dogfood) enum Bound {
    /// The assembled conversation itself, in bytes or items.
    Conversation,
    /// Rows plus response-group boundaries, before efforts are counted.
    ResponseGroups,
    /// The retained summary and facts added to the history after the cut.
    SummaryAndRetained,
    /// Captured agent mail, by rows or by its shared source-byte budget.
    CapturedMail,
}

/// The unit a [`Capacity`] counts in. Bytes and items are never mixed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::dogfood) enum Unit {
    Bytes,
    Items,
}

/// A refusal compaction can answer: `observed` exceeded `limit`, both in `unit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::dogfood) struct Capacity {
    pub bound: Bound,
    pub unit: Unit,
    pub observed: u64,
    pub limit: u64,
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum ContextError {
    #[error("{0}")]
    Capacity(Capacity),
    #[error("{0}")]
    Failed(String),
    #[error("{0}")]
    RetainedUnreadable(#[from] retained::RetainedError),
    #[error("{0}")]
    UnreadableInput(#[from] grapt_session::inbox::InboxError),
    #[error("{0}")]
    UserImageUnreadable(#[from] user_input::UserInputError),
    #[error("{0}")]
    StructuralReadFailed(#[from] structural::StructuralReadError),
    #[error("{0}")]
    ToolHistoryUnreadable(#[from] history_tool::ToolHistoryError),
    #[error("{0}")]
    MalformedAssistantHistory(#[from] grapt_session::HistoryError),
    #[error("{0}")]
    MailUnreadable(#[from] mail::MailReplayError),
    #[error("{0}")]
    CapturedMailUnreadable(#[from] grapt_session::inbox::operation_mail::OperationMailError),
    #[error("{0}")]
    RecoveryAdvisoryUnreadable(#[from] output_recovery::OutputRecoveryError),
    #[error("{0}")]
    RetainedUsersUnreadable(#[from] retained_users::RetainedUsersError),
    #[error("{0}")]
    RecoveryReferenceUnreadable(#[from] recovery_reference::RecoveryReferenceError),
    #[error("{0}")]
    ArtifactUnreadable(#[from] crate::dogfood::continuation::artifact_reads::ArtifactReadError),
    #[error("{0}")]
    ReplayInvalid(#[from] grapt_provider::ReplayError),
    #[error("{0}")]
    OutputTextTooLarge(#[from] grapt_provider::CodexToolTextTooLarge),
    #[error("{0}")]
    ShellPreviewFailed(#[from] shell_preview::ShellPreviewError),
    #[error("{0}")]
    UnknownEffectsUnreadable(#[from] unknown_effects::UnknownEffectsError),
    #[error("{0}")]
    ForkOriginUnreadable(#[from] grapt_session::SessionStoreError),
    #[error("{0}")]
    SubagentContextUnreadable(#[from] grapt_session::subagent::service::SubagentError),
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
    #[error("current input delivery is unreadable: {0}")]
    CurrentInputDeliveryUnreadable(#[source] rusqlite::Error),
    #[error("local execution has a negative sequence")]
    NegativeExecutionSequence(#[source] std::num::TryFromIntError),
}

const CONVERSATION: &str = "conversation exceeds bounded request context; compaction required";
const RESPONSE_GROUPS: &str = "response groups exceed the request item bound";
const SUMMARY_AND_RETAINED: &str = "summary and retained history exceed the request bound";

impl ContextError {
    pub(in crate::dogfood) fn capacity(
        bound: Bound,
        unit: Unit,
        observed: usize,
        limit: usize,
    ) -> Self {
        let wide = |value: usize| u64::try_from(value).unwrap_or(u64::MAX);
        Self::Capacity(Capacity {
            bound,
            unit,
            observed: wide(observed),
            limit: wide(limit),
        })
    }

    /// `observed` bytes past the request's byte bound.
    pub(in crate::dogfood) fn over_bytes(bound: Bound, observed: usize) -> Self {
        Self::capacity(bound, Unit::Bytes, observed, super::MAX_CONTEXT_BYTES)
    }

    /// `observed` items past the request's item bound.
    pub(in crate::dogfood) fn over_items(bound: Bound, observed: usize) -> Self {
        Self::capacity(bound, Unit::Items, observed, super::MAX_CONTEXT_ITEMS)
    }

    /// The compaction this refusal asks for; `None` for every other failure.
    pub(in crate::dogfood) fn compaction_trigger(&self) -> Option<grapt_types::CompactionTrigger> {
        self.capacity_bound()
            .map(|_| grapt_types::CompactionTrigger::StructuralBound)
    }

    pub(in crate::dogfood) fn capacity_bound(&self) -> Option<Capacity> {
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
            | Self::ShellPreviewFailed(_)
            | Self::UnknownEffectsUnreadable(_)
            | Self::ForkOriginUnreadable(_)
            | Self::SubagentContextUnreadable(_)
            | Self::Sqlite(_)
            | Self::GatewayFailed(_)
            | Self::UserHistoryUnreadable(_)
            | Self::AssistantHistoryUnreadable(_)
            | Self::ToolInputAssociationUnreadable(_)
            | Self::CurrentInputDeliveryUnreadable(_)
            | Self::NegativeExecutionSequence(_) => None,
        }
    }
}

/// The retained summary, its facts and the history after the cut, within both
/// bounds: a summary-plus-retained overflow in the unit it exceeds.
pub(super) fn retained_fit(
    bytes: usize,
    items: usize,
    prefix: &[super::CodexInputItem],
    summary: Option<&str>,
    provider: &[super::CodexInputItem],
    original_users: bool,
) -> Result<(), ContextError> {
    let summary_bytes = summary.map_or_else(
        || {
            provider
                .iter()
                .map(super::context_item_bytes)
                .sum::<usize>()
        },
        |summary| super::retained_users::labelled_summary(summary, original_users).len(),
    );
    let retained_bytes = bytes
        .saturating_add(summary_bytes)
        .saturating_add(prefix.iter().map(super::context_item_bytes).sum::<usize>());
    if retained_bytes > super::MAX_CONTEXT_BYTES {
        return Err(ContextError::over_bytes(
            Bound::SummaryAndRetained,
            retained_bytes,
        ));
    }
    if super::exceeds_item_bound(items, prefix.len(), summary, provider) {
        let retained = retained_items(items, prefix.len(), summary, provider);
        return Err(ContextError::over_items(
            Bound::SummaryAndRetained,
            retained,
        ));
    }
    Ok(())
}

/// Retained rows plus the facts item and the summary's own items (one for a
/// text summary, each committed item for a provider compaction).
pub(super) fn retained_items(
    rows: usize,
    prefix_items: usize,
    summary: Option<&str>,
    provider: &[super::CodexInputItem],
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

impl From<ContextError> for String {
    fn from(error: ContextError) -> Self {
        error.to_string()
    }
}

#[cfg(test)]
#[path = "context_error_tests.rs"]
mod tests;
