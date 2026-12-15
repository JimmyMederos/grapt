//! The public `recent` value for committed session compactions.
//!
//! Transcription of the frozen oracle (the oracle's `compaction.ts`
//! and util/token.ts at the pinned freeze point; the corpus generator
//! re-verifies both blobs byte-for-byte before it writes expected values):
//! the conversation is the serialized promoted inputs and assistant
//! messages of the window the deterministic retained selection bounds,
//! step N reading [selection(N-1).from, selection(N).source_head]; the
//! estimate rounds UTF-16 units over four, floored at zero; the walk keeps
//! the final entries under the keep budget, always keeps the last entry,
//! and breaks on a strict over-bound; the split pulls back until the
//! recent half opens on a user entry; a walk to the front splits at the
//! latest user entry past the front; the halves join with blank lines;
//! and the published value is the recent half, empty only on the
//! summarize-recent branch (no previous recent and no head).
//!
//! Admitted non-parity against the oracle:
//! - User file-attachment lines and the system, skill and shell message
//!   types have no product representation and project to nothing.
//! - Opaque content items keep their fold position but serialize to no
//!   oracle line.
//! - Bound and corruption evidence is refused with typed product errors
//!   instead of the oracle undefined behavior: the 65_536-row compaction
//!   window, the 8 MiB materialization budget
//!   (labels and separators charged before the fetch), the 256-byte
//!   identity read bound on DB-controlled identity text, negative
//!   sequences, a duplicate or orphan terminal, a terminal that does not
//!   follow its call, and a descriptor that does not bind its committed
//!   lineage.
//! - A window past the 8 MiB budget is read from the earliest promoted user
//!   input between exchanges that fits it (SC-REL-10). The published value
//!   is the one the whole window would give, because the walk stops after
//!   that start; when the walk would reach it, the refusal stands.
//! - The published value must fit the 256 KiB DTO string bound. Past it,
//!   its oldest text is dropped behind a visible marker rather than failing
//!   the compaction; the conversation itself is internal text, bounded by
//!   the 8 MiB materialization budget only.

use std::collections::{HashMap, HashSet};

use grapt_session::inbox::Inbox;
use grapt_session::SessionHistoryStore;
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::write::EventStore;
use grapt_types::protocol::{utf16_fits_dto_string, MAX_DTO_STRING_BYTES, MAX_PROMPT_TEXT_BYTES};
use grapt_types::{ContentKind, EventSeq, SessionId, ToolCallId};

use super::artifact_reads::{self, read_text as read_artifact_text};
use super::retained::{Selection, MAX_SELECTION_BYTES};
use super::rows::{BoundedWindow, StoredCall, StoredOutput, MAX_CONTEXT_BYTES, MAX_CONTEXT_ITEMS};

/// The oracle DEFAULT_KEEP_TOKENS.
const KEEP_TOKENS: u64 = 8_000;
/// The oracle TOOL_OUTPUT_MAX_CHARS, counted in UTF-16 units.
pub const TOOL_OUTPUT_MAX_UNITS: usize = 2_000;
/// Durable rows one compaction window may read before refusing.
///
/// Compaction must read past the 50_000-row page fold to recover from its
/// structural limit. The 65_536-row ceiling bounds fixed per-row overhead
/// to roughly 10 MiB; row data retains the separate projection byte budget.
pub const MAX_RECENT_WINDOW_ROWS: usize = 65_536;
/// The projection's own read budget (SC-COMPACT-02), charged before any
/// fetch across every projected family and by the window's raw-history fold.
///
/// A structural compaction fires once the request past the retained cut
/// reaches [`MAX_CONTEXT_BYTES`], and the compactor projects that window
/// through the crossing row. Charged against the request's own bound, a
/// crossing carried by promoted inputs always refused, and automatic
/// compaction paused. This budget holds that crossing: a window whose
/// request fit the bound, one more input at the prompt cap, and the
/// projection's framing on every entry the fitting request could carry.
/// A larger window retries from a later complete exchange (SC-REL-10);
/// it still refuses when the public recent value would depend on unread rows.
pub const MAX_RECENT_MATERIALIZATION_BYTES: usize = 2 * MAX_CONTEXT_BYTES;
const _: () = assert!(
    MAX_CONTEXT_BYTES
        + MAX_PROMPT_TEXT_BYTES
        + (MAX_CONTEXT_ITEMS + 1) * (2 * MAX_RECENT_ID_BYTES + SYNTHETIC_LABEL.len() + 2)
        <= MAX_RECENT_MATERIALIZATION_BYTES
);
/// A descriptor larger than this is corruption, not a value.
const MAX_DESCRIPTOR_BYTES: usize = 1024 * 1024;
/// The explicit read bound for DB-controlled identity text on this path:
/// a message or compaction event identity is unconstrained SQLite TEXT, so
/// the read must bound it itself. A resource bound, not an identity law -
/// an oversized value is refused, never truncated.
pub const MAX_RECENT_ID_BYTES: usize = 256;

/// The serialized line labels, verbatim from the oracle. Every label is
/// ASCII, so its byte length is its UTF-16 unit count. The tool labels
/// also price the bounded reads the tool-history owner performs before a
/// fetch.
pub const USER_LABEL: &str = "[User]: ";
pub const SYNTHETIC_LABEL: &str = "[Synthetic context]: ";
pub const ASSISTANT_LABEL: &str = "[Assistant]: ";
pub const REASONING_LABEL: &str = "[Assistant reasoning]: ";
pub const TOOL_CALL_LABEL: &str = "[Assistant tool call]: ";
pub const TOOL_RESULT_LABEL: &str = "[Tool result]: ";
pub const TOOL_ERROR_LABEL: &str = "[Tool error]: ";

/// The worst UTF-8 length of a unit-truncated tool result: the 2_000 cut
/// units at at most three bytes apiece, the lone high surrogate the cut
/// may leave at four, and the 12-unit marker.
pub const MAX_TRUNCATED_RESULT_BYTES: usize = 1_999 * 3 + 4 + 12;

/// Token.estimate: Math.max(0, Math.round(utf16 units / 4)).
pub fn estimate_tokens(units: &[u16]) -> u64 {
    let units = u64::try_from(units.len()).unwrap_or(u64::MAX);
    (units.saturating_add(2)) / 4
}

/// The oracle tool-result truncation: verbatim at or under the bound,
/// otherwise the first 2_000 UTF-16 units plus the newline marker. The
/// cut is unit-exact like the oracle's slice: a surrogate pair may be
/// split, leaving a lone high surrogate at the cut.
pub fn truncate_tool_output_units(units: &[u16]) -> Vec<u16> {
    if units.len() <= TOOL_OUTPUT_MAX_UNITS {
        return units.to_vec();
    }
    let mut kept = units[..TOOL_OUTPUT_MAX_UNITS].to_vec();
    kept.extend("\n[truncated]".encode_utf16());
    kept
}

/// One assistant part, in the message ordinal order.
#[derive(Debug)]
pub enum Part {
    Text(Vec<u16>),
    Reasoning(Vec<u16>),
    Tool {
        name: String,
        input: String,
        result: Option<Vec<u16>>,
        error: Option<String>,
    },
}

/// The oracle assistant-message serialize: the part lines joined with
/// single newlines. None is the oracle falsy serialize, which the
/// conversation drops.
pub fn serialize_assistant(parts: &[Part]) -> Option<Vec<u16>> {
    let labeled = |label: &str, text: &[u16]| -> Vec<u16> {
        let mut line = label.encode_utf16().collect::<Vec<u16>>();
        line.extend_from_slice(text);
        line
    };
    let mut lines: Vec<Vec<u16>> = Vec::with_capacity(parts.len().saturating_mul(2));
    for part in parts {
        match part {
            Part::Text(text) => lines.push(labeled(ASSISTANT_LABEL, text)),
            Part::Reasoning(text) if text.is_empty() => {}
            Part::Reasoning(text) => lines.push(labeled(REASONING_LABEL, text)),
            Part::Tool {
                name,
                input,
                result,
                error,
            } => {
                let mut line = TOOL_CALL_LABEL.encode_utf16().collect::<Vec<u16>>();
                line.extend(name.encode_utf16());
                line.push(b'(' as u16);
                line.extend(input.encode_utf16());
                line.push(b')' as u16);
                lines.push(line);
                if let Some(error) = error {
                    let mut line = TOOL_ERROR_LABEL.encode_utf16().collect::<Vec<u16>>();
                    line.extend(error.encode_utf16());
                    lines.push(line);
                } else if let Some(result) = result {
                    let mut line = TOOL_RESULT_LABEL.encode_utf16().collect::<Vec<u16>>();
                    line.extend(truncate_tool_output_units(result));
                    lines.push(line);
                }
            }
        }
    }
    if lines.is_empty() {
        return None;
    }
    let mut entry: Vec<u16> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            entry.push(0x0A);
        }
        entry.extend_from_slice(line);
    }
    Some(entry)
}

/// One serialized conversation entry, in durable sequence order.
#[derive(Debug)]
pub struct ConversationEntry {
    pub seq: u64,
    /// True only for a user promoted input: a synthetic context entry is
    /// not a pullback anchor, matching the oracle type check.
    pub user: bool,
    /// UTF-16 units, bounded by the materialization budget, not by the DTO
    /// string bound: only the published recent value is a public string.
    pub text: Vec<u16>,
}

/// The head, recent half, and published value produced by [`select_recent`].
/// The head is discarded material and the halves are internal: only `public`
/// must fit the DTO string bound.
#[derive(Debug, PartialEq, Eq)]
pub struct SelectedRecent {
    pub head: Vec<u16>,
    pub recent: Vec<u16>,
    pub public: Vec<u16>,
}

/// select plus planContent.recent: the walk, the pullback, the
/// latest-user rule and the summarize-recent branch. Returns the head,
/// the recent half, and the public value the compaction publishes. The
/// head is discarded material and the halves are internal: only the
/// public value must fit the DTO string bound.
pub fn select_recent(
    entries: &[ConversationEntry],
    keep_tokens: u64,
    previous_recent: &[u16],
) -> Result<SelectedRecent, RecentProjectionError> {
    if entries.is_empty() {
        return Err(RecentProjectionError::EmptyConversation);
    }
    let mut split = walk_split(entries, keep_tokens);
    if split == 0 {
        if let Some(latest) = entries.iter().rposition(|entry| entry.user) {
            if latest > 0 {
                split = latest;
            }
        }
    }
    let head = join_entry_units(&entries[..split]);
    let recent = join_entry_units(&entries[split..]);
    let public = if previous_recent.is_empty() && head.is_empty() {
        Vec::new()
    } else {
        publish(&recent)?
    };
    Ok(SelectedRecent {
        head,
        recent,
        public,
    })
}

/// The walk and the pullback, before the latest-user rule.
fn walk_split(entries: &[ConversationEntry], keep_tokens: u64) -> usize {
    let mut total = 0u64;
    let mut split = entries.len();
    for (index, entry) in entries.iter().enumerate().rev() {
        let next = total.saturating_add(estimate_tokens(&entry.text));
        if split < entries.len() && next > keep_tokens {
            break;
        }
        total = next;
        split = index;
    }
    while split > 0 {
        match entries.get(split) {
            Some(entry) if entry.user => break,
            Some(_) => split -= 1,
            None => break,
        }
    }
    split
}

/// The marker that opens a published recent value whose oldest text was
/// dropped to fit the DTO string bound.
pub const RECENT_CLIPPED_MARKER: &str = "[Earlier recent context truncated]\n";

/// The published recent value. The keep budget is soft (the last entry is
/// always kept, and the split pulls back to a user entry), so the recent
/// half can outgrow the DTO string bound; compaction never fails on it.
/// Past the bound, the OLDEST text is dropped behind
/// the marker so the latest turns survive. A surrogate pair is never split.
fn publish(recent: &[u16]) -> Result<Vec<u16>, RecentProjectionError> {
    if utf16_fits_dto_string(recent) {
        return Ok(recent.to_vec());
    }
    let marker: Vec<u16> = RECENT_CLIPPED_MARKER.encode_utf16().collect();
    // The DTO string measure: a pair or a lone surrogate is four bytes.
    let budget = MAX_DTO_STRING_BYTES.saturating_sub(RECENT_CLIPPED_MARKER.len());
    let mut used = 0usize;
    let mut start = recent.len();
    while start > 0 {
        let unit = recent[start - 1];
        let pair = (0xDC00..=0xDFFF).contains(&unit)
            && start >= 2
            && (0xD800..=0xDBFF).contains(&recent[start - 2]);
        let (cost, width) = if pair {
            (4, 2)
        } else {
            let cost = char::from_u32(u32::from(unit)).map_or(4, char::len_utf8);
            (cost, 1)
        };
        if used + cost > budget {
            break;
        }
        used += cost;
        start -= width;
    }
    let mut clipped = marker;
    clipped.extend_from_slice(&recent[start..]);
    if !utf16_fits_dto_string(&clipped) {
        return Err(RecentProjectionError::InvalidPublishedText(
            "utf16 text exceeds its dto string bound",
        ));
    }
    Ok(clipped)
}

/// The entries joined with the oracle blank-line separator.
fn join_entry_units(entries: &[ConversationEntry]) -> Vec<u16> {
    let mut units: Vec<u16> = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        if index > 0 {
            units.extend_from_slice(&[0x0A, 0x0A]);
        }
        units.extend_from_slice(&entry.text);
    }
    units
}

/// Why a recent window could not be read. Only a capacity refusal, built
/// where a bound is hit, lets a later start be tried: every other refusal
/// is evidence. Either way the text is the producer's own message.
#[derive(Debug, thiserror::Error)]
pub enum WindowError {
    #[error("{0}")]
    Capacity(&'static str),
    #[error("{0}")]
    CapturedMail(#[from] grapt_session::inbox::operation_mail::PresentedRowsError),
    #[error("{prefix}: {source}")]
    History {
        prefix: &'static str,
        #[source]
        source: grapt_session::HistoryReadError,
    },
    #[error("recent assistant history is malformed: {0}")]
    MalformedHistory(#[source] grapt_session::history::HistoryError),
    #[error("{0}")]
    PromotedInputs(#[from] grapt_session::inbox::promoted_read::PromotedReadError),
    #[error("{0}")]
    Artifact(#[from] artifact_reads::ArtifactReadError),
    #[error("{0}")]
    Tool(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("{0}")]
    Invalid(&'static str),
    #[error("recent conversation entries share sequence {0}")]
    DuplicateSequence(u64),
    #[error("tool {0} terminal has no recorded call in the recent window")]
    TerminalWithoutCall(ToolCallId),
    #[error("tool {0} terminal does not follow its call")]
    TerminalBeforeCall(ToolCallId),
    #[error("tool {0} has more than one durable terminal in the recent window")]
    DuplicateTerminal(ToolCallId),
    #[error("tool {0} has no recorded name for the recent projection")]
    MissingToolName(ToolCallId),
    #[error("tool {0} has no recorded call in the recent window")]
    MissingToolCall(ToolCallId),
}

impl From<&'static str> for WindowError {
    fn from(detail: &'static str) -> Self {
        Self::Invalid(detail)
    }
}

impl WindowError {
    fn is_capacity(&self) -> bool {
        use grapt_session::inbox::operation_mail::PresentedRowsError;
        use grapt_session::HistoryReadError;
        match self {
            Self::Capacity(_)
            | Self::CapturedMail(
                PresentedRowsError::Rows { .. } | PresentedRowsError::SourceBytes { .. },
            )
            | Self::History {
                source: HistoryReadError::WindowDataTooLong { .. },
                ..
            } => true,
            Self::CapturedMail(PresentedRowsError::Failed(_))
            | Self::History {
                source:
                    HistoryReadError::Visibility(_)
                    | HistoryReadError::Store { .. }
                    | HistoryReadError::TooLong { .. }
                    | HistoryReadError::ToolCallPageTooLong { .. }
                    | HistoryReadError::WindowTooLong { .. }
                    | HistoryReadError::AttemptUsageTooLong { .. }
                    | HistoryReadError::Corrupt { .. }
                    | HistoryReadError::Fold(_),
                ..
            }
            | Self::MalformedHistory(_)
            | Self::PromotedInputs(_)
            | Self::Artifact(_)
            | Self::Tool(_)
            | Self::Invalid(_)
            | Self::MissingToolCall(_)
            | Self::MissingToolName(_)
            | Self::DuplicateTerminal(_)
            | Self::TerminalBeforeCall(_)
            | Self::TerminalWithoutCall(_)
            | Self::DuplicateSequence(_) => false,
        }
    }
}

/// The durable tool rows of one recent window. Their owner decodes the
/// call identities and terminals; the recent projection only checks,
/// charges and serializes them. Each read charges `budget` before it
/// fetches a payload, so a window past the budget refuses as capacity.
pub trait WindowToolRows {
    /// The window's recorded tool calls, in durable sequence order.
    fn calls(
        &self,
        store: &EventStore,
        session: &SessionId,
        artifacts: &FilesystemArtifactStore,
        window: BoundedWindow,
        budget: &mut usize,
    ) -> Result<Vec<StoredCall>, WindowError>;

    /// The window's model-visible tool terminals, charged against the
    /// calls they answer.
    fn outputs(
        &self,
        store: &EventStore,
        session: &SessionId,
        artifacts: &FilesystemArtifactStore,
        window: BoundedWindow,
        budget: (&mut usize, &[StoredCall]),
    ) -> Result<Vec<StoredOutput>, WindowError>;
}

/// Charge one serialized unit of the conversation against the budget,
/// refusing before the fetch when the row cannot fit.
pub fn charge_recent(
    budget: &mut usize,
    charge: usize,
    refusal: &'static str,
) -> Result<(), WindowError> {
    if *budget < charge {
        return Err(WindowError::Capacity(refusal));
    }
    *budget -= charge;
    Ok(())
}

/// Charge the serialized promoted inputs before Inbox materializes their text.
fn promoted_rows(
    store: &EventStore,
    session: &SessionId,
    from: u64,
    until: u64,
    budget: &mut usize,
) -> Result<Vec<grapt_session::inbox::promoted_read::PromotedRow>, WindowError> {
    grapt_session::inbox::promoted_read::window_rows(
        store,
        session,
        EventSeq::new(from),
        EventSeq::new(until),
        grapt_session::inbox::promoted_read::PromotedReadLimits {
            max_rows: MAX_RECENT_WINDOW_ROWS,
            max_identity_bytes: MAX_RECENT_ID_BYTES,
        },
        budget,
        |budget, lengths| {
            let label = match lengths.kind {
                grapt_session::inbox::PromotedInputKind::User => USER_LABEL,
                grapt_session::inbox::PromotedInputKind::Synthetic => SYNTHETIC_LABEL,
            };
            let charge = lengths
                .identity_bytes
                .checked_add(lengths.kind_bytes)
                .and_then(|sum| sum.checked_add(label.len()))
                .and_then(|sum| sum.checked_add(lengths.text_bytes))
                .and_then(|sum| sum.checked_add(2))
                .ok_or("recent promoted inputs overflow the request context bound")?;
            charge_recent(
                budget,
                charge,
                "recent promoted inputs exceed the request context bound",
            )
        },
    )
}

/// The window conversation: promoted inputs plus the folded assistant
/// messages, each serialized per the oracle, in durable sequence order.
fn conversation_entries<S: grapt_session::inbox::ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    rows: &dyn WindowToolRows,
    session: &SessionId,
    from: u64,
    source_head: u64,
) -> Result<Vec<ConversationEntry>, WindowError> {
    let until = source_head
        .checked_add(1)
        .ok_or("recent window head overflows the sequence space")?;
    let mut budget: usize = MAX_RECENT_MATERIALIZATION_BYTES;
    let mut entries: Vec<ConversationEntry> = Vec::new();
    for row in promoted_rows(inbox.store(), session, from, until, &mut budget)? {
        let user = row.kind == grapt_session::inbox::PromotedInputKind::User;
        let label = if user { USER_LABEL } else { SYNTHETIC_LABEL };
        entries.push(ConversationEntry {
            seq: row.seq.value(),
            user,
            text: format!("{label}{}", row.text).encode_utf16().collect(),
        });
    }
    let from_seq = EventSeq::new(from);
    let until_seq = EventSeq::new(until);
    for (seq, text) in grapt_session::inbox::operation_mail::presented_rows_classified(
        inbox.store(),
        session,
        Some(from_seq),
        Some(until_seq),
        until,
        Some(&mut budget),
    )? {
        entries.push(ConversationEntry {
            seq,
            user: false,
            text: text.encode_utf16().collect(),
        });
    }
    let window = BoundedWindow {
        from: Some(from_seq),
        until: Some(until_seq),
        max_rows: MAX_RECENT_WINDOW_ROWS,
    };
    let calls = rows.calls(inbox.store(), session, artifacts, window, &mut budget)?;
    let outputs = rows.outputs(
        inbox.store(),
        session,
        artifacts,
        window,
        (&mut budget, &calls),
    )?;
    let tools = WindowTools::check(&calls, &outputs)?;
    let messages = assistant_messages(inbox.store(), session, from_seq, until_seq)?;
    for message in messages {
        // The entry separator: two units, charged even for a message that
        // serializes to nothing, so the bound stays conservative.
        charge_recent(
            &mut budget,
            2,
            "recent conversation exceeds the request context bound",
        )?;
        let Some(content) = &message.content else {
            continue;
        };
        let parts = tools.assistant_parts(&message, content, artifacts, &mut budget)?;
        if let Some(text) = serialize_assistant(&parts) {
            entries.push(ConversationEntry {
                seq: message.opened_at_seq,
                user: false,
                text,
            });
        }
    }
    entries.sort_by_key(|entry| entry.seq);
    for pair in entries.windows(2) {
        if pair[0].seq == pair[1].seq {
            return Err(WindowError::DuplicateSequence(pair[0].seq));
        }
    }
    Ok(entries)
}

/// The window's raw assistant history, folded under the window's own row
/// and materialization bounds.
fn assistant_messages(
    store: &EventStore,
    session: &SessionId,
    from_seq: EventSeq,
    until_seq: EventSeq,
) -> Result<Vec<grapt_session::AssistantMessage>, WindowError> {
    let history = SessionHistoryStore::over(store);
    let folded = history
        .fold_window_from_bounded(
            session,
            from_seq,
            until_seq,
            MAX_RECENT_WINDOW_ROWS,
            MAX_RECENT_MATERIALIZATION_BYTES,
        )
        .map_err(|source| WindowError::History {
            prefix: "recent assistant history is unreadable",
            source,
        })?;
    folded.messages().map_err(WindowError::MalformedHistory)
}

/// The window's recorded calls by identity and their one terminal each,
/// checked against each other before any message is projected.
struct WindowTools<'a> {
    /// By the sequence of the content row that recorded each call, which is
    /// also the folded item's position: an id the provider reused names
    /// several calls, a position names one.
    calls: HashMap<u64, &'a StoredCall>,
    terminals: HashMap<ToolCallId, &'a StoredOutput>,
}

impl<'a> WindowTools<'a> {
    /// Refuses a duplicate terminal, a terminal that does not follow its
    /// call, and an orphan terminal.
    fn check(calls: &'a [StoredCall], outputs: &'a [StoredOutput]) -> Result<Self, WindowError> {
        let mut terminals: HashMap<ToolCallId, &StoredOutput> =
            HashMap::with_capacity(outputs.len());
        for output in outputs {
            if terminals.insert(output.call.clone(), output).is_some() {
                return Err(WindowError::DuplicateTerminal(output.call.clone()));
            }
        }
        for call in calls {
            if let Some(output) = terminals.get(&call.call) {
                if output.seq <= call.seq {
                    return Err(WindowError::TerminalBeforeCall(call.call.clone()));
                }
            }
        }
        let call_ids: HashSet<&ToolCallId> = calls.iter().map(|call| &call.call).collect();
        for output in outputs {
            if !call_ids.contains(&output.call) {
                return Err(WindowError::TerminalWithoutCall(output.call.clone()));
            }
        }
        Ok(Self {
            calls: calls.iter().map(|call| (call.seq, call)).collect(),
            terminals,
        })
    }

    /// One message's oracle parts, each text charged before it is read.
    fn assistant_parts(
        &self,
        message: &grapt_session::AssistantMessage,
        content: &grapt_session::MessageContent,
        artifacts: &FilesystemArtifactStore,
        budget: &mut usize,
    ) -> Result<Vec<Part>, WindowError> {
        let mut parts: Vec<Part> = Vec::with_capacity(content.items().len());
        for held in content.items() {
            let position = held
                .committed
                .as_ref()
                .ok_or("recent assistant content has no durable position")?;
            match held.item.kind() {
                ContentKind::Text => parts.push(Part::Text(held_text(
                    held,
                    ASSISTANT_LABEL,
                    artifacts,
                    budget,
                )?)),
                ContentKind::Reasoning => parts.push(Part::Reasoning(held_text(
                    held,
                    REASONING_LABEL,
                    artifacts,
                    budget,
                )?)),
                // No oracle representation; the position stays in the fold.
                ContentKind::Opaque => {}
                ContentKind::Tool { call } => {
                    parts.push(self.tool_part(message, call, position.seq)?)
                }
            }
        }
        Ok(parts)
    }

    /// A tool item's part: its recorded call, with the terminal's result or
    /// error when one is recorded.
    fn tool_part(
        &self,
        message: &grapt_session::AssistantMessage,
        call: &ToolCallId,
        seq: u64,
    ) -> Result<Part, WindowError> {
        let stored = self
            .calls
            .get(&seq)
            .filter(|stored| stored.message == message.message)
            .ok_or_else(|| WindowError::MissingToolCall(call.clone()))?;
        let call = &stored.call;
        let name = stored
            .tool
            .as_ref()
            .map(|name| name.as_str().to_owned())
            .ok_or_else(|| WindowError::MissingToolName(call.clone()))?;
        let input = stored.arguments.as_str().to_owned();
        Ok(match self.terminals.get(call) {
            Some(output) if output.error.is_some() => Part::Tool {
                name,
                input,
                result: None,
                error: output.error.clone(),
            },
            Some(output) => {
                let units: Vec<u16> = output.output.as_str().encode_utf16().collect();
                Part::Tool {
                    name,
                    input,
                    result: Some(truncate_tool_output_units(&units)),
                    error: None,
                }
            }
            None => Part::Tool {
                name,
                input,
                result: None,
                error: None,
            },
        })
    }
}

/// A text or reasoning item's units, its labelled line charged before the
/// artifact is read.
fn held_text(
    held: &grapt_session::CapturedContentItem,
    label: &str,
    artifacts: &FilesystemArtifactStore,
    budget: &mut usize,
) -> Result<Vec<u16>, WindowError> {
    charge_recent(
        budget,
        label
            .len()
            .checked_add(held.item.payload().length() as usize)
            .and_then(|sum| sum.checked_add(1))
            .ok_or("recent conversation overflows the request context bound")?,
        "recent conversation exceeds the request context bound",
    )?;
    let text = read_artifact_text(
        artifacts,
        held.item.payload(),
        held.disposition,
        "recent projection",
    )?;
    Ok(text.as_str().encode_utf16().collect())
}

mod chain;
#[cfg(test)]
mod tests;
pub use chain::{recent_chain, ChainCursor, ChainStep, RecentLineageError, TokenEstimates};
mod window;
#[cfg(feature = "testkit")]
pub use window::user_inputs_after;
use window::window_recent;

/// The live-path projection: the public recent value the in-progress
/// compaction will publish, from the committed chain's retained cut. The
/// caller holds the inbox guard; this function never re-locks.
pub fn prepare_recent<S: grapt_session::inbox::ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    rows: &dyn WindowToolRows,
    session: &SessionId,
    head: u64,
) -> Result<Vec<u16>, RecentPreparationError> {
    let (window_from, previous_recent) = recent_chain(inbox, artifacts, rows, session)?
        .last()
        .map_or((0u64, Vec::new()), |step| (step.from, step.recent.clone()));
    Ok(window_recent(
        inbox,
        artifacts,
        rows,
        session,
        window_from,
        head,
        &previous_recent,
    )?)
}

#[derive(Debug, thiserror::Error)]
pub enum RecentPreparationError {
    #[error("{0}")]
    Lineage(#[from] RecentLineageError),
    #[error("{0}")]
    Projection(#[from] RecentProjectionError),
}

#[derive(Debug, thiserror::Error)]
pub enum RecentProjectionError {
    #[error("compaction conversation is empty")]
    EmptyConversation,
    #[error("{0}")]
    InvalidPublishedText(&'static str),
    #[error("{0}")]
    WindowUnreadable(#[from] WindowError),
    #[error("{0}")]
    UnreadableVisibility(#[source] grapt_store::history_visibility::VisibilityError),
    #[error("{0}")]
    Sqlite(#[source] rusqlite::Error),
    #[error("recent window start exceeds SQLite range")]
    StartOutOfRange(#[source] std::num::TryFromIntError),
    #[error("recent window head exceeds SQLite range")]
    HeadOutOfRange(#[source] std::num::TryFromIntError),
    #[error("recent exchange identity length is negative")]
    NegativeIdentityLength(#[source] std::num::TryFromIntError),
    #[error("the latest recent exchange exceeds the request context bound")]
    LatestExchangeTooLarge,
    #[error("recent exchange sequence is negative")]
    NegativeExchangeSequence,
    #[error("recent promoted inputs exceed their {} bound", MAX_RECENT_WINDOW_ROWS)]
    UserRowBound,
    #[error("recent exchange rows exceed their {} bound", MAX_RECENT_WINDOW_ROWS)]
    ExchangeRowBound,
    #[error(
        "recent exchange identity exceeds its {}-byte read bound",
        MAX_RECENT_ID_BYTES
    )]
    ExchangeIdentityBound,
    #[error("recent promoted message sequence {seq} is negative")]
    NegativeUserSequence {
        seq: i64,
        #[source]
        source: std::num::TryFromIntError,
    },
}

#[cfg(feature = "testkit")]
thread_local! {
    /// Committed lineage steps replayed on this thread: lets a caller's test
    /// prove a paged read never reconstructs a step it already passed.
    pub static CHAIN_STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
