//! Refuse to compact again when every settled call since the last compaction
//! repeats a call and result that compaction already summarized (SC-COMPACT-01).
//!
//! When a model loses sight of a summarized tool call and asks for the same
//! tool with the same arguments, and the tool returns the same bytes, the
//! compaction did not move the task forward: summarizing that call would
//! leave the model right where it asked it again, the identical result
//! forced the next compaction before the model ever saw it, and ten or more
//! cycles ran until the task timed out. Stopping on the first identical cycle
//! keeps every durable fact and returns the decision to the user.

use grapt_session::inbox::Inbox;
use grapt_session::SessionHistoryStore;
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::event::session_tool_terminal;
use grapt_types::{MessageId, SessionId, ToolTerminalOutcome};

use crate::continuation::retained;
use crate::continuation::retained_facts::{model_terminals, preview, RetainedFactsError};
use crate::continuation::rows::MAX_CONTINUATION_ROWS;
use crate::continuation::tool_outputs::ToolOutputFormatHost;

/// Settled calls compared on each side. More new calls than this since the
/// last compaction is itself evidence of progress.
const MAX_REPEAT_WINDOW: usize = 32;

#[derive(PartialEq, Eq)]
struct CallKey {
    tool: String,
    arguments: String,
    outcome: String,
    content: Option<(u64, grapt_types::ArtifactDigest)>,
}

/// Whether durable history the latest compaction did not summarize exists
/// besides the current input: an earlier user input or an assistant
/// message after its source head. Without any, compacting again could only
/// re-summarize the summary. `true` before the first compaction.
pub fn compactable_since_compaction<S: grapt_session::inbox::ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    input: &MessageId,
) -> Result<bool, RepetitionReadError> {
    let Some(retained) = retained::RetainedContext::load(inbox, artifacts, session, input)? else {
        return Ok(true);
    };
    let head = retained.source_head.value();
    if grapt_session::inbox::operation_mail::has_presented_since(
        inbox.store(),
        session,
        retained.source_head,
    )
    .map_err(RepetitionReadError::UnreadableMail)?
    {
        return Ok(true);
    }
    match inbox.promoted_messages_from(
        session,
        retained.from,
        &retained.generation,
        MAX_CONTINUATION_ROWS,
    ) {
        Ok(users)
            if users
                .iter()
                .any(|user| user.seq > head && &user.input != input) =>
        {
            return Ok(true);
        }
        Ok(_) => {}
        Err(grapt_session::inbox::InboxError::PromotedPageTooLong { .. }) => return Ok(true),
        Err(error) => return Err(RepetitionReadError::UnreadableInputs(error)),
    }
    let messages = SessionHistoryStore::over(inbox.store())
        .fold_from(session, retained.from)
        .map_err(RepetitionReadError::UnreadableHistory)?
        .messages()
        .map_err(RepetitionReadError::MalformedHistory)?;
    Ok(messages.iter().any(|message| message.opened_at_seq > head))
}

/// `Some(reason)` when every model-visible tool call settled since the last
/// compaction exactly repeats a call, arguments and result that compaction
/// already summarized, and no new user input arrived meanwhile.
pub fn repeated_since_compaction<S: grapt_session::inbox::ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    host: &dyn ToolOutputFormatHost,
    session: &SessionId,
    input: &MessageId,
) -> Result<Option<String>, RepetitionReadError> {
    let Some(retained) = retained::RetainedContext::load(inbox, artifacts, session, input)? else {
        return Ok(None);
    };
    let head = retained.source_head;
    if grapt_session::inbox::operation_mail::has_presented_since(inbox.store(), session, head)
        .map_err(RepetitionReadError::UnreadableMail)?
    {
        return Ok(None);
    }
    match inbox.promoted_messages_from(
        session,
        retained.from,
        &retained.generation,
        MAX_CONTINUATION_ROWS,
    ) {
        Ok(users)
            if users.iter().any(|user| {
                user.seq > head.value()
                    && user.kind == grapt_session::inbox::PromotedInputKind::User
            }) =>
        {
            return Ok(None);
        }
        Ok(_) => {}
        // A longer page than the continuation bound is new input as well.
        Err(grapt_session::inbox::InboxError::PromotedPageTooLong { .. }) => return Ok(None),
        Err(error) => return Err(RepetitionReadError::UnreadableInputs(error)),
    }
    let store = inbox.store();
    let open = grapt_types::EventSeq::new(i64::MAX.unsigned_abs());
    let since = model_terminals(store, session, Some(head), open, MAX_REPEAT_WINDOW + 1)?;
    if since.rows.is_empty() || since.rows.len() > MAX_REPEAT_WINDOW {
        return Ok(None);
    }
    let prior = model_terminals(store, session, None, retained.from, MAX_REPEAT_WINDOW)?;
    let mut summarized = Vec::new();
    if !prior.rows.is_empty() {
        let reader = prior.reader(store, session, artifacts, host)?;
        let calls = reader
            .select(&prior.targets(MAX_REPEAT_WINDOW), &prior.visibility)
            .map_err(RetainedFactsError::from)?;
        for (_, fact) in &prior.rows {
            summarized.push(key(
                fact,
                calls.get(fact.call()).map_err(RetainedFactsError::from)?,
            )?);
        }
    }
    let reader = since.reader(store, session, artifacts, host)?;
    let calls = reader
        .select(&since.targets(MAX_REPEAT_WINDOW), &since.visibility)
        .map_err(RetainedFactsError::from)?;
    let mut repeated = None;
    for (_, fact) in &since.rows {
        let key = key(
            fact,
            calls.get(fact.call()).map_err(RetainedFactsError::from)?,
        )?;
        if !summarized.contains(&key) {
            return Ok(None);
        }
        if repeated.is_none() {
            repeated = Some(key);
        }
    }
    Ok(repeated.map(|key| {
        format!(
            "the {} tool call(s) since the last compaction repeat results it already summarized ({} {}); compacting again would not make progress",
            since.rows.len(),
            key.tool,
            preview(&key.arguments),
        )
    }))
}

fn key(
    fact: &session_tool_terminal::ToolTerminalFact,
    call: Option<(String, String)>,
) -> Result<CallKey, RepetitionReadError> {
    let (tool, arguments) = call.ok_or(RepetitionReadError::MissingCall)?;
    let reference = |output: &Option<grapt_types::ToolTerminalArtifact>| {
        output.as_ref().map(|output| {
            (
                output.reference().length(),
                output.reference().digest().clone(),
            )
        })
    };
    let (outcome, content) = match fact.outcome() {
        ToolTerminalOutcome::Completed { output } => ("completed".to_owned(), reference(output)),
        ToolTerminalOutcome::Failed { reason, detail } => {
            (format!("failed {reason:?}"), reference(detail))
        }
        ToolTerminalOutcome::Cancelled { by } => (format!("cancelled {by:?}"), None),
        ToolTerminalOutcome::ResultMissing => ("missing".to_owned(), None),
    };
    Ok(CallKey {
        tool,
        arguments,
        outcome,
        content,
    })
}

#[derive(Debug, thiserror::Error)]
pub enum RepetitionReadError {
    #[error("{0}")]
    UnreadableContext(#[from] retained::RetainedError),
    #[error("{0}")]
    UnreadableMail(#[source] grapt_session::inbox::operation_mail::OperationMailError),
    #[error("inputs since compaction are unreadable: {0}")]
    UnreadableInputs(#[source] grapt_session::inbox::InboxError),
    #[error("history since compaction is unreadable: {0}")]
    UnreadableHistory(#[source] grapt_session::HistoryReadError),
    #[error("history since compaction is unreadable: {0}")]
    MalformedHistory(#[source] grapt_session::HistoryError),
    #[error("{0}")]
    UnreadableTerminals(#[from] RetainedFactsError),
    #[error("{0}")]
    ReadFailed(#[source] grapt_store::gateway::GatewayError),
    #[error("a settled tool call has no recorded call")]
    MissingCall,
}
