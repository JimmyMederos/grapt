//! Provider-error-detail notices as system rows.
use super::{HistoryNoticeError, IndexedRow};

/// Append every notice as its system row, oldest first.
pub(super) fn append(
    rows: &mut Vec<IndexedRow>,
    notices: Vec<grapt_session::notice::ProviderErrorDetailNotice>,
) -> Result<(), HistoryNoticeError> {
    for notice in notices {
        let (seq, id, raw) = crate::provider_error_text::notice_row(notice)
            .map_err(HistoryNoticeError::ProviderErrorDetailRow)?;
        rows.push(IndexedRow::rendered(seq, id, raw));
    }
    Ok(())
}
