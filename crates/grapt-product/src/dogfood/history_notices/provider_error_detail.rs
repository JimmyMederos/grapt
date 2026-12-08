//! Provider-error-detail notices as system rows.
use super::{message_id, system_row, HistoryNoticeError, NoticeRows};

/// Append every notice as its system row, oldest first.
pub(super) fn append(
    rows: &mut impl NoticeRows,
    notices: Vec<grapt_session::notice::ProviderErrorDetailNotice>,
) -> Result<(), HistoryNoticeError> {
    for notice in notices {
        let (seq, id, raw) = row(notice)?;
        rows.push_rendered(seq, id, raw);
    }
    Ok(())
}

fn row(
    notice: grapt_session::notice::ProviderErrorDetailNotice,
) -> Result<(u64, String, String), HistoryNoticeError> {
    let id = message_id(&notice.position, HistoryNoticeError::MissingEventPrefix)?;
    let raw = system_row(serde_json::json!({
        "type":"system", "id":id,
        "metadata":{"providerErrorDetail":true,"executionID":notice.execution.as_str(),"attemptID":notice.attempt.as_str()},
        "time":{"created":notice.position.created_ms}, "text":notice.outcome.text(),
    }))?;
    Ok((notice.position.seq, id, raw))
}
