//! Replay captured mail at its canonical sequence, including compaction cuts.
use grapt_provider::{CodexInputItem, InputMessage, MessageRole};
use grapt_store::write::EventStore;
use grapt_types::SessionId;

use crate::continuation::rows::MAX_CONTINUATION_ROWS;
use grapt_store::event::mail_presented::{MailPresented, MAX_PRESENTATION_BYTES};
use grapt_store::RemoteMailboxScope;

pub fn rows(
    store: &EventStore,
    session: &SessionId,
    from: Option<grapt_types::EventSeq>,
    until: Option<grapt_types::EventSeq>,
    ceiling: u64,
) -> Result<Vec<(u64, CodexInputItem)>, MailReplayError> {
    let from = from.map_or(Ok(i64::MIN), |seq| {
        i64::try_from(seq.value()).map_err(MailReplayError::CutOutOfRange)
    })?;
    let until = until
        .map(|seq| i64::try_from(seq.value()).map_err(MailReplayError::WindowOutOfRange))
        .transpose()?;
    let ceiling = i64::try_from(ceiling).unwrap_or(i64::MAX);
    let mut statement = store
        .connection()
        .prepare(
            "SELECT seq,
            CASE WHEN length(CAST(data AS BLOB))<=?5 THEN data ELSE NULL END,
            CASE WHEN length(type)<=256 THEN type ELSE NULL END
         FROM event WHERE aggregate_family='session' AND aggregate_id=?1
            AND type LIKE 'session.mail.presented.%'
            AND (seq>=?2 OR seq<0) AND (?3 IS NULL OR seq<?3) AND seq<?6
         ORDER BY seq LIMIT ?4",
        )
        .map_err(MailReplayError::Sqlite)?;
    let mut cursor = statement
        .query((
            session.as_str(),
            from,
            until,
            i64::try_from(MAX_CONTINUATION_ROWS + 1)
                .map_err(MailReplayError::RowBoundOutOfRange)?,
            i64::try_from(MAX_PRESENTATION_BYTES).map_err(MailReplayError::CodecBoundOutOfRange)?,
            ceiling,
        ))
        .map_err(MailReplayError::Sqlite)?;
    let mut rows = Vec::new();
    while let Some(row) = cursor.next().map_err(MailReplayError::Sqlite)? {
        if rows.len() == MAX_CONTINUATION_ROWS {
            return Err(MailReplayError::TooManyCaptures);
        }
        let seq = u64::try_from(row.get::<_, i64>(0).map_err(MailReplayError::Sqlite)?)
            .map_err(MailReplayError::NegativeCaptureSequence)?;
        let kind: Option<String> = row.get(2).map_err(MailReplayError::Sqlite)?;
        if kind.as_deref() != Some("session.mail.presented.1") {
            return Err(MailReplayError::UnknownVersion);
        }
        let raw: Option<String> = row.get(1).map_err(MailReplayError::Sqlite)?;
        let value: serde_json::Value =
            serde_json::from_str(&raw.ok_or(MailReplayError::CaptureTooLarge)?)
                .map_err(MailReplayError::InvalidJson)?;
        let capture = MailPresented::decode(&value)?;
        // Only this input's canonical window is selected. Corruption within
        // it refuses continuation; a later user's mail does not enter it.
        let expected = RemoteMailboxScope {
            projects: capture.projects.clone(),
            principal: capture.principal.clone(),
            recipient: capture.recipient.clone(),
        };
        let records = store
            .remote_mail_presentation(&expected, &capture)
            .map_err(MailReplayError::UnreadableHistory)?;
        let mut content = String::new();
        for record in records {
            if !content.is_empty() {
                content.push('\n');
            }
            content.push_str(
                &grapt_runtime::mailbox::presentation::render_notification(&record)
                    .map_err(MailReplayError::NotificationTooLarge)?,
            );
        }
        rows.push((
            seq,
            CodexInputItem::Message(InputMessage {
                role: MessageRole::User,
                content,
            }),
        ));
    }
    Ok(rows)
}

#[derive(Debug, thiserror::Error)]
pub enum MailReplayError {
    #[error("mail context cut exceeds SQLite range")]
    CutOutOfRange(#[source] std::num::TryFromIntError),
    #[error("mail context window exceeds SQLite range")]
    WindowOutOfRange(#[source] std::num::TryFromIntError),
    #[error("mail row bound")]
    RowBoundOutOfRange(#[source] std::num::TryFromIntError),
    #[error("mail codec bound")]
    CodecBoundOutOfRange(#[source] std::num::TryFromIntError),
    #[error("negative mail capture sequence")]
    NegativeCaptureSequence(#[source] std::num::TryFromIntError),
    #[error("mail captures exceed the continuation row bound")]
    TooManyCaptures,
    #[error("unknown mail capture version")]
    UnknownVersion,
    #[error("mail capture exceeds its codec bound")]
    CaptureTooLarge,
    #[error("{0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("mail capture is not JSON")]
    InvalidJson(#[source] serde_json::Error),
    #[error("{0}")]
    InvalidCapture(#[from] grapt_store::event::mail_presented::MailPresentationError),
    #[error("captured mail history is unreadable: {0}")]
    UnreadableHistory(#[source] grapt_store::WriteError),
    #[error("{0}")]
    NotificationTooLarge(#[source] grapt_runtime::mailbox::presentation::NotificationRenderError),
}
