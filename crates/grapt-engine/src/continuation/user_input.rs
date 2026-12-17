//! Rebuild a promoted user input and replay its stored image receipts.

use grapt_provider::{CodexInputItem, CodexToolText, InputImages, InputMessage, MessageRole};
use grapt_session::inbox::{ExposedStore, Inbox, PromotedInputKind, PromotedMessage};
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::history_visibility::HistoryVisibility;
use grapt_types::{CaptureDisposition, EventSeq, MessageId, SessionId};
use rusqlite::OptionalExtension as _;

use super::artifact_reads::{self, ArtifactReadError};
use super::tool_outputs::ToolOutputFormatHost;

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

/// Whether the latest visible execution terminal before `current` stopped on
/// an unusable summary (`compaction-failed`) or a compacted context that still
/// did not fit (`DidNotFit`), restoring trim recovery eligibility across
/// restarts even when no descriptor was committed or assistant responses were
/// retained beside the summary.
pub fn durable_trim_recovery_needed<S: ExposedStore>(
    inbox: &Inbox<S>,
    session: &SessionId,
    current: &MessageId,
) -> Result<bool, UserInputError> {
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
        return Ok(false);
    };
    if event_type != "session.execution.failed.1" {
        return Ok(false);
    }
    let failed_seq = u64::try_from(failed_seq).map_err(UserInputError::FailedInputRange)?;
    let observed = validated_failure(connection, session, failed_seq)?;
    if observed.failure.as_ref().map(|f| f.message.as_str())
        == Some(
            grapt_session::execution::CompactionRecovery::DidNotFit
                .message()
                .as_str(),
        )
    {
        return Ok(true);
    }
    stopped_on_unusable_summary(
        connection,
        session,
        None,
        failed_seq,
        observed.execution.as_str(),
    )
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
    if images.is_empty() && user.text.len() <= MAX_FAILED_INPUT_BYTES {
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
    if bytes <= MAX_FAILED_INPUT_BYTES {
        return Ok(FailedInputDisposition::Keep);
    }
    if unusable_summary {
        return Ok(FailedInputDisposition::TrimmableOnOverflow);
    }
    let input = &user.input;
    let detail = if images.is_empty() {
        "retrieves its text"
    } else {
        "retrieves its text only. Public history omits image metadata and pixels. The byte count includes stored image receipts"
    };
    user.text = format!(
        "[Earlier user input {input} ({bytes} bytes) is omitted from this request: its turn failed before any response, and it is too large to resend with every later request. read_history({{\"message\":\"{input}\"}}) {detail}. The current user input is authoritative.]"
    );
    user.metadata = None;
    Ok(FailedInputDisposition::Omitted)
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
