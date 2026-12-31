//! The identities of an answered question's record and of its wakes. They are
//! reserved: every admission but their owner's refuses them, so an input that
//! has one was issued for an answer, whatever its metadata says.

use super::InboxError;
use grapt_types::{FormId, MessageId};

pub(super) const RECORD: &str = "msg_question_result_";
pub(super) const WAKE: &str = "msg_question_wake_";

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
