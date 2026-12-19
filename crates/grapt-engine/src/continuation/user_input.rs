//! Rebuild a promoted user input and replay its stored image receipts.

use grapt_provider::{CodexInputItem, CodexToolText, InputImages, InputMessage, MessageRole};
use grapt_session::inbox::{ExposedStore, Inbox, PromotedInputKind, PromotedMessage};
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::history_visibility::HistoryVisibility;
use grapt_types::{CaptureDisposition, EventSeq, MessageId, SessionId};
use rusqlite::OptionalExtension as _;

use super::artifact_reads::{self, ArtifactReadError};
use super::tool_outputs::ToolOutputFormatHost;

/// A failed input at most this large is resent unless its own turn failed
/// for size: one that failed for another cause is cheap to carry.
const MAX_FAILED_INPUT_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailedInputDisposition {
    Keep,
    Omitted,
    /// Stopped only on an unusable summary (`compaction-failed`): keep for
    /// normal request trimming, but mark as proven-failed so last-resort trim
    /// can replace it without touching live steers.
    TrimmableOnOverflow,
}

fn validated_failure(
    connection: &rusqlite::Connection,
    session: &SessionId,
    failed_seq: u64,
) -> Result<grapt_session::execution::Observation, UserInputError> {
    grapt_session::execution::failure_at(connection, session, EventSeq::new(failed_seq))?
        .ok_or(UserInputError::MalformedFailedOutcome)
}

/// Whether `execution` recorded a bounded, visible `compaction-failed` notice
/// in `(from_seq, failed_seq)`.
fn stopped_on_unusable_summary(
    connection: &rusqlite::Connection,
    session: &SessionId,
    from_seq: Option<u64>,
    failed_seq: u64,
    execution: &str,
) -> Result<bool, UserInputError> {
    let notices = grapt_session::notice::compaction_failed_notices(connection, session)?;
    Ok(notices.iter().any(|notice| {
        notice.execution.as_str() == execution
            && notice.position.seq < failed_seq
            && from_seq.is_none_or(|start| notice.position.seq > start)
    }))
}

/// Why the latest visible execution terminal before an input owes it a
/// trimmed retry. `UnusableSummary` follows a summary its compaction could
/// not use (a `compaction-failed` notice), whatever the terminal names. `Size`
/// follows a context that did not fit: a compacted one (`DidNotFit` or
/// `NoProgress`) or a provider overflow its rebuilds could not clear (the
/// generic context limit). After a restart nothing in memory says which
/// bound refused it, so the retry must shrink below the request that failed,
/// not merely fit the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DurableRecovery {
    Size,
    UnusableSummary,
}

/// The trimmed retry the latest terminal before `current` owes it, if any,
/// read once per plan.
pub fn durable_recovery<S: ExposedStore>(
    inbox: &Inbox<S>,
    session: &SessionId,
    current: &MessageId,
) -> Result<Option<DurableRecovery>, UserInputError> {
    let connection = inbox.store().connection();
    let visible = HistoryVisibility::read(connection, session)?.sql("seq");
    let promoted_seq: Option<i64> = connection
        .query_row(
            &format!(
                "SELECT seq FROM session_message
                 WHERE session_id = ?1 AND id = ?2 AND {visible}
                 ORDER BY seq DESC LIMIT 1"
            ),
            (session.as_str(), current.as_str()),
            |row| row.get(0),
        )
        .optional()
        .map_err(UserInputError::UnreadableFailedOutcome)?;
    let ceiling = promoted_seq.unwrap_or(i64::MAX);
    let latest: Option<(String, i64)> = connection
        .query_row(
            &format!(
                "SELECT type, seq FROM event
                 WHERE aggregate_family = 'session' AND aggregate_id = ?1
                   AND {visible} AND seq < ?2
                   AND type IN ('session.execution.failed.1',
                       'session.execution.succeeded.1',
                       'session.execution.interrupted.1')
                 ORDER BY seq DESC LIMIT 1"
            ),
            (session.as_str(), ceiling),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(UserInputError::UnreadableFailedOutcome)?;
    let Some((event_type, failed_seq)) = latest else {
        return Ok(None);
    };
    if event_type != "session.execution.failed.1" {
        return Ok(None);
    }
    let failed_seq = u64::try_from(failed_seq).map_err(UserInputError::FailedInputRange)?;
    let observed = validated_failure(connection, session, failed_seq)?;
    // An unusable summary stops as no progress too, but the request before it
    // may fit: it owes the summary recovery, not a request half its size.
    if stopped_on_unusable_summary(
        connection,
        session,
        None,
        failed_seq,
        observed.execution.as_str(),
    )? {
        return Ok(Some(DurableRecovery::UnusableSummary));
    }
    // Each names the trimmed retry the next prompt runs: a restart must keep
    // that promise, or the same context is sent again and fails again.
    Ok(observed
        .failure
        .as_ref()
        .is_some_and(|failure| {
            use grapt_session::execution::{CompactionRecovery, Failure};
            failure.name == "ContextLimit"
                && (failure.message == Failure::ContextLimit.public().message
                    || [
                        CompactionRecovery::DidNotFit,
                        CompactionRecovery::NoProgress,
                    ]
                    .iter()
                    .any(|cause| failure.message == cause.message()))
        })
        .then_some(DurableRecovery::Size))
}

/// Replace only earlier, oversized, unanswered failures in the request view.
/// The durable input, including its image receipts, remains intact.
pub(crate) fn omit_failed_input<S: ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    current: &MessageId,
    user: &mut PromotedMessage,
) -> Result<FailedInputDisposition, UserInputError> {
    if &user.input == current || user.kind != PromotedInputKind::User {
        return Ok(FailedInputDisposition::Keep);
    }
    let images = grapt_session::inbox::user_image_references(user.metadata.as_ref())
        .map_err(UserInputError::InvalidImageReferences)?;
    // Compared as the request encodes them: a short input of escaped
    // characters can outgrow the notice that would replace it.
    if images.is_empty()
        && json_bytes(&user.text)
            <= json_bytes(&omission_notice(
                user.input.as_str(),
                user.text.len(),
                false,
                true,
            ))
    {
        return Ok(FailedInputDisposition::Keep);
    }
    let connection = inbox.store().connection();
    let visible = HistoryVisibility::read(connection, session)?.sql("seq");
    let seq = i64::try_from(user.seq).map_err(UserInputError::FailedInputRange)?;
    // Several steers can be promoted together before a Step. Only a promotion
    // after that Step starts belongs to another batch. Stop at the first
    // response or execution terminal, including interruptions and successes.
    let sql = format!(
        "WITH first_step AS (
            SELECT min(seq) AS started FROM event
            WHERE aggregate_family = 'session' AND aggregate_id = ?1
              AND {visible} AND seq > ?2
              AND type IN ('session.step.started.1', 'session.assistant-message.opened.1',
                  'session.assistant-message.opened.2')
        )
        SELECT type, seq FROM event
        WHERE aggregate_family = 'session' AND aggregate_id = ?1
          AND {visible} AND seq > ?2
          AND ((type = 'session.input.promoted.1' AND seq > (SELECT started FROM first_step))
            OR type IN ('session.execution.failed.1', 'session.execution.succeeded.1',
                'session.execution.interrupted.1', 'session.content-block.opened.1',
                'session.content.appended.1', 'session.content.checkpointed.1',
                'session.tool.called.1', 'session.tool.input.started.1',
                'session.tool.input.started.2'))
        ORDER BY seq LIMIT 1"
    );
    let outcome: Option<(String, i64)> = connection
        .query_row(&sql, (session.as_str(), seq), |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()
        .map_err(UserInputError::UnreadableFailedOutcome)?;
    let Some((event_type, failed_seq)) = outcome else {
        return Ok(FailedInputDisposition::Keep);
    };
    if event_type != "session.execution.failed.1" {
        return Ok(FailedInputDisposition::Keep);
    }
    let failed_seq = u64::try_from(failed_seq).map_err(UserInputError::FailedInputRange)?;
    let observed = validated_failure(connection, session, failed_seq)?;
    let unusable_summary = stopped_on_unusable_summary(
        connection,
        session,
        Some(user.seq),
        failed_seq,
        observed.execution.as_str(),
    )?;
    let mut bytes = user.text.len();
    for image in &images {
        let receipt = artifact_reads::read_text(
            artifacts,
            image,
            CaptureDisposition::Complete,
            "user image",
        )?;
        bytes = bytes.saturating_add(receipt.as_str().len());
    }
    // An input whose own turn failed because its request could not fit,
    // whatever bound refused it (the window or a smaller gateway body limit),
    // fails every later request that resends it, at any size.
    let refused_for_size = observed.failure.as_ref().is_some_and(failed_for_size);
    if !refused_for_size && bytes <= MAX_FAILED_INPUT_BYTES {
        return Ok(FailedInputDisposition::Keep);
    }
    if unusable_summary {
        return Ok(FailedInputDisposition::TrimmableOnOverflow);
    }
    let notice = omission_notice(user.input.as_str(), bytes, !images.is_empty(), true);
    if images.is_empty() && json_bytes(&notice) >= json_bytes(&user.text) {
        return Ok(FailedInputDisposition::Keep);
    }
    user.text = notice;
    user.metadata = None;
    Ok(FailedInputDisposition::Omitted)
}

/// The bytes `text` takes in a JSON request body, escapes included.
fn json_bytes(text: &str) -> usize {
    serde_json::to_string(text).map_or(usize::MAX, |encoded| encoded.len())
}

/// The request-view stand-in for a superseded failed input of `bytes`,
/// naming `read_history` only for a request that offers it (`history_tool`).
pub(super) fn omission_notice(
    input: &str,
    bytes: usize,
    images: bool,
    history_tool: bool,
) -> String {
    let retrieval = match (history_tool, images) {
        (true, false) => format!("read_history({{\"message\":\"{input}\"}}) retrieves its text."),
        (true, true) => format!("read_history({{\"message\":\"{input}\"}}) retrieves its text only. Public history omits image metadata and pixels. The byte count includes stored image receipts."),
        (false, false) => "It stays in durable session history, which no tool in this request reads.".to_owned(),
        (false, true) => "It stays in durable session history, which no tool in this request reads. The byte count includes stored image receipts.".to_owned(),
    };
    format!(
        "[Earlier user input {input} ({bytes} bytes) is omitted from this request: its turn failed before any response, and it is too large to resend with every later request. {retrieval} The current user input is authoritative.]"
    )
}

/// The omission notice `text` as a request without `read_history` carries
/// it; `None` unless `text` is exactly a notice naming that tool.
pub(crate) fn withdraw_omission(text: &str) -> Option<String> {
    let (input, rest) = text
        .strip_prefix("[Earlier user input ")?
        .split_once(" (")?;
    let bytes = rest.split_once(" bytes)")?.0.parse().ok()?;
    [false, true]
        .into_iter()
        .find(|images| text == omission_notice(input, bytes, *images, true))
        .map(|images| omission_notice(input, bytes, images, false))
}

/// Whether an execution failed because its context could not fit: the
/// context-limit terminal and the compaction outcomes that name a size.
fn failed_for_size(failure: &grapt_session::execution::PublicFailure) -> bool {
    use grapt_session::execution::{CompactionRecovery, Failure};
    failure.name == "ContextLimit"
        && (failure.message == Failure::ContextLimit.public().message
            || [
                CompactionRecovery::Context,
                CompactionRecovery::NoProgress,
                CompactionRecovery::DidNotFit,
            ]
            .iter()
            .any(|cause| failure.message == cause.message()))
}

pub(crate) fn input(
    artifacts: &FilesystemArtifactStore,
    user: &PromotedMessage,
    host: &dyn ToolOutputFormatHost,
) -> Result<CodexInputItem, UserInputError> {
    let refs = if user.kind == PromotedInputKind::User {
        grapt_session::inbox::user_image_references(user.metadata.as_ref())
            .map_err(UserInputError::InvalidImageReferences)?
    } else {
        Vec::new()
    };
    if refs.is_empty() {
        return Ok(CodexInputItem::Message(InputMessage {
            role: MessageRole::User,
            content: user.text.clone(),
        }));
    }
    let mut images = Vec::new();
    for reference in refs {
        let receipt = artifact_reads::read_text(
            artifacts,
            &reference,
            CaptureDisposition::Complete,
            "user image",
        )?;
        let (_, one) = host
            .replay_image(receipt.as_str())
            .map_err(UserInputError::InvalidImageReceipt)?;
        images.extend_from_slice(one.items());
    }
    Ok(CodexInputItem::ImageUser {
        text: CodexToolText::try_new(user.text.clone()).map_err(UserInputError::TextTooLarge)?,
        images: InputImages::try_new(images).map_err(UserInputError::InvalidImageBatch)?,
    })
}

#[derive(Debug, thiserror::Error)]
pub enum UserInputError {
    #[error("a failed input's position exceeds the SQLite range")]
    FailedInputRange(#[source] std::num::TryFromIntError),
    #[error("a failed input's outcome is unreadable: {0}")]
    UnreadableFailedOutcome(#[source] rusqlite::Error),
    #[error("a failed execution terminal payload is malformed or exceeds its bound")]
    MalformedFailedOutcome,
    #[error("{0}")]
    InvalidFailedTerminal(#[from] grapt_session::execution::ExecutionError),
    #[error("{0}")]
    UnreadableVisibility(#[from] grapt_store::history_visibility::VisibilityError),
    #[error("{0}")]
    UnreadableCompactionNotice(#[from] grapt_session::notice::NoticeError),
    #[error("{0}")]
    InvalidImageReferences(#[source] grapt_session::inbox::ImageReferenceError),
    #[error("{0}")]
    TextTooLarge(#[source] grapt_provider::CodexToolTextTooLarge),
    #[error("{0}")]
    UnreadableReceipt(#[from] ArtifactReadError),
    #[error("{0}")]
    InvalidImageReceipt(#[source] Box<dyn std::error::Error + Send + Sync + 'static>),
    #[error("{0}")]
    InvalidImageBatch(&'static str),
}
