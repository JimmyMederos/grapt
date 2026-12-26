//! Protected minimum reservation for compacted continuation contexts.
//!
//! Guarantees that compaction never evicts the session's governing objective
//! (first real human prompt), prioritizes delayed user corrections and mid-turn
//! steers ahead of routine follow-ups in strict chronological order, and
//! consolidates pre-boundary unknown-effect warnings into at most one bounded
//! uncertainty notice per compacted epoch.

use std::collections::BTreeSet;

use grapt_provider::{CodexInputItem, InputMessage, MessageRole};
use grapt_session::inbox::{ExposedStore, Inbox, PromotedMessage};
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::history_visibility::HistoryVisibility;
use grapt_store::write::EventStore;
use grapt_types::{EventSeq, MessageId, SessionId};

use super::admission;
use super::rows::MAX_CONTINUATION_ROWS;
use super::tool_outputs::ToolOutputFormatHost;
use super::unknown_effects::{self, UnknownEffectsError};
use super::user_input::{self, UserInputError};

/// Dedicated reserve for the governing objective (first real human prompt)
/// when other historical user prompts compete for the retained budget.
pub const OBJECTIVE_RESERVE_BYTES: usize = 8 * 1024;

/// Hard byte ceiling for the single consolidated uncertainty notice emitted
/// at a compaction boundary.
pub const MAX_UNCERTAINTY_NOTICE_BYTES: usize = 2 * 1024;

/// Maximum prior compaction events scanned when identifying explicit
/// post-compaction human turns.
const MAX_COMPACTION_ANCHORS: usize = 32;

/// Minimum unit reserve kept for the governing objective on tiny windows.
const MIN_OBJECTIVE_UNITS: usize = 256;

/// Where a shortened retained input's note begins.
pub(crate) const SHORTENED_NOTE: &str = "\n[Earlier user input ";

/// Compact fallback suffix used on tiny windows or with long `MessageId`s
/// when the full `read_history` note cannot fit the remaining share.
const COMPACT_SHORTENED_NOTE: &str = "\n[Shortened; full input in durable history.]";

/// Fallback suffix used when an image-bearing governing objective or delayed
/// correction exceeds the remaining budget due to image tokens.
const IMAGE_OMITTED_NOTE: &str =
    "\n[Attached images omitted to fit; full input and images stay in durable history.]";

/// Header for the single consolidated uncertainty notice at a compaction cut.
pub const UNCERTAINTY_NOTICE_HEADER: &str = "[Harness uncertainty notice: earlier unknown-effect tool calls before this compaction boundary. Verify current state before relying on or repeating them.]\n";

const EARLIER_UNKNOWN_MARKER: &str = "Earlier unknown effects exist and are not listed.";

/// Deterministic retention priority class for historical human user prompts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetentionPriority {
    /// The session's first visible non-synthetic human prompt.
    GoverningObjective,
    /// A mid-turn human steer or first explicit human prompt after compaction.
    DelayedCorrection,
    /// A routine historical human prompt selected newest-first with leftover room.
    RecentUser,
}

/// Budget parameters passed from `RetainedBudget` without creating a module cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectionBudget {
    pub each: usize,
    pub total_tokens: usize,
    pub units: Option<usize>,
    pub history_tool: bool,
}

impl SelectionBudget {
    /// Budget share for one candidate according to its priority class, capped
    /// at the currently remaining token and unit budgets.
    fn for_candidate(
        self,
        priority: RetentionPriority,
        has_others: bool,
        cap_to_remaining: bool,
        remaining_tokens: usize,
        remaining_units: Option<usize>,
    ) -> Self {
        let base_each = match priority {
            RetentionPriority::GoverningObjective if has_others => {
                let reserved_units = self
                    .units
                    .map(|total| (total / 2).max(MIN_OBJECTIVE_UNITS).min(total));
                self.each
                    .min(OBJECTIVE_RESERVE_BYTES)
                    .min(reserved_units.unwrap_or(usize::MAX))
            }
            RetentionPriority::GoverningObjective
            | RetentionPriority::DelayedCorrection
            | RetentionPriority::RecentUser => self.each,
        };
        let capped_each = if cap_to_remaining {
            base_each
                .min(remaining_tokens.saturating_mul(4))
                .min(remaining_units.unwrap_or(usize::MAX))
        } else {
            base_each
        };
        Self {
            each: capped_each,
            total_tokens: remaining_tokens,
            units: remaining_units,
            history_tool: self.history_tool,
        }
    }
}

/// Selected historical user items in strict chronological order, together with
/// the indices of shortened or failed-input-omitted items.
#[derive(Debug)]
pub struct SelectedUsers {
    pub items: Vec<CodexInputItem>,
    pub shortened: BTreeSet<usize>,
}

struct MaterializedUser {
    seq: u64,
    item: CodexInputItem,
    shortened: bool,
}

struct UserSelector<'a, S: ExposedStore> {
    inbox: &'a Inbox<S>,
    artifacts: &'a FilesystemArtifactStore,
    host: &'a dyn ToolOutputFormatHost,
    session: &'a SessionId,
    current: &'a MessageId,
    budget: SelectionBudget,
    has_others: bool,
    remaining_tokens: usize,
    remaining_units: Option<usize>,
    recent_admitted: usize,
    seen: BTreeSet<u64>,
    selected: Vec<MaterializedUser>,
}

impl<'a, S: ExposedStore> UserSelector<'a, S> {
    fn try_admit(
        &mut self,
        sequence: EventSeq,
        priority: RetentionPriority,
    ) -> Result<bool, ProtectedMinimumError> {
        if !self.seen.insert(sequence.value()) {
            return Ok(true);
        }
        if self.selected.len() >= MAX_CONTINUATION_ROWS
            || self.remaining_tokens == 0
            || self.remaining_units == Some(0)
        {
            return Ok(false);
        }
        let mut message = self
            .inbox
            .promoted_message_at(self.session, sequence)
            .map_err(ProtectedMinimumError::UnreadableOriginalInput)?
            .ok_or(ProtectedMinimumError::MissingOriginalInput)?;
        let omitted = user_input::omit_failed_input(
            self.inbox,
            self.artifacts,
            self.session,
            self.current,
            &mut message,
        )? == user_input::FailedInputDisposition::Omitted;
        let cap_to_remaining =
            priority != RetentionPriority::RecentUser || self.recent_admitted == 0;
        let item_budget = self.budget.for_candidate(
            priority,
            self.has_others,
            cap_to_remaining,
            self.remaining_tokens,
            self.remaining_units,
        );
        let raw_text = message.metadata.is_some().then(|| message.text.clone());
        let Some(did_shorten) = bound_retained_for(&mut message, item_budget, priority) else {
            return Ok(false);
        };
        let mut shortened = did_shorten || omitted;
        let mut item = user_input::input(self.artifacts, &message, self.host)?;
        let mut tokens = message.text.len().div_ceil(4);
        let image_tokens = match &item {
            CodexInputItem::ImageUser { images, .. } => usize::try_from(images.estimated_tokens())
                .map_err(ProtectedMinimumError::ImageEstimateOutOfRange)?,
            _ => 0,
        };
        let over_tokens = tokens.saturating_add(image_tokens) > self.remaining_tokens;
        let over_units = self
            .remaining_units
            .is_some_and(|units| charge(&item).is_none_or(|charged| charged > units));
        if matches!(&item, CodexInputItem::ImageUser { .. }) && (over_tokens || over_units) {
            // Retain the bounded text of an image-bearing governing objective or
            // delayed correction instead of evicting it when attached image tokens
            // exceed the remaining budget. Slice from the raw pre-shortened text
            // so oversized text is never double-shortened through `shortened_note`.
            if matches!(
                priority,
                RetentionPriority::GoverningObjective | RetentionPriority::DelayedCorrection
            ) {
                let source_text = raw_text.as_deref().unwrap_or(&message.text);
                let Some(text) = bound_text_with_note(
                    source_text,
                    IMAGE_OMITTED_NOTE,
                    item_budget,
                    priority == RetentionPriority::GoverningObjective,
                ) else {
                    return Ok(false);
                };
                tokens = text.len().div_ceil(4);
                item = CodexInputItem::Message(InputMessage {
                    role: MessageRole::User,
                    content: text,
                });
                shortened = true;
            } else {
                return Ok(false);
            }
        } else {
            tokens = tokens.saturating_add(image_tokens);
        }
        if tokens > self.remaining_tokens {
            return Ok(false);
        }
        if let Some(units) = &mut self.remaining_units {
            match charge(&item) {
                Some(charged) if charged <= *units => *units -= charged,
                _ => return Ok(false),
            }
        }
        self.remaining_tokens -= tokens;
        if priority == RetentionPriority::RecentUser {
            self.recent_admitted += 1;
        }
        self.selected.push(MaterializedUser {
            seq: sequence.value(),
            item,
            shortened,
        });
        Ok(true)
    }

    fn finish(mut self) -> SelectedUsers {
        // Restore strict chronological order so the governing objective leads
        // and later corrections supersede earlier instructions in timeline order.
        self.selected.sort_by_key(|entry| entry.seq);
        let mut items = Vec::with_capacity(self.selected.len());
        let mut shortened = BTreeSet::new();
        for (index, entry) in self.selected.into_iter().enumerate() {
            if entry.shortened {
                shortened.insert(index);
            }
            items.push(entry.item);
        }
        SelectedUsers { items, shortened }
    }
}

/// Select protected historical user inputs in `[from_seq..until)` (excluding
/// `current`), preserving strict chronological order:
/// `governing objective -> delayed corrections/steers -> newest routine users`.
///
/// When `from_seq` is `Some(prefix_until)`, items with `seq < prefix_until` are
/// already carried verbatim in the preserved warm prefix and are not duplicated.
pub fn select_retained_users<S: ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    host: &dyn ToolOutputFormatHost,
    (session, current): (&SessionId, &MessageId),
    from_seq: Option<EventSeq>,
    until: EventSeq,
    budget: SelectionBudget,
) -> Result<SelectedUsers, ProtectedMinimumError> {
    let store = inbox.store();
    let conn = store.connection();
    let visibility =
        HistoryVisibility::read(conn, session).map_err(ProtectedMinimumError::Visibility)?;
    let visible = visibility.sql("seq");
    let min_seq = from_seq.map(EventSeq::value);
    let first = match min_seq {
        Some(_) => None,
        None => first_user_sequence(store, session, current, until, &visible)?,
    };
    let corrections: Vec<EventSeq> =
        correction_sequences(conn, session, current, until, &visibility, first)?
            .into_iter()
            .filter(|seq| min_seq.is_none_or(|start| seq.value() >= start))
            .collect();
    let recent: Vec<EventSeq> = grapt_session::inbox::promoted_read::newest_user_sequences(
        store,
        session,
        current,
        until,
        MAX_CONTINUATION_ROWS,
    )
    .map_err(ProtectedMinimumError::UnreadablePromotedInputs)?
    .into_iter()
    .filter(|seq| min_seq.is_none_or(|start| seq.value() >= start))
    .collect();

    let has_others = !corrections.is_empty()
        || recent
            .iter()
            .any(|seq| first.is_none_or(|origin| *seq != origin));

    let mut selector = UserSelector {
        inbox,
        artifacts,
        host,
        session,
        current,
        budget,
        has_others,
        remaining_tokens: budget.total_tokens,
        remaining_units: budget.units,
        recent_admitted: 0,
        seen: BTreeSet::new(),
        selected: Vec::new(),
    };

    // Tier 1: Governing objective (first real non-synthetic human prompt).
    // If even the governing objective cannot fit, stop rather than admitting
    // lower-priority history in its place.
    if let Some(origin) = first {
        if !selector.try_admit(origin, RetentionPriority::GoverningObjective)? {
            return Ok(selector.finish());
        }
    }

    // Tier 2: Delayed user corrections (mid-turn steers & post-compaction turns),
    // prioritized newest-first ahead of routine follow-ups. Stop at the first
    // correction that still cannot fit rather than admitting an older superseded
    // correction ahead of a newer one.
    for sequence in corrections {
        if !selector.try_admit(sequence, RetentionPriority::DelayedCorrection)? {
            break;
        }
    }

    // Tier 3: Routine recent human inputs, newest-first while room remains.
    for sequence in recent {
        if !selector.try_admit(sequence, RetentionPriority::RecentUser)? {
            break;
        }
    }

    Ok(selector.finish())
}

/// Consolidate all unknown-effect warnings in `[from_seq..until)` into at most
/// one bounded uncertainty notice item for the compaction boundary.
pub fn consolidated_uncertainty_notice(
    store: &EventStore,
    session: &SessionId,
    from_seq: Option<EventSeq>,
    until: EventSeq,
) -> Result<Option<CodexInputItem>, ProtectedMinimumError> {
    let min_seq = from_seq.map(EventSeq::value);
    let raw: Vec<_> = unknown_effects::latest_before(store, session, until.value())?
        .into_iter()
        .filter(|(seq, _)| min_seq.is_none_or(|start| *seq >= start))
        .collect();
    if raw.is_empty() {
        return Ok(None);
    }
    let mut overflowed = false;
    let mut lines: Vec<String> = Vec::with_capacity(raw.len());
    for (_, item) in raw {
        let CodexInputItem::Message(message) = item else {
            continue;
        };
        if unknown_effects::is_overflow_notice(&message.content) {
            overflowed = true;
            continue;
        }
        if message.content.contains(EARLIER_UNKNOWN_MARKER) {
            overflowed = true;
        }
        let cleaned = message
            .content
            .replace(&format!(" {EARLIER_UNKNOWN_MARKER}"), "");
        lines.push(cleaned);
    }
    if lines.is_empty() {
        return Ok(None);
    }

    let overflow_suffix = format!("\n{EARLIER_UNKNOWN_MARKER}");
    let budget = MAX_UNCERTAINTY_NOTICE_BYTES
        .saturating_sub(UNCERTAINTY_NOTICE_HEADER.len())
        .saturating_sub(overflow_suffix.len());
    let mut kept = Vec::new();
    let mut used = 0usize;
    // `raw` arrives in chronological order (oldest first); iterate in reverse
    // to keep the newest warnings that fit.
    for line in lines.into_iter().rev() {
        let needed = line.len().saturating_add(usize::from(!kept.is_empty()));
        if used.saturating_add(needed) > budget {
            if kept.is_empty() && budget > 3 {
                let cut = line.floor_char_boundary(budget.saturating_sub(3));
                kept.push(format!("{}...", &line[..cut]));
            }
            overflowed = true;
            break;
        }
        used = used.saturating_add(needed);
        kept.push(line);
    }
    // Emit in chronological order (oldest kept first).
    kept.reverse();

    let mut content = String::with_capacity(
        MAX_UNCERTAINTY_NOTICE_BYTES
            .min(UNCERTAINTY_NOTICE_HEADER.len() + used + overflow_suffix.len()),
    );
    content.push_str(UNCERTAINTY_NOTICE_HEADER);
    for (index, line) in kept.iter().enumerate() {
        if index > 0 {
            content.push('\n');
        }
        content.push_str(line);
    }
    if overflowed {
        content.push_str(&overflow_suffix);
    }
    Ok(Some(CodexInputItem::Message(InputMessage {
        role: MessageRole::User,
        content,
    })))
}

/// First visible non-synthetic human prompt before `until` (excluding `current`).
fn first_user_sequence(
    store: &EventStore,
    session: &SessionId,
    current: &MessageId,
    until: EventSeq,
    visible: &str,
) -> Result<Option<EventSeq>, ProtectedMinimumError> {
    let until_i64 =
        i64::try_from(until.value()).map_err(|_| ProtectedMinimumError::BoundaryOutOfRange)?;
    let mut statement = store
        .connection()
        .prepare(&format!(
            "SELECT seq FROM session_message
             WHERE session_id = ?1 AND {visible}
               AND type = 'user' AND id <> ?2 AND seq < ?3
             ORDER BY (seq < 0) DESC, seq ASC LIMIT 1"
        ))
        .map_err(ProtectedMinimumError::Sqlite)?;
    let mut rows = statement
        .query_map((session.as_str(), current.as_str(), until_i64), |row| {
            row.get::<_, i64>(0)
        })
        .map_err(ProtectedMinimumError::Sqlite)?;
    match rows.next() {
        None => Ok(None),
        Some(row) => {
            let seq = row.map_err(ProtectedMinimumError::Sqlite)?;
            u64::try_from(seq)
                .map(|value| Some(EventSeq::new(value)))
                .map_err(|_| ProtectedMinimumError::NegativeSequence)
        }
    }
}

/// Visible execution intervals are open at the start and closed at the next
/// transition: only events strictly before a steer determine its status.
/// Without a start, all steers qualify, including a corrupt negative sequence
/// that the reader must refuse. No event payload is decoded or filtered here.
fn correction_sql(visibility: &HistoryVisibility) -> String {
    let visible_m = visibility.sql("m.seq");
    let visible_e = visibility.sql("e.seq");
    // Partition the selected anchors into disjoint ranges. If a range has no
    // user, its first later user is already selected by a newer anchor.
    // Keep every anchor through the LEFT JOIN: even with no following
    // message, a non-integer anchor must reach the original i64 decoder.
    format!(
        "WITH candidates AS NOT MATERIALIZED (
           SELECT m.seq FROM session_message m
           WHERE m.session_id = ?1 AND {visible_m} AND m.seq < ?3
             AND m.type = 'user' AND m.delivery = 'steer' AND m.id <> ?2
         ), lifecycle AS (
           SELECT e.seq, e.type, lead(e.seq, 1, ?3) OVER (ORDER BY e.seq) AS stop
           FROM event e INDEXED BY event_aggregate_type_seq_idx
           WHERE e.aggregate_family = 'session' AND e.aggregate_id = ?1
             AND EXISTS (SELECT 1 FROM candidates)
             AND {visible_e} AND e.seq < ?3 AND e.type IN (
               'session.execution.started.1', 'session.execution.succeeded.1',
               'session.execution.failed.1', 'session.execution.interrupted.1')
         ), active AS (
           SELECT seq, stop FROM lifecycle WHERE type = 'session.execution.started.1'
         ), eligible AS (
           SELECT m.seq FROM active CROSS JOIN candidates m
           WHERE m.seq > active.seq AND m.seq <= active.stop
           UNION ALL
           SELECT seq FROM candidates WHERE NOT EXISTS (SELECT 1 FROM active)
         ), steers AS (
           SELECT seq FROM eligible ORDER BY (seq < 0) DESC, seq DESC LIMIT ?4
         ), anchors AS (
           SELECT e.seq FROM event e INDEXED BY event_aggregate_type_seq_idx
           WHERE e.aggregate_family = 'session' AND e.aggregate_id = ?1
             AND {visible_e} AND e.seq < ?3
             AND e.type IN ('session.compaction.ended.1', 'session.compaction.ended.2')
           ORDER BY e.seq DESC LIMIT ?5
         ), spans AS (
           SELECT seq, lead(seq, 1, ?3) OVER (ORDER BY seq) AS stop FROM anchors
         ), following AS (
           SELECT spans.seq AS anchor,
                  CASE WHEN typeof(spans.seq) = 'integer' THEN min(m.seq)
                       ELSE spans.seq END AS seq
           FROM spans LEFT JOIN session_message m
             ON m.session_id = ?1 AND {visible_m} AND m.type = 'user' AND m.id <> ?2
             AND m.seq > spans.seq AND m.seq <= spans.stop AND m.seq < ?3
           GROUP BY spans.seq
         )
         SELECT seq FROM (
           SELECT seq, 0 AS phase, (seq < 0) AS negative, seq AS position FROM steers
           UNION ALL
           SELECT seq, 1, 0, anchor FROM following WHERE seq IS NOT NULL
         ) ORDER BY phase, negative DESC, position DESC"
    )
}

/// Newest visible mid-turn steers and first human prompts after compactions.
/// Exclude the governing prompt only after applying each independent limit.
fn correction_sequences(
    conn: &rusqlite::Connection,
    session: &SessionId,
    current: &MessageId,
    until: EventSeq,
    visibility: &HistoryVisibility,
    first: Option<EventSeq>,
) -> Result<Vec<EventSeq>, ProtectedMinimumError> {
    let until_i64 =
        i64::try_from(until.value()).map_err(|_| ProtectedMinimumError::BoundaryOutOfRange)?;
    let row_limit = i64::try_from(MAX_CONTINUATION_ROWS)
        .map_err(|_| ProtectedMinimumError::RowBoundOutOfRange)?;
    let anchor_limit = i64::try_from(MAX_COMPACTION_ANCHORS)
        .map_err(|_| ProtectedMinimumError::RowBoundOutOfRange)?;
    let mut statement = conn
        .prepare(&correction_sql(visibility))
        .map_err(ProtectedMinimumError::Sqlite)?;
    let rows = statement
        .query_map(
            (
                session.as_str(),
                current.as_str(),
                until_i64,
                row_limit,
                anchor_limit,
            ),
            |row| row.get::<_, i64>(0),
        )
        .map_err(ProtectedMinimumError::Sqlite)?;
    let mut corrections = Vec::new();
    for row in rows {
        let seq = row.map_err(ProtectedMinimumError::Sqlite)?;
        let value = u64::try_from(seq).map_err(|_| ProtectedMinimumError::NegativeSequence)?;
        if first.is_none_or(|origin| origin.value() != value) {
            corrections.push(EventSeq::new(value));
        }
    }
    // Decode in the original refusal order (steers, then newest anchors)
    // before merging the two bounded lists into newest-first corrections.
    corrections.sort_unstable_by_key(|seq| std::cmp::Reverse(seq.value()));
    corrections.dedup();
    Ok(corrections)
}

/// The bytes `ch` takes inside a JSON string: its escape, or its UTF-8.
pub(crate) fn escaped_len(ch: char) -> usize {
    match ch {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        ch if u32::from(ch) < 0x20 => 6,
        ch => ch.len_utf8(),
    }
}

/// The bytes `text` takes inside a JSON string.
pub(crate) fn escaped(text: &str) -> usize {
    text.chars().map(escaped_len).sum()
}

/// What a retained message charges a window: admission's units for the
/// item (its framing and any image tokens) beside every byte its text's
/// JSON escapes add to the body.
pub(crate) fn charge(item: &CodexInputItem) -> Option<usize> {
    let text = match item {
        CodexInputItem::Message(message) => message.content.as_str(),
        CodexInputItem::ImageUser { text, .. } => text.as_str(),
        _ => "",
    };
    let units = usize::try_from(admission::item_charge(item).ok()?).ok()?;
    units.checked_add(escaped(text).saturating_sub(text.len()))
}

fn measure_text(text: &str, units: Option<usize>, framing: usize) -> usize {
    match units {
        Some(_) => escaped(text).saturating_add(framing),
        None => text.len(),
    }
}

fn prefix_len(text: &str, room: usize, units: Option<usize>) -> usize {
    match units {
        Some(_) => {
            let mut used = 0usize;
            text.char_indices()
                .find_map(|(at, ch)| {
                    used += escaped_len(ch);
                    (used > room).then_some(at)
                })
                .unwrap_or(text.len())
        }
        None => text.floor_char_boundary(room),
    }
}

/// Truncate `text` and append `note` within `budget.each`, falling back to
/// `COMPACT_SHORTENED_NOTE` or a plain opening (for `force_keep`) so tiny
/// windows and long `MessageId`s never produce an over-budget item.
fn bound_text_with_note(
    text: &str,
    preferred_note: &str,
    budget: SelectionBudget,
    force_keep: bool,
) -> Option<String> {
    let framing = admission::message_charge("")
        .ok()
        .and_then(|units| usize::try_from(units).ok())
        .unwrap_or(usize::MAX);
    for note in [preferred_note, COMPACT_SHORTENED_NOTE] {
        let note_size = measure_text(note, budget.units, framing);
        let room = budget.each.saturating_sub(note_size);
        if room == 0 && !text.is_empty() {
            continue;
        }
        if note_size <= budget.each {
            let keep = prefix_len(text, room, budget.units);
            if keep == 0 && !text.is_empty() {
                continue;
            }
            let mut out = String::with_capacity(keep.saturating_add(note.len()));
            out.push_str(&text[..keep]);
            out.push_str(note);
            return Some(out);
        }
    }
    if !force_keep {
        return None;
    }
    let room = match budget.units {
        Some(_) => budget.each.saturating_sub(framing),
        None => budget.each,
    };
    if room == 0 {
        return None;
    }
    let keep = prefix_len(text, room.saturating_sub(3), budget.units);
    let mut out = String::with_capacity(keep + 3);
    out.push_str(&text[..keep]);
    if keep < text.len() && room >= 3 {
        out.push_str("...");
    }
    Some(out)
}

/// Keep the opening of an input past its share of `budget`, returning `None`
/// when a non-primary item cannot meaningfully fit the remaining budget.
fn bound_retained_for(
    message: &mut PromotedMessage,
    budget: SelectionBudget,
    priority: RetentionPriority,
) -> Option<bool> {
    let framing = admission::message_charge("")
        .ok()
        .and_then(|units| usize::try_from(units).ok())
        .unwrap_or(usize::MAX);
    if measure_text(&message.text, budget.units, framing) <= budget.each {
        return Some(false);
    }
    let note = shortened_note(
        message.input.as_str(),
        message.text.len(),
        budget.history_tool,
    );
    let bounded = bound_text_with_note(
        &message.text,
        &note,
        budget,
        priority == RetentionPriority::GoverningObjective,
    )?;
    message.text = bounded;
    Some(true)
}

/// Test-visible wrapper matching the original `bound_retained` helper.
#[cfg(test)]
pub(crate) fn bound_retained(message: &mut PromotedMessage, budget: SelectionBudget) -> bool {
    bound_retained_for(message, budget, RetentionPriority::GoverningObjective).unwrap_or(false)
}

/// The note a retained input shortened from `bytes` ends with, naming its
/// durable original `input`.
pub(crate) fn shortened_note(input: &str, bytes: usize, history_tool: bool) -> String {
    let vocab = crate::tool_lens::LensVocabulary::canonical();
    let read_history_name = vocab.name_for("read_history");
    if history_tool {
        format!(
            "{SHORTENED_NOTE}{input} ({bytes} bytes) is shortened to its opening here. {read_history_name}({{\"message\":\"{input}\"}}) returns it in 8 KiB pages; pass each nextOffset as offset for the rest.]"
        )
    } else {
        format!(
            "{SHORTENED_NOTE}{input} ({bytes} bytes) is shortened to its opening here. Its full text stays in durable session history, which no tool in this request reads.]"
        )
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProtectedMinimumError {
    #[error("{0}")]
    Visibility(#[source] grapt_store::history_visibility::VisibilityError),
    #[error("{0}")]
    Sqlite(#[source] rusqlite::Error),
    #[error("{0}")]
    UnreadablePromotedInputs(#[source] grapt_session::inbox::promoted_read::PromotedReadError),
    #[error("retained original input is unreadable: {0}")]
    UnreadableOriginalInput(#[source] grapt_session::inbox::InboxError),
    #[error("{0}")]
    UnreadableInput(#[from] UserInputError),
    #[error("{0}")]
    UnknownEffects(#[from] UnknownEffectsError),
    #[error("selected original input disappeared")]
    MissingOriginalInput,
    #[error("retained image token estimate exceeds this platform")]
    ImageEstimateOutOfRange(#[source] std::num::TryFromIntError),
    #[error("retained user boundary exceeds SQLite range")]
    BoundaryOutOfRange,
    #[error("retained user row bound exceeds SQLite range")]
    RowBoundOutOfRange,
    #[error("retained original input has a negative sequence")]
    NegativeSequence,
}

#[cfg(test)]
mod tests;
