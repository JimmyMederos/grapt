//! Bounded session history reader backing the `read_history` tool.

use grapt_types::SessionId;

use crate::application::application_read::ApplicationRead;
use crate::application::tool_seam::ReadHistoryRequest;
use crate::application::ServerApplication;

const CHUNK_BYTES: usize = 8 * 1024;
const MIN_CHUNK_BYTES: usize = 512;

/// Effective chunk size for one message read: the requested `max_bytes`
/// (defaulting to `CHUNK_BYTES`) clamped to `[512, CHUNK_BYTES]`, then
/// capped under a recorded tight whole-body ceiling. A chunk is one tool
/// result inside a request that also carries the envelope and history, so
/// under such a ceiling a single chunk is kept at most half that ceiling;
/// a ceiling below the floor still bounds the chunk to the ceiling itself.
pub(crate) fn effective_chunk(requested: Option<usize>, tight_body_limit: Option<u64>) -> usize {
    let mut chunk = requested
        .unwrap_or(CHUNK_BYTES)
        .clamp(MIN_CHUNK_BYTES, CHUNK_BYTES);
    if let Some(limit) = tight_body_limit {
        let cap = usize::try_from(limit / 2).unwrap_or(CHUNK_BYTES).max(1);
        chunk = chunk.min(cap);
    }
    chunk
}

/// End of the chunk starting at `offset`, on a UTF-8 char boundary and
/// never past `text.len()`.
fn chunk_end(text: &str, offset: usize, chunk: usize) -> usize {
    let mut end = offset.saturating_add(chunk).min(text.len());
    while end > offset && !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

/// Chunk end that always makes progress while text remains: a budget
/// smaller than the next character (e.g. 1 byte on `é`) backs `end` to
/// `offset`, and returning it as `nextOffset` would loop forever.
fn paged_end(text: &str, offset: usize, chunk: usize) -> Result<usize, ReadToolError> {
    let end = chunk_end(text, offset, chunk);
    if end == offset && offset < text.len() {
        return Err(ReadToolError::InsufficientBudget);
    }
    Ok(end)
}

/// The recorded whole-body refusal for the active serving target, when its
/// durable body-limit notice is readable. Never inherits another target's
/// ceiling; an unreadable accounting record leaves the default chunk bound.
fn tight_body_limit(
    read: &ApplicationRead<'_, '_>,
    session: &SessionId,
    active_target: Option<&grapt_session::notice::CalibrationTarget>,
) -> Option<u64> {
    let target = active_target?;
    let limits =
        grapt_session::notice::latest_body_limits(read.inbox().store().connection(), session)
            .ok()?;
    select_durable_target_limit(&limits, target)
}

fn select_durable_target_limit(
    limits: &[grapt_session::notice::BodyLimit],
    target: &grapt_session::notice::CalibrationTarget,
) -> Option<u64> {
    limits
        .iter()
        .find(|limit| &limit.target == target)
        .map(|limit| limit.refused)
}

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
    // bounded public index and cursor rules as the message routes.
    let result = match request {
        ReadHistoryRequest::List { cursor, max_bytes } => {
            let query = serde_json::from_value(serde_json::json!({"limit":"16", "cursor":cursor}))?;
            let page = super::MessagePage::parse(query).map_err(ReadToolError::Listing)?;
            crate::application::context::require_readable_session(read, session)
                .map_err(ReadToolError::Session)?;
            let messages = super::History::from_read(*read)
                .listing(session, &page)
                .map_err(|e| ReadToolError::Listing(e.into_application()))?;
            return listing_bytes(&page, &messages, max_bytes);
        }
        ReadHistoryRequest::Message {
            id,
            offset,
            max_bytes,
            active_target,
            live_body_limit,
        } => {
            let limits = grapt_api::wire::WireLimits::production()?;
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
            if offset > text.len() || !text.is_char_boundary(offset) {
                return Err(ReadToolError::OffsetOutsideText);
            }
            let chunk = effective_chunk(
                max_bytes,
                live_body_limit.or_else(|| tight_body_limit(read, session, active_target.as_ref())),
            );
            let end = paged_end(text, offset, chunk)?;
            serde_json::json!({"text":&text[offset..end], "offset":offset,
                "totalBytes":text.len(), "nextOffset":(end < text.len()).then_some(end)})
        }
    };
    serde_json::to_vec(&result).map_err(ReadToolError::Json)
}

// At most sixteen headers. Re-anchor each cut at the last retained identity,
// including the encoded cursor and JSON framing in the caller's byte cap.
fn listing_bytes(
    page: &super::MessagePage,
    messages: &[serde_json::Value],
    max_bytes: Option<usize>,
) -> Result<Vec<u8>, ReadToolError> {
    for count in (usize::from(!messages.is_empty())..=messages.len()).rev() {
        let kept = &messages[..count];
        let next = page
            .next_cursor(kept.last().and_then(|row| row["id"].as_str()))
            .map_err(|e| ReadToolError::Listing(e.into_application()))?;
        let bytes = serde_json::to_vec(&serde_json::json!({"messages":kept,"next_cursor":next}))?;
        if max_bytes.is_none_or(|cap| bytes.len() <= cap) {
            return Ok(bytes);
        }
    }
    Err(ReadToolError::ListingBudget)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_bytes_clamps_to_the_chunk_bounds() {
        assert_eq!(effective_chunk(None, None), CHUNK_BYTES);
        assert_eq!(effective_chunk(Some(100), None), MIN_CHUNK_BYTES);
        assert_eq!(effective_chunk(Some(512), None), 512);
        assert_eq!(effective_chunk(Some(1024), None), 1024);
        assert_eq!(effective_chunk(Some(8192), None), 8192);
        assert_eq!(effective_chunk(Some(100_000), None), CHUNK_BYTES);
    }

    #[test]
    fn tight_body_ceiling_caps_a_single_chunk() {
        // A 12 KiB whole-body ceiling keeps one chunk at most half of it,
        // below the default chunk, and never above a requested smaller cap.
        assert_eq!(effective_chunk(None, Some(12_288)), 6_144);
        assert_eq!(effective_chunk(Some(512), Some(12_288)), 512);
        // A ceiling at or above twice the default chunk does not bind.
        assert_eq!(effective_chunk(None, Some(40_000)), CHUNK_BYTES);
    }

    #[test]
    fn chunk_end_stays_on_utf8_boundaries_and_pages() {
        let text = "é".repeat(100); // 2 bytes per character.
        assert_eq!(chunk_end(&text, 0, 3), 2);
        assert_eq!(chunk_end(&text, 2, 4), 6);
        assert_eq!(chunk_end(&text, 198, 8192), 200);
        assert_eq!(chunk_end("abc", 0, usize::MAX), 3);
        // Paging with a small chunk reconstructs the text exactly.
        let mut offset = 0;
        let mut joined = String::new();
        while offset < text.len() {
            let end = chunk_end(&text, offset, 5);
            assert!(end > offset, "chunk made no progress");
            joined.push_str(&text[offset..end]);
            offset = end;
        }
        assert_eq!(joined, text);
    }

    #[test]
    fn durable_target_limit_never_inherits_another_targets_ceiling() -> Result<(), String> {
        let cal_a = grapt_session::notice::CalibrationTarget::new("a".repeat(64)).ok_or("cal_a")?;
        let cal_b = grapt_session::notice::CalibrationTarget::new("b".repeat(64)).ok_or("cal_b")?;
        let cal_c = grapt_session::notice::CalibrationTarget::new("c".repeat(64)).ok_or("cal_c")?;
        let durable = vec![
            grapt_session::notice::BodyLimit {
                target: cal_a.clone(),
                refused: 4_096,
                accepted: None,
                settled: true,
            },
            grapt_session::notice::BodyLimit {
                target: cal_b.clone(),
                refused: 32_768,
                accepted: None,
                settled: true,
            },
        ];
        assert_eq!(select_durable_target_limit(&durable, &cal_a), Some(4_096));
        assert_eq!(select_durable_target_limit(&durable, &cal_b), Some(32_768));
        assert_eq!(select_durable_target_limit(&durable, &cal_c), None);
        Ok(())
    }

    #[test]
    fn paged_end_never_returns_the_same_offset_while_text_remains() {
        // A 1-byte budget on a 2-byte character backs the end to the
        // offset; paging must refuse instead of looping on nextOffset.
        assert!(matches!(
            paged_end("é", 0, 1),
            Err(ReadToolError::InsufficientBudget)
        ));
        assert_eq!(paged_end("é", 0, 2).ok(), Some(2));
        assert_eq!(paged_end("é", 2, 1).ok(), Some(2));
        assert_eq!(paged_end("abc", 0, 1).ok(), Some(1));
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ReadToolError {
    #[error("history mail refused: {0}")]
    Mail(#[from] grapt_session::inbox::operation_mail::PresentedRowsError),
    #[error("history session refused: {0:?}")]
    Session(grapt_api::wire::SessionLookupApplicationError),
    #[error("history offset is outside the message or splits UTF-8")]
    OffsetOutsideText,
    #[error("history chunk budget is smaller than the next character; raise max_bytes")]
    InsufficientBudget,
    #[error("history listing cannot fit a page and cursor; raise max_bytes")]
    ListingBudget,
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
