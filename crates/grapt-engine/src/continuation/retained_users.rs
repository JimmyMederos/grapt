//! Whole historical user messages before the summary, selected newest first.
//!
//! Copyright 2025 OpenAI, Apache-2.0.
//! A message that cannot fit is omitted whole, never cut.

use grapt_provider::{CodexInputItem, InputMessage, MessageRole};
use grapt_session::inbox::{ExposedStore, Inbox};
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_types::{EventSeq, MessageId, SessionId};

use super::retained_facts::{self, RetainedFactsError, ToolCallLookup};
use super::rows::MAX_CONTINUATION_ROWS;
use super::user_input::{self, UserImageReplay, UserInputError};

/// Retention heuristic, not provider-reported usage. One local
/// token is four UTF-8 bytes, rounded up per message. Full request admission
/// independently uses its conservative calibrated bound. This deterministic
/// rule is versioned with the descriptor, not with volatile calibration, so
/// restart, later requests and inherited history select identical bytes.
const USER_TOKENS: usize = 4096;

mod labels {
    pub const LEDGER_LABEL: &str = "[Harness-retained settled tool calls from durable history. Exact records, not model-written; omitted tool output is recoverable with the history tool.]\n";
    pub const SUMMARY_LABEL: &str = "[Model-written continuation summary. The current user input and retained exact history are authoritative. Omitted tool output is recoverable with the history tool.]\n";
}

#[cfg(feature = "testkit")]
pub use labels::{LEDGER_LABEL, SUMMARY_LABEL};
#[cfg(all(test, not(feature = "testkit")))]
pub(crate) use labels::{LEDGER_LABEL, SUMMARY_LABEL};
#[cfg(all(not(test), not(feature = "testkit")))]
use labels::{LEDGER_LABEL, SUMMARY_LABEL};

fn base_labelled_summary(summary: &str) -> String {
    format!("{SUMMARY_LABEL}{summary}")
}

fn prefix_inner<S: ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    lookup: &dyn ToolCallLookup,
    image_replay: &dyn UserImageReplay,
    (session, current): (&SessionId, &MessageId),
    until: EventSeq,
    original_users: bool,
) -> Result<Vec<CodexInputItem>, RetainedUsersError> {
    if !original_users {
        return Ok(retained_facts::retained_facts(
            inbox, artifacts, lookup, session, current, until,
        )?
        .into_iter()
        .map(user)
        .collect());
    }
    let sequences = grapt_session::inbox::promoted_read::newest_user_sequences(
        inbox.store(),
        session,
        current,
        until,
        MAX_CONTINUATION_ROWS,
    )
    .map_err(RetainedUsersError::UnreadablePromotedInputs)?;
    let mut remaining = USER_TOKENS;
    let mut input = Vec::new();
    for sequence in sequences {
        // Decoding and image metadata remain owned by Inbox. Read text only
        // until the whole-message budget is exhausted, not for a lifetime page.
        let message = inbox
            .promoted_message_at(session, sequence)
            .map_err(RetainedUsersError::UnreadableOriginalInput)?
            .ok_or(RetainedUsersError::MissingOriginalInput)?;
        let mut tokens = message.text.len().div_ceil(4);
        if tokens > remaining {
            break;
        }
        let item = user_input::input(artifacts, &message, image_replay)?;
        if let CodexInputItem::ImageUser { images, .. } = &item {
            tokens = tokens.saturating_add(
                usize::try_from(images.estimated_tokens())
                    .map_err(RetainedUsersError::ImageEstimateOutOfRange)?,
            );
        }
        if tokens > remaining {
            break;
        }
        remaining -= tokens;
        input.push(item);
    }
    input.reverse();
    // A ledger contains text about completed calls, never replayed calls or
    // results. Exact tail exchanges retain their existing indivisible cut.
    let mut facts = String::new();
    retained_facts::tool_ledger(inbox.store(), artifacts, lookup, session, until, &mut facts)?;
    if !facts.is_empty() {
        input.push(user(format!("{LEDGER_LABEL}{facts}")));
    }
    Ok(input)
}

fn user(content: String) -> CodexInputItem {
    CodexInputItem::Message(InputMessage {
        role: MessageRole::User,
        content,
    })
}

/// Request framing only: the stored summary and the next summarizer's anchor
/// remain exactly the model-written text. Legacy descriptors keep their label.
pub fn labelled_summary(summary: &str, original_users: bool) -> String {
    if original_users {
        base_labelled_summary(&format!(
            "[Earlier user messages are historical, not new requests. Later user corrections and the current input take precedence. Use the summary to track completion; do not repeat completed or cancelled work.]\n{summary}"
        ))
    } else {
        base_labelled_summary(summary)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RetainedUsersError {
    #[error("{0}")]
    UnreadablePromotedInputs(#[source] grapt_session::inbox::promoted_read::PromotedReadError),
    #[error("retained original input is unreadable: {0}")]
    UnreadableOriginalInput(#[source] grapt_session::inbox::InboxError),
    #[error("{0}")]
    UnreadableFacts(#[from] RetainedFactsError),
    #[error("{0}")]
    UnreadableInput(#[from] UserInputError),
    #[error("selected original input disappeared")]
    MissingOriginalInput,
    #[error("retained image token estimate exceeds this platform")]
    ImageEstimateOutOfRange(#[source] std::num::TryFromIntError),
}

#[cfg(any(test, feature = "testkit"))]
impl From<RetainedUsersError> for String {
    fn from(error: RetainedUsersError) -> Self {
        error.to_string()
    }
}

#[cfg(feature = "testkit")]
pub fn prefix<S: ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    lookup: &dyn ToolCallLookup,
    image_replay: &dyn UserImageReplay,
    ids: (&SessionId, &MessageId),
    until: EventSeq,
    original_users: bool,
) -> Result<Vec<CodexInputItem>, RetainedUsersError> {
    prefix_inner(
        inbox,
        artifacts,
        lookup,
        image_replay,
        ids,
        until,
        original_users,
    )
}

#[cfg(not(feature = "testkit"))]
pub(crate) fn prefix<S: ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    lookup: &dyn ToolCallLookup,
    image_replay: &dyn UserImageReplay,
    ids: (&SessionId, &MessageId),
    until: EventSeq,
    original_users: bool,
) -> Result<Vec<CodexInputItem>, RetainedUsersError> {
    prefix_inner(
        inbox,
        artifacts,
        lookup,
        image_replay,
        ids,
        until,
        original_users,
    )
}
