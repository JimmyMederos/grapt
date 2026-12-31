//! The identities of an answered question's record and of its wakes. They are
//! reserved: every admission but their owner's refuses them, so an input that
//! has one was issued for an answer, whatever its metadata says.

use super::InboxError;
use grapt_types::{FormId, MessageId};

use grapt_types::inbox::{is_result_record, is_wake_input};
pub(super) use grapt_types::inbox::{QUESTION_RESULT as RECORD, QUESTION_WAKE as WAKE};

/// Whether `input` is the identity of a question's record or wake, which only
/// their owner here admits.
pub fn is_question_input(input: &str) -> bool {
    input.starts_with(RECORD) || input.starts_with(WAKE)
}

pub(super) fn is_record(input: &MessageId) -> bool {
    input.as_str().starts_with(RECORD)
}

/// Refuse an input of anyone else's that would take a question's identity.
pub(super) fn refuse_reserved(input: &MessageId) -> Result<(), InboxError> {
    if is_question_input(input.as_str()) {
        return Err(InboxError::ReservedInput {
            input: input.clone(),
        });
    }
    Ok(())
}

/// Whether `input` is one of the identities the service gives a background
/// result's wake or record.
pub(super) fn is_background(input: &MessageId) -> bool {
    is_wake_input(input.as_str()) || is_result_record(input.as_str())
}

/// Refuse a client's input that would take a background result's identity:
/// the turn it opens must never pass for one the service woke itself for.
pub(super) fn refuse_background(input: &MessageId) -> Result<(), InboxError> {
    if is_background(input) {
        return Err(InboxError::ReservedInput {
            input: input.clone(),
        });
    }
    Ok(())
}

pub(super) fn identity<T: std::str::FromStr>(
    prefix: &str,
    question: &FormId,
) -> Result<T, InboxError> {
    format!("{prefix}{}", question.as_str())
        .parse()
        .map_err(|_| InboxError::PendingBound("question record identity"))
}

/// The input that records what became of `question`.
pub fn question_record(question: &FormId) -> Result<MessageId, InboxError> {
    identity(RECORD, question)
}
