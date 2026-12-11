use crate::dogfood::application_read::ApplicationRead;
use crate::history_coordinates::{Cursor, Direction, Order};
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine;
use grapt_api::wire::{
    MessageListQueryDto, SessionMessagesApplicationError, SessionMessagesResponseDto, WireId,
};
use grapt_types::{MessageId, SessionId};
use serde_json::{json, Value};

use crate::dogfood::ServerApplication;
mod index;
mod omitted;
mod page_bytes;
pub(crate) use omitted::OmittedItems;

#[derive(Debug)]
pub(crate) struct MessagePage {
    limit: usize,
    order: Order,
    cursor: Option<Cursor>,
}

fn invalid_cursor() -> SessionMessagesApplicationError {
    cursor_error("Invalid cursor")
}

fn cursor_error(message: &str) -> SessionMessagesApplicationError {
    match crate::dogfood::wire_dto::decode(json!({"_tag":"InvalidCursorError", "message": message}))
    {
        Ok(error) => SessionMessagesApplicationError::InvalidCursor(error),
        Err(error) => {
            SessionMessagesApplicationError::Unknown(crate::dogfood::wire_dto::unknown(error))
        }
    }
}

/// Why a history page could not be produced.
#[derive(Debug)]
pub(crate) enum PageRefusal {
    /// The cursor is well formed but names no message in this Session's
    /// history: it belongs to another Session or was never issued here. An
    /// empty page would read as "no further history", so it refuses instead.
    StaleCursor,
    RowBytes {
        id: String,
        bound: usize,
    },
    Failed(String),
}

impl From<String> for PageRefusal {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

impl PageRefusal {
    pub(crate) fn into_application(self) -> SessionMessagesApplicationError {
        match self {
            Self::StaleCursor => cursor_error(
                "Cursor does not identify a message in this Session; restart from the first page",
            ),
            Self::RowBytes { id, bound } => {
                SessionMessagesApplicationError::Unknown(crate::dogfood::wire_dto::unknown(
                    format!("History row {id} exceeds the {bound}-byte encoded page bound"),
                ))
            }
            Self::Failed(error) => {
                SessionMessagesApplicationError::Unknown(crate::dogfood::wire_dto::unknown(error))
            }
        }
    }
}

impl MessagePage {
    pub(crate) fn parse(
        query: MessageListQueryDto,
    ) -> Result<Self, SessionMessagesApplicationError> {
        let input = serde_json::to_value(query).map_err(|error| {
            SessionMessagesApplicationError::InvalidRequest(crate::dogfood::wire_dto::invalid(
                error,
            ))
        })?;
        let limit = match input.get("limit").filter(|value| !value.is_null()) {
            Some(value) => value
                .as_str()
                .and_then(|raw| raw.parse::<usize>().ok())
                .filter(|limit| (1..=200).contains(limit))
                .ok_or_else(|| {
                    SessionMessagesApplicationError::InvalidRequest(
                        crate::dogfood::wire_dto::invalid(
                            "message limit must be an integer from 1 through 200",
                        ),
                    )
                })?,
            None => 50,
        };
        let cursor = match input.get("cursor").filter(|value| !value.is_null()) {
            Some(value) => {
                if input.get("order").is_some_and(|value| !value.is_null()) {
                    return Err(invalid_cursor());
                }
                let raw = value
                    .as_str()
                    .filter(|raw| raw.len() <= 1024)
                    .ok_or_else(invalid_cursor)?;
                let bytes = URL_SAFE_NO_PAD
                    .decode(raw)
                    .or_else(|_| URL_SAFE.decode(raw))
                    .map_err(|_| invalid_cursor())?;
                Some(serde_json::from_slice::<Cursor>(&bytes).map_err(|_| invalid_cursor())?)
            }
            None => None,
        };
        let order = match &cursor {
            Some(cursor) => cursor.order,
            None => {
                if input.get("order").and_then(Value::as_str) == Some("asc") {
                    Order::Asc
                } else {
                    Order::Desc
                }
            }
        };
        Ok(Self {
            limit,
            order,
            cursor,
        })
    }

    /// The page of `rows` (ascending by sequence) this query selects. Only
    /// the selected rows are rendered, together.
    #[cfg(test)]
    fn project(
        &self,
        mut rows: Vec<IndexedRow>,
        render: impl FnMut(&[IndexedRow]) -> Result<Vec<String>, String>,
    ) -> Result<String, PageRefusal> {
        let previous = self
            .cursor
            .as_ref()
            .is_some_and(|cursor| cursor.direction == Direction::Previous);
        let ascending = (self.order == Order::Asc) != previous;
        if !ascending {
            rows.reverse();
        }
        if let Some(cursor) = &self.cursor {
            let index = rows
                .iter()
                .position(|row| row.id == cursor.id.as_inner().as_str())
                .ok_or(PageRefusal::StaleCursor)?;
            rows.drain(..=index);
        }
        rows.truncate(self.limit);
        if previous {
            rows.reverse();
        }
        self.render(&rows, render)
    }

    fn previous(&self) -> bool {
        self.cursor
            .as_ref()
            .is_some_and(|cursor| cursor.direction == Direction::Previous)
    }

    fn ascending(&self) -> bool {
        (self.order == Order::Asc) != self.previous()
    }
}

/// One public history row: where it sits, its wire id, and how it renders.
/// A page renders only the rows it selects, so a poll of a long Session
/// costs its page, not its history.
pub(crate) struct IndexedRow {
    seq: u64,
    id: String,
    source: RowSource,
}

enum RowSource {
    /// Inputs, failures and notices: small rows, rendered as they are read.
    Rendered(String),
    Assistant(Box<grapt_session::AssistantMessage>),
    Compaction(crate::history_compaction::CommittedCompaction),
}

impl IndexedRow {
    pub(crate) fn rendered(seq: u64, id: String, raw: String) -> Self {
        Self {
            seq,
            id,
            source: RowSource::Rendered(raw),
        }
    }

    /// This row's durable coordinate, which starts the range its content covers.
    pub(crate) fn seq(&self) -> u64 {
        self.seq
    }

    /// `raw`, once it is known to carry this row's id: cursors are cut from
    /// the index, so a row rendered under another id refuses.
    fn checked(&self, raw: String) -> Result<String, String> {
        let value: Value = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
        if value.get("id").and_then(Value::as_str) != Some(self.id.as_str()) {
            return Err(format!("history row {} rendered under another id", self.id));
        }
        Ok(raw)
    }
}

/// Renders the rows one read selected.
struct RowRenderer<'a, 's, 'r> {
    application: ApplicationRead<'a, 's>,
    session: &'r SessionId,
    cache_diagnostics: bool,
}

impl RowRenderer<'_, '_, '_> {
    fn page_recent(rows: &[IndexedRow]) -> crate::history_compaction::PageRecent {
        crate::history_compaction::PageRecent::new(rows.iter().filter_map(
            |row| match &row.source {
                RowSource::Compaction(committed) => Some(committed.seq),
                _ => None,
            },
        ))
    }

    /// A complete batch shares the same read-local lineage state as a byte page.
    fn render_page(&self, rows: &[IndexedRow]) -> Result<Vec<String>, String> {
        self.render_with_recent(
            rows,
            &mut Self::page_recent(rows),
            &OmittedItems::default(),
            &Self::row_ranges(rows),
            0,
        )
    }

    /// The `[from, until)` durable range each row of the page owns, in row
    /// order.
    ///
    /// The pager renders ONE row per callback, so a range computed from the
    /// callback slice would run to `u64::MAX` and every row would claim every
    /// gap after it. These bounds come from the whole page instead: a row owns
    /// its own coordinate up to the next rendered row's.
    fn row_ranges(rows: &[IndexedRow]) -> Vec<(u64, u64)> {
        // Bounds follow DURABLE SEQUENCE, then map back to response order: a
        // descending page returns 100 before 50, and taking the next row in
        // response order would give `[100, 50)` (empty) and `[50, MAX)`, so it
        // would attach a gap at 110 to the older row and report a displayed
        // row's own gap nowhere. Response order is a view of the page, never
        // its coordinates.
        let mut by_sequence = rows.iter().map(IndexedRow::seq).collect::<Vec<_>>();
        by_sequence.sort_unstable();
        let mut ranges = Vec::with_capacity(rows.len());
        for row in rows {
            let next = by_sequence
                .iter()
                .copied()
                .find(|seq| *seq > row.seq())
                .unwrap_or(u64::MAX);
            ranges.push((row.seq(), next));
        }
        ranges
    }

    fn render_with_recent(
        &self,
        rows: &[IndexedRow],
        recent: &mut crate::history_compaction::PageRecent,
        omitted: &OmittedItems,
        ranges: &[(u64, u64)],
        offset: usize,
    ) -> Result<Vec<String>, String> {
        let through = rows
            .iter()
            .filter_map(|row| match &row.source {
                RowSource::Compaction(committed) => Some(committed.seq),
                _ => None,
            })
            .max();
        let recent = through
            .map(|through| recent.through(&self.application, self.session, through))
            .transpose()?;
        // Small batches amortize lock handoffs without holding a page-sized
        // output collection or blocking the live owner for the whole page.
        let mut rendered = Vec::with_capacity(rows.len());
        for (chunk, batch) in rows
            .chunks(grapt_session::SessionHistoryStore::CALL_BATCH_SIZE)
            .enumerate()
        {
            let targets = batch
                .iter()
                .flat_map(|row| match &row.source {
                    RowSource::Assistant(message) => message
                        .content
                        .as_ref()
                        .map(|content| content.items())
                        .unwrap_or_default(),
                    _ => &[],
                })
                .filter_map(|held| match held.item.kind() {
                    grapt_types::ContentKind::Tool { call } => Some(call.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>();
            let projections = if targets.is_empty() {
                crate::continuation::ToolProjections::new()
            } else {
                let inbox = self.application.inbox();
                crate::continuation::ToolProjection::read_batches_from(
                    inbox.store(),
                    self.application.app().executor.artifacts(),
                    self.session,
                    &targets,
                )
            };
            for (index, row) in batch.iter().enumerate() {
                let raw = self
                    .render_with_tools(row, recent, &projections)
                    .map_err(|error| format!("history row {}: {error}", row.id))
                    .and_then(|raw| row.checked(raw))?;
                let range = ranges
                    .get(
                        offset
                            + chunk * grapt_session::SessionHistoryStore::CALL_BATCH_SIZE
                            + index,
                    )
                    .copied()
                    .unwrap_or((row.seq(), u64::MAX));
                rendered.push(omitted.annotate(range.0, range.1, raw)?);
            }
        }
        Ok(rendered)
    }

    fn render_with_tools(
        &self,
        row: &IndexedRow,
        recent: Option<
            &std::collections::HashMap<String, crate::history_compaction::ReportedCompaction>,
        >,
        projections: &crate::continuation::ToolProjections,
    ) -> Result<String, String> {
        match &row.source {
            RowSource::Rendered(raw) => Ok(raw.clone()),
            RowSource::Assistant(message) => self.application.assistant_json_with_tools(
                self.session,
                message,
                Some(projections),
                self.cache_diagnostics,
            ),
            RowSource::Compaction(committed) => {
                let recent = recent.ok_or("compaction recent lineage was not read")?;
                crate::history_compaction::compaction_json(
                    &self.application,
                    self.session,
                    committed,
                    recent,
                )
            }
        }
    }
}

// Display bounds for stored failure text: the message keeps the durable
// bound, the name gets a tag-sized bound of its own.
const MAX_FAILURE_MESSAGE_DISPLAY_BYTES: usize = 512;
const MAX_FAILURE_NAME_DISPLAY_BYTES: usize = 64;

/// Untrusted stored text, made safe for a screen: byte-capped on a char
/// boundary, then every non-printable char replaced by its `\u{hex}`
/// escape. The escape form keeps the output ONE line and free of ESC,
/// newline and control bytes — a tag that carried a terminal escape cannot
/// re-inject it.
fn is_terminal_printable(ch: char) -> bool {
    let code = ch as u32;
    // ASCII control chars (newline, ESC included), DEL and the C1 block are
    // terminal machinery, not text: an unescaped one of them could steer a
    // screen. The two Unicode separator chars break lines in most renderers.
    code >= 0x20
        && code != 0x7f
        && !((0x80..=0x9f).contains(&code))
        && code != 0x2028
        && code != 0x2029
}

pub(crate) fn display_safe(raw: &str, raw_cap_bytes: usize) -> String {
    let mut end = raw.len().min(raw_cap_bytes);
    while !raw.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::new();
    for ch in raw[..end].chars() {
        if is_terminal_printable(ch) {
            out.push(ch);
        } else {
            out.push_str(&format!("\\u{{{:x}}}", ch as u32));
        }
    }
    out
}

// Encode through the declared DTO: the public union requires its discriminant
// first. A serde_json::Value sorts id before type and makes old failures unreadable.
//
// The stored name and message are UNTRUSTED text: rows this build wrote carry
// the known vocabulary and render byte-identically to before; a row a later
// build wrote renders its stored name, so a future class reads as one.
fn failure_message(
    id: &str,
    created: i64,
    failure: &grapt_session::execution::PublicFailure,
) -> Result<String, String> {
    let message = display_safe(&failure.message, MAX_FAILURE_MESSAGE_DISPLAY_BYTES);
    let text = if failure.is_known_name() {
        format!("Execution failed: {message}")
    } else {
        format!(
            "Execution failed ({}): {message}",
            display_safe(&failure.name, MAX_FAILURE_NAME_DISPLAY_BYTES)
        )
    };
    let mut metadata = json!({"executionFailure": true});
    if let Some(kind) = grapt_types::money::UsdBudgetFailureKind::from_failure_name(&failure.name) {
        metadata["budgetOutcome"] = json!({"kind": kind.wire_name(), "message": message});
    }
    let message: grapt_api::wire::SessionMessageSystemDto =
        crate::dogfood::wire_dto::decode(json!({
            "type": "system",
            "id": id,
            "metadata": metadata,
            "time": {"created": created},
            "text": text,
        }))?;
    serde_json::to_string(&message).map_err(|error| error.to_string())
}

/// Why a direct shell command has no public row.
#[derive(Debug, thiserror::Error)]
enum ShellRowError {
    #[error("shell output size is out of range: {0}")]
    Size(#[from] std::num::TryFromIntError),
    #[error("shell row does not match its contract: {0}")]
    Contract(String),
    #[error("shell row could not be encoded: {0}")]
    Encode(#[from] serde_json::Error),
}

/// The public row for one direct shell command. One with no end reads as
/// running. The frozen status has no member for a command that never ran or
/// whose result was lost: those read as `killed`, say so in their output,
/// and name the real outcome in `metadata.outcome`.
fn shell_message(record: &grapt_session::shell::ShellRecord) -> Result<String, ShellRowError> {
    use grapt_session::shell::ShellStatus;
    let mut row = json!({
        "type": "shell",
        "id": record.message.as_str(),
        "time": {"created": record.started.created_ms},
        "shellID": record.shell,
        "command": record.command,
        "status": "running",
    });
    if let Some(ended) = &record.ended {
        let result = &ended.result;
        row["time"]["completed"] = json!(ended.position.created_ms);
        let (status, outcome, explained) = match result.status {
            ShellStatus::Exited => ("exited", None, None),
            ShellStatus::Timeout => ("timeout", None, None),
            ShellStatus::Killed => ("killed", None, None),
            ShellStatus::Refused => (
                "killed",
                Some("refused"),
                Some("Refused; the command did not run"),
            ),
            ShellStatus::Lost => (
                "killed",
                Some("lost"),
                Some("The command's result could not be read"),
            ),
        };
        row["status"] = json!(status);
        if let Some(exit) = result.exit {
            row["exit"] = json!(exit);
        }
        match (outcome, &result.detail) {
            (Some(outcome), detail) => {
                row["metadata"] = json!({"outcome": outcome, "detail": detail});
            }
            // The shell owner's own notes, kept apart from the command's output.
            (None, Some(notes)) => row["metadata"] = json!({"notes": notes}),
            (None, None) => {}
        }
        let output = match (&result.output, explained) {
            (Some(output), _) => Some((output.text.clone(), output.size, output.truncated)),
            (None, Some(explained)) => {
                let text = match &result.detail {
                    Some(detail) => format!("{explained}: {detail}"),
                    None => format!("{explained}."),
                };
                let size = u64::try_from(text.len())?;
                Some((text, size, false))
            }
            (None, None) => None,
        };
        if let Some((text, size, truncated)) = output {
            // The kept output is the tail: its cursor is where it starts.
            let cursor = size.saturating_sub(u64::try_from(text.len())?);
            row["output"] =
                json!({"output": text, "cursor": cursor, "size": size, "truncated": truncated});
        }
    }
    let message: grapt_api::wire::SessionMessageShellDto =
        crate::dogfood::wire_dto::decode(row).map_err(ShellRowError::Contract)?;
    Ok(serde_json::to_string(&message)?)
}

/// A public row for a selected message whose content could not be read.
///
/// The index selected this identity from its durable coordinate,
/// so the message exists and the page must keep its position: refusing would
/// hide every other message on the page because of one. It is rendered as a
/// system row carrying the durable coordinate, never as the user's or the
/// model's words, and its metadata marks it as an unreadable item.
fn unreadable_message_row(id: &str, seq: u64) -> Result<String, String> {
    let message: grapt_api::wire::SessionMessageSystemDto = crate::dogfood::wire_dto::decode(
        json!({
            "type": "system",
            "id": id,
            "metadata": {"unreadableMessage": true, "seq": seq},
            "time": {"created": 0},
            "text": "This message could not be read from the Session store. The rest of the conversation is intact.",
        }),
    )?;
    serde_json::to_string(&message).map_err(|error| error.to_string())
}

pub(crate) fn messages_get(
    application: &ApplicationRead<'_, '_>,
    session: &SessionId,
    query: MessageListQueryDto,
    view: grapt_api::wire::MessageListView,
) -> Result<SessionMessagesResponseDto, SessionMessagesApplicationError> {
    let page = MessagePage::parse(query)?;
    let result = History::from_read(*application)
        .history_json(session, &page, view)
        .and_then(|raw| {
            serde_json::from_str::<SessionMessagesResponseDto>(&raw)
                .map_err(|error| PageRefusal::Failed(error.to_string()))
        });
    result.map_err(|error| {
        if application.get_record(session).is_err() {
            SessionMessagesApplicationError::SessionNotFound(crate::dogfood::wire_dto::not_found(
                session,
            ))
        } else {
            error.into_application()
        }
    })
}

pub(crate) fn message_get(
    application: &ApplicationRead<'_, '_>,
    session: &SessionId,
    message: &MessageId,
) -> Result<
    grapt_api::wire::SessionMessageResponseDto,
    grapt_api::wire::SessionMessageApplicationError,
> {
    use grapt_api::wire::{SessionLookupApplicationError, SessionMessageApplicationError as Error};
    crate::dogfood::context::require_readable_session(application, session).map_err(|error| {
        match error {
            SessionLookupApplicationError::InvalidRequest(error) => Error::InvalidRequest(error),
            SessionLookupApplicationError::SessionNotFound(error) => Error::SessionNotFound(error),
            SessionLookupApplicationError::Unavailable => Error::Unavailable,
        }
    })?;
    match History::from_read(*application)
        .message_json(session, message)
        .map_err(|error| Error::Unknown(crate::dogfood::wire_dto::unknown(error)))?
    {
        Some(raw) => {
            let value: grapt_api::wire::SessionMessageResponseDto = serde_json::from_str(&raw)
                .map_err(|error| Error::Unknown(crate::dogfood::wire_dto::unknown(error)))?;
            let limits = grapt_api::wire::WireLimits::production()
                .map_err(|error| Error::Unknown(crate::dogfood::wire_dto::unknown(error)))?;
            match grapt_api::wire::encode_page(&value, limits) {
                Ok(_) => Ok(value),
                Err(grapt_api::wire::DtoCodecError::PageBytes) => {
                    Err(Error::Unknown(crate::dogfood::wire_dto::unknown(format!(
                        "History row {message} exceeds the {}-byte encoded page bound",
                        limits.receipt().page_bytes
                    ))))
                }
                Err(error) => Err(Error::Unknown(crate::dogfood::wire_dto::unknown(error))),
            }
        }
        None => {
            let error = crate::dogfood::wire_dto::decode(json!({
                "_tag":"MessageNotFoundError", "sessionID":session.as_str(),
                "messageID":message.as_str(), "message":format!("Message not found: {}",message.as_str()),
            })).map_err(|error| Error::Unknown(crate::dogfood::wire_dto::unknown(error)))?;
            Err(Error::MessageNotFound(error))
        }
    }
}

/// A read projection over one application or its pooled read lease.
pub(crate) struct History<'a, 's> {
    application: ApplicationRead<'a, 's>,
}

impl<'a, 's> History<'a, 's> {
    pub(crate) fn from_read(application: ApplicationRead<'a, 's>) -> Self {
        Self { application }
    }

    /// Rows stay in the internal (strict) form through the page
    /// pipeline: strict parsers touch every row after this point.
    /// The frozen string wire form is produced exactly once, by the
    /// final DTO serialization.
    pub(crate) fn history_json(
        &self,
        session: &SessionId,
        page: &MessagePage,
        view: grapt_api::wire::MessageListView,
    ) -> Result<String, PageRefusal> {
        self.history_page(session, page, view, |page, rows, render| {
            page.render(rows, render)
        })
    }

    /// The same page as [`Self::history_json`], typed for the session
    /// snapshot: the rows and cursor its bound already decided, never re-read.
    pub(crate) fn history_typed(
        &self,
        session: &SessionId,
        page: &MessagePage,
        view: grapt_api::wire::MessageListView,
    ) -> Result<
        (
            Vec<grapt_api::wire::SessionMessageInfoDto>,
            grapt_api::wire::SessionMessagesResponseDtoCursor,
        ),
        PageRefusal,
    > {
        self.history_page(session, page, view, |page, rows, render| {
            page.render_typed(rows, render)
        })
    }

    /// One page's rows and renderer, handed to the page encoder `finish`.
    fn history_page<T>(
        &self,
        session: &SessionId,
        page: &MessagePage,
        view: grapt_api::wire::MessageListView,
        finish: impl FnOnce(
            &MessagePage,
            &[IndexedRow],
            &mut dyn FnMut(&[IndexedRow]) -> Result<Vec<String>, String>,
        ) -> Result<T, PageRefusal>,
    ) -> Result<T, PageRefusal> {
        self.application.verify_session_carry_for_read(session)?;
        let (rows, omissions) = self.public_page(session, page)?;
        let skipped = grapt_session::notice::skipped_kinds(
            self.application.inbox().store().connection(),
            session,
        )
        .map_err(|error| error.to_string())?;
        crate::history_notices::append(
            session,
            grapt_session::notice::NoticeRead {
                skipped,
                ..Default::default()
            },
            &mut Vec::new(),
        )?;
        let mut renderer = self.row_renderer(session);
        renderer.cache_diagnostics = view == grapt_api::wire::MessageListView::LiveCache;
        let mut recent = RowRenderer::page_recent(&rows);
        // Each unreadable owned item is reported on the row whose durable range
        // contains it, as data in that row's metadata. Nothing rewrites a user's
        // words or an assistant's content, and nothing adds a row: the page's
        // cursor contract stays exactly one rendered row per indexed row.
        crate::history_notices::log_omissions(session, &omissions);
        let omitted = crate::history::OmittedItems::new(omissions);
        // The pager renders one row per callback, so the ranges come from the
        // whole page and the callback's row is located within it by identity.
        // Both page encoders (legacy JSON and the snapshot's typed rows) take
        // this one callback, so they render the same omission metadata.
        let ranges = RowRenderer::row_ranges(&rows);
        let located = rows
            .iter()
            .enumerate()
            .map(|(index, row)| (row.seq(), index))
            .collect::<std::collections::BTreeMap<_, _>>();
        finish(page, &rows, &mut |rows| {
            let offset = rows
                .first()
                .and_then(|row| located.get(&row.seq()).copied())
                .unwrap_or(0);
            renderer.render_with_recent(rows, &mut recent, &omitted, &ranges, offset)
        })
    }

    pub(crate) fn message_json(
        &self,
        session: &SessionId,
        message: &MessageId,
    ) -> Result<Option<String>, String> {
        let Some(row) = self.public_message(session, message)? else {
            return Ok(None);
        };
        let (_, raw) = page_bytes::readable_row(
            &row,
            self.row_renderer(session)
                .render_page(std::slice::from_ref(&row)),
        )?;
        Ok(Some(format!("{{\"data\":{raw}}}")))
    }

    /// One rendered page and the identity of its final row, if it has rows.
    fn rendered_page(
        &self,
        session: &SessionId,
        page: &MessagePage,
    ) -> Result<(Vec<String>, Option<String>), String> {
        let (rows, _) = self
            .public_page(session, page)
            .map_err(|error| format!("{error:?}"))?;
        let Some(last) = rows.last().map(|row| row.id.clone()) else {
            return Ok((Vec::new(), None));
        };
        Ok((self.row_renderer(session).render_page(&rows)?, Some(last)))
    }

    fn row_renderer<'r>(&self, session: &'r SessionId) -> RowRenderer<'a, 's, 'r> {
        RowRenderer {
            application: self.application,
            session,
            cache_diagnostics: false,
        }
    }

    fn promoted_user_row_at(
        &self,
        session: &SessionId,
        sequence: u64,
        coordinates: grapt_session::inbox::AdmissionCoordinates,
    ) -> Result<IndexedRow, String> {
        let inbox = self.application.inbox();
        let sequence = grapt_types::EventSeq::new(sequence);
        let promoted = inbox
            .promoted_message_at(session, sequence)
            .map_err(|error| error.to_string())?
            .ok_or("selected promoted input is absent")?;
        let input = promoted.input;
        let id = serde_json::to_string(input.as_str()).map_err(|error| error.to_string())?;
        let text = serde_json::to_string(&promoted.text).map_err(|error| error.to_string())?;
        let encoded = match promoted.kind {
            grapt_session::inbox::PromotedInputKind::User => {
                let metadata = promoted
                    .metadata
                    .filter(|value| {
                        value.get("origin").and_then(Value::as_str) == Some("seat-startup")
                    })
                    .map(|_| json!({"origin":"seat-startup"}))
                    .map(|value| serde_json::to_string(&value))
                    .transpose()
                    .map_err(|error| error.to_string())?
                    .map(|value| format!(",\"metadata\":{value}"))
                    .unwrap_or_default();
                format!(
                    "{{\"type\":\"user\",\"id\":{id}{metadata},\"time\":{{\"created\":{}.0}},\"text\":{text}}}",
                    coordinates.created_ms
                )
            }
            grapt_session::inbox::PromotedInputKind::Synthetic => {
                let metadata = promoted
                    .metadata
                    .map(crate::dogfood::input_metadata::public_metadata)
                    .map(|value| serde_json::to_string(&value))
                    .transpose()
                    .map_err(|error| error.to_string())?
                    .map(|value| format!(",\"metadata\":{value}"))
                    .unwrap_or_default();
                let description = promoted
                    .description
                    .map(|value| serde_json::to_string(&value))
                    .transpose()
                    .map_err(|error| error.to_string())?
                    .map(|value| format!(",\"description\":{value}"))
                    .unwrap_or_default();
                format!(
                    "{{\"type\":\"synthetic\",\"id\":{id}{metadata},\"time\":{{\"created\":{}.0}},\"text\":{text}{description}}}",
                    coordinates.created_ms
                )
            }
        };
        Ok(IndexedRow::rendered(
            promoted.seq,
            input.as_str().to_owned(),
            encoded,
        ))
    }
}

impl ServerApplication {
    /// Visit public history in bounded pages. Consumers retain their own total
    /// item/byte limits instead of materializing a lifetime transcript first.
    /// Each page is read and rendered on its own read, which ends before
    /// `visit` runs, so no read transaction spans the walk.
    pub(crate) fn visit_history_rows<E: Send + 'static>(
        &self,
        session: &SessionId,
        read_error: impl Fn(String) -> E,
        mut visit: impl FnMut(String) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut after: Option<String> = None;
        loop {
            let (owner, from) = (session.clone(), after.take());
            let (rendered, last) = self
                .read_blocking(
                    move |reader| {
                        let cursor = match from {
                            Some(last) => Some(Cursor {
                                id: WireId::parse(last).ok_or("history identity")?,
                                order: Order::Asc,
                                direction: Direction::Next,
                            }),
                            None => None,
                        };
                        let page = MessagePage {
                            limit: 128,
                            order: Order::Asc,
                            cursor,
                        };
                        History::from_read(*reader).rendered_page(&owner, &page)
                    },
                    |detail| detail,
                )
                .map_err(&read_error)?;
            let Some(last) = last else {
                return Ok(());
            };
            for raw in rendered {
                visit(raw)?;
            }
            after = Some(last);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A row the index already rendered.
    fn ready(row: &IndexedRow) -> Result<String, String> {
        match &row.source {
            RowSource::Rendered(raw) => Ok(raw.clone()),
            _ => Err(format!("row {} is not rendered", row.id)),
        }
    }

    #[test]
    fn failure_message_roundtrips_through_public_message_page() -> Result<(), String> {
        let row = failure_message(
            "msg_failure_wire",
            123,
            &grapt_session::execution::Failure::Generic.public(),
        )?;
        let page = MessagePage {
            limit: 10,
            order: Order::Desc,
            cursor: None,
        };
        let raw = page
            .project(
                vec![IndexedRow::rendered(
                    2,
                    "msg_failure_wire".into(),
                    row.clone(),
                )],
                |rows| rows.iter().map(ready).collect(),
            )
            .map_err(|error| format!("{error:?}"))?;
        let decoded = serde_json::from_str::<grapt_api::wire::SessionMessagesResponseDto>(&raw)
            .map_err(|error| format!("failure history rejected by public DTO: {error}"))?;
        let output = serde_json::to_value(decoded).map_err(|error| error.to_string())?;
        assert_eq!(output["data"][0]["id"], "msg_failure_wire");
        assert_eq!(output["data"][0]["type"], "system");
        assert_eq!(output["data"][0]["metadata"]["executionFailure"], true);
        assert_eq!(output["data"][0]["time"]["created"], 123.0);
        let reordered: Value = serde_json::from_str(&row).map_err(|error| error.to_string())?;
        assert!(
            serde_json::from_str::<grapt_api::wire::SessionMessageInfoDto>(&reordered.to_string())
                .is_err(),
            "public tag-first decoder guard was not reached"
        );
        Ok(())
    }

    #[test]
    fn retained_message_order_and_bidirectional_cursors_preserve_the_timeline(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let rows = || {
            (0..5)
                .map(|i| {
                    let id = format!("msg_{i}");
                    let raw = format!(
                        r#"{{"type":"user","id":"{id}","time":{{"created":0.0}},"text":"row"}}"#
                    );
                    IndexedRow::rendered(i, id, raw)
                })
                .collect::<Vec<_>>()
        };
        let page = |input| -> Result<Value, String> {
            let query = crate::dogfood::wire_dto::decode(input)?;
            let page = MessagePage::parse(query).map_err(|error| format!("{error:?}"))?;
            let raw = page
                .project(rows(), |rows| rows.iter().map(ready).collect())
                .map_err(|error| format!("{error:?}"))?;
            let mut value: Value = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
            for row in value["data"].as_array_mut().ok_or("data")? {
                let id = row["id"].clone();
                *row = json!({"id":id});
            }
            Ok(value)
        };
        let first = page(json!({"limit":"2"}))?;
        assert_eq!(first["data"], json!([{"id":"msg_4"},{"id":"msg_3"}]));
        let next = page(json!({"limit":"2","cursor":first["cursor"]["next"]}))?;
        assert_eq!(next["data"], json!([{"id":"msg_2"},{"id":"msg_1"}]));
        let prior = page(json!({"limit":"2","cursor":next["cursor"]["previous"]}))?;
        assert_eq!(prior["data"], first["data"]);
        let asc = page(json!({"limit":"2","order":"asc"}))?;
        assert_eq!(asc["data"], json!([{"id":"msg_0"},{"id":"msg_1"}]));
        let next_asc = page(json!({"limit":"2","cursor":asc["cursor"]["next"]}))?;
        assert_eq!(next_asc["data"], json!([{"id":"msg_2"},{"id":"msg_3"}]));
        assert!(page(json!({"order":"asc","cursor":first["cursor"]["next"]})).is_err());
        assert!(page(json!({"cursor":"not-json"})).is_err());
        assert!(page(json!({"limit":"201"})).is_err());
        assert!(page(json!({"limit":"0"})).is_err());
        let foreign =
            URL_SAFE_NO_PAD.encode(br#"{"id":"msg_foreign","order":"desc","direction":"next"}"#);
        let stale = page(json!({"cursor":foreign}));
        assert!(
            stale
                .as_ref()
                .is_err_and(|error| error.contains("StaleCursor")),
            "a cursor naming no message in this Session returned a page: {stale:?}"
        );
        Ok(())
    }

    /// W5: untrusted stored text is made safe for a screen — every terminal
    /// control char is escaped, the result is one printable line, and the
    /// byte cap holds on a char boundary.
    #[test]
    fn display_safe_escapes_terminal_machinery_and_caps_on_char_boundaries() {
        let raw = "boom\u{1b}[31m\nsecond\u{9f}line";
        let out = display_safe(raw, 512);
        assert_eq!(
            out, "boom\\u{1b}[31m\\u{a}second\\u{9f}line",
            "each control char becomes its named escape"
        );
        assert!(
            out.chars().all(is_terminal_printable),
            "no terminal machinery survives: {out:?}"
        );
        assert_eq!(
            display_safe("k".repeat(200).as_str(), 64),
            "k".repeat(64),
            "the cap counts bytes"
        );
        let wide = "\u{4e2d}".repeat(40);
        assert_eq!(
            display_safe(&wide, 64),
            "\u{4e2d}".repeat(21),
            "the cap never splits a char"
        );
    }

    /// W5: a row a later build wrote renders its STORED name, so a future
    /// class reads as one; a row this build wrote keeps its byte-identical
    /// rendering.
    #[test]
    fn failure_message_renders_a_future_name_and_keeps_known_rows_identical() -> Result<(), String>
    {
        let future = grapt_session::execution::PublicFailure {
            name: "ProviderQuotaExhausted".to_owned(),
            message: "the future build's own wording".to_owned(),
        };
        let row = failure_message("msg_future_name", 456, &future)?;
        let value: Value = serde_json::from_str(&row).map_err(|error| error.to_string())?;
        assert_eq!(
            value["text"],
            "Execution failed (ProviderQuotaExhausted): the future build's own wording",
            "the stored name is rendered, so the user sees a future class as one"
        );

        let known = grapt_session::execution::Failure::Generic.public();
        let row = failure_message("msg_known_name", 789, &known)?;
        let value: Value = serde_json::from_str(&row).map_err(|error| error.to_string())?;
        assert_eq!(
            value["text"],
            "Execution failed: The execution stopped before completing. Inspect the Session before retrying.",
            "a known row keeps its byte-identical rendering, name and all"
        );
        Ok(())
    }

    #[test]
    fn a_shell_row_with_the_longest_control_byte_detail_decodes() -> Result<(), String> {
        use grapt_session::shell::{
            ShellEnded, ShellRecord, ShellResult, ShellStatus, MAX_DETAIL_BYTES,
        };
        use grapt_session::CommittedPosition;
        let position = |seq: u64| -> Result<CommittedPosition, String> {
            Ok(CommittedPosition {
                event: format!("evt_shell_{seq}")
                    .parse()
                    .map_err(|error| format!("{error:?}"))?,
                seq,
                created_ms: 1,
            })
        };
        // The most control bytes a stored detail may hold: each encodes to six.
        let detail = "\u{1}".repeat(MAX_DETAIL_BYTES / 6);
        // A refusal's detail is its outcome's; a timeout's is the service's note.
        for (status, key) in [
            (ShellStatus::Refused, "detail"),
            (ShellStatus::Timeout, "notes"),
        ] {
            let record = ShellRecord {
                started: position(1)?,
                shell: "sh_noisy".into(),
                message: "msg_shell_noisy"
                    .parse()
                    .map_err(|error| format!("{error:?}"))?,
                command: "noisy".into(),
                ended: Some(ShellEnded {
                    position: position(2)?,
                    result: ShellResult {
                        status,
                        exit: None,
                        output: None,
                        detail: Some(detail.clone()),
                    },
                }),
            };
            let row = shell_message(&record).map_err(|error| error.to_string())?;
            let decoded: grapt_api::wire::SessionMessageShellDto =
                serde_json::from_str(&row).map_err(|error| error.to_string())?;
            let metadata = serde_json::to_value(&decoded).map_err(|error| error.to_string())?;
            assert_eq!(metadata["metadata"][key], detail.as_str(), "{status:?}");
        }
        Ok(())
    }
}
