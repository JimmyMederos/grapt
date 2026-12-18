//! Bounded session history reader backing the `read_history` tool.

use grapt_types::SessionId;

use crate::application::application_read::ApplicationRead;
use crate::application::tool_seam::ReadHistoryRequest;
use crate::application::ServerApplication;

const CHUNK_BYTES: usize = 8 * 1024;

pub(crate) fn read(
    app: &ServerApplication,
    session: &SessionId,
    request: ReadHistoryRequest,
) -> Result<Vec<u8>, ReadToolError> {
    let session = session.clone();
    // A pooled snapshot on file stores: carry checks and artifact reads
    // never occupy the writer.
    app.read_blocking(
        move |read| respond(read, &session, request),
        ReadToolError::Snapshot,
    )
}

fn respond(
    read: &ApplicationRead<'_, '_>,
    session: &SessionId,
    request: ReadHistoryRequest,
) -> Result<Vec<u8>, ReadToolError> {
    // The model cannot supply a Session or principal. The authenticated,
    // permission-governed runner supplies its own Session; use the same
    // bounded, redacted handlers as the public message routes.
    let limits = grapt_api::wire::WireLimits::production()?;
    let result = match request {
        ReadHistoryRequest::List { cursor } => {
            let query = serde_json::from_value(serde_json::json!({"limit":"16", "cursor":cursor}))?;
            let page = crate::history::messages_get(
                read,
                session,
                query,
                grapt_api::wire::MessageListView::Durable,
            )
            .map_err(ReadToolError::Listing)?;
            // Keep the route's byte bound even though only its public identities
            // are returned here. Content is fetched on demand, never dumped whole.
            let encoded = grapt_api::wire::encode_page(&page, limits)?;
            let page: serde_json::Value = serde_json::from_slice(&encoded)?;
            let messages = page["data"]
                .as_array()
                .ok_or(ReadToolError::MissingPageData)?
                .iter()
                .map(|row| {
                    serde_json::json!({"id":row["id"], "type":row["type"], "time":row["time"]})
                })
                .collect::<Vec<_>>();
            serde_json::json!({"messages":messages, "next_cursor":page["cursor"]["next"]})
        }
        ReadHistoryRequest::Message { id, offset } => {
            // message_get checks Session readability before reporting a miss.
            // Mail is private to the recipient and absent from public listings.
            let bytes = match crate::history::message_get(read, session, &id) {
                Ok(message) => grapt_api::wire::encode_page(&message, limits)?,
                Err(
                    error @ grapt_api::wire::SessionMessageApplicationError::MessageNotFound(_),
                ) => grapt_session::inbox::operation_mail::excerpt_source(
                    read.inbox().store(),
                    session,
                    &id,
                )?
                .ok_or(ReadToolError::Message(error))?
                .into_bytes(),
                Err(error) => return Err(ReadToolError::Message(error)),
            };
            let text = std::str::from_utf8(&bytes)?;
            if !text.is_char_boundary(offset) {
                return Err(ReadToolError::OffsetOutsideText);
            }
            let mut end = offset.saturating_add(CHUNK_BYTES).min(text.len());
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            serde_json::json!({"text":&text[offset..end], "offset":offset,
                "totalBytes":text.len(), "nextOffset":(end < text.len()).then_some(end)})
        }
    };
    serde_json::to_vec(&result).map_err(ReadToolError::Json)
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ReadToolError {
    #[error("history mail refused: {0}")]
    Mail(#[from] grapt_session::inbox::operation_mail::PresentedRowsError),
    #[error("history page has no data")]
    MissingPageData,
    #[error("history offset is outside the message or splits UTF-8")]
    OffsetOutsideText,
    #[error("{0}")]
    Snapshot(String),
    #[error("{0}")]
    Limits(#[from] grapt_api::wire::WireLimitsError),
    #[error("history listing refused: {0:?}")]
    Listing(grapt_api::wire::SessionMessagesApplicationError),
    #[error("history message refused: {0:?}")]
    Message(grapt_api::wire::SessionMessageApplicationError),
    #[error("{0}")]
    Page(#[from] grapt_api::wire::DtoCodecError),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Utf8(#[from] std::str::Utf8Error),
}
