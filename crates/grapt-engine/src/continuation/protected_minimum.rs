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
    /// Budget share for one candidate according to its priority class.
    fn for_priority(self, priority: RetentionPriority, has_others: bool) -> Self {
        match priority {
            RetentionPriority::GoverningObjective if has_others => {
                let reserved_units = self
                    .units
                    .map(|total| (total / 2).max(MIN_OBJECTIVE_UNITS).min(total));
                let reserved_each = self
                    .each
                    .min(OBJECTIVE_RESERVE_BYTES)
                    .min(reserved_units.unwrap_or(usize::MAX));
                Self {
                    each: reserved_each,
                    ..self
                }
            }
            RetentionPriority::GoverningObjective
            | RetentionPriority::DelayedCorrection
            | RetentionPriority::RecentUser => self,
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
        let item_budget = self.budget.for_priority(priority, self.has_others);
        let shortened = bound_retained(&mut message, item_budget) || omitted;
        let mut tokens = message.text.len().div_ceil(4);
        if tokens > self.remaining_tokens {
            return Ok(false);
        }
        let item = user_input::input(self.artifacts, &message, self.host)?;
        if let CodexInputItem::ImageUser { images, .. } = &item {
            tokens = tokens.saturating_add(
                usize::try_from(images.estimated_tokens())
                    .map_err(ProtectedMinimumError::ImageEstimateOutOfRange)?,
            );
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

/// Select protected historical user inputs before `until` (excluding `current`),
/// preserving strict chronological order:
/// `governing objective -> delayed corrections/steers -> newest routine users`.
pub fn select_retained_users<S: ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    host: &dyn ToolOutputFormatHost,
    (session, current): (&SessionId, &MessageId),
    until: EventSeq,
    budget: SelectionBudget,
) -> Result<SelectedUsers, ProtectedMinimumError> {
    let store = inbox.store();
    let visible = HistoryVisibility::read(store.connection(), session)
        .map_err(ProtectedMinimumError::Visibility)?
        .sql("seq");
    let first = first_user_sequence(store, session, current, until, &visible)?;
    let corrections = correction_sequences(store, session, current, until, &visible, first)?;
    let recent = grapt_session::inbox::promoted_read::newest_user_sequences(
        store,
        session,
        current,
        until,
        MAX_CONTINUATION_ROWS,
    )
    .map_err(ProtectedMinimumError::UnreadablePromotedInputs)?;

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
        seen: BTreeSet::new(),
        selected: Vec::new(),
    };

    // Tier 1: Governing objective (first real non-synthetic human prompt).
    if let Some(origin) = first {
        selector.try_admit(origin, RetentionPriority::GoverningObjective)?;
    }

    // Tier 2: Delayed user corrections (mid-turn steers & post-compaction turns),
    // prioritized newest-first ahead of routine follow-ups.
    for sequence in corrections {
        selector.try_admit(sequence, RetentionPriority::DelayedCorrection)?;
    }

    // Tier 3: Routine recent human inputs, newest-first while room remains.
    for sequence in recent {
        if !selector.try_admit(sequence, RetentionPriority::RecentUser)? {
            break;
        }
    }

    Ok(selector.finish())
}

/// Consolidate all unknown-effect warnings before `until` into at most one
/// bounded uncertainty notice item for the compaction boundary.
pub fn consolidated_uncertainty_notice(
    store: &EventStore,
    session: &SessionId,
    until: EventSeq,
) -> Result<Option<CodexInputItem>, ProtectedMinimumError> {
    let raw = unknown_effects::notices(store, session, until.value(), &BTreeSet::new())?;
    if raw.is_empty() {
        return Ok(None);
    }
    let mut overflowed = false;
    let mut lines: Vec<String> = Vec::with_capacity(raw.len());
    for (_, item) in raw {
        let CodexInputItem::Message(message) = item else {
            continue;
        };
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
    // `raw` arrives newest-first; keep the newest warnings that fit.
    for line in lines {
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

/// Delayed user corrections before `until`, newest-first, excluding `first` and `current`:
/// mid-turn steers (`delivery = 'steer'`) and the first explicit human prompt
/// promoted after each prior compaction boundary.
fn correction_sequences(
    store: &EventStore,
    session: &SessionId,
    current: &MessageId,
    until: EventSeq,
    visible: &str,
    first: Option<EventSeq>,
) -> Result<Vec<EventSeq>, ProtectedMinimumError> {
    let until_i64 =
        i64::try_from(until.value()).map_err(|_| ProtectedMinimumError::BoundaryOutOfRange)?;
    let row_limit = i64::try_from(MAX_CONTINUATION_ROWS)
        .map_err(|_| ProtectedMinimumError::RowBoundOutOfRange)?;
    let mut collected = BTreeSet::new();

    // 1. All visible mid-turn human steers (`delivery = 'steer'`).
    let mut steer_stmt = store
        .connection()
        .prepare(&format!(
            "SELECT seq FROM session_message
             WHERE session_id = ?1 AND {visible}
               AND type = 'user' AND delivery = 'steer' AND id <> ?2 AND seq < ?3
             ORDER BY (seq < 0) DESC, seq DESC LIMIT ?4"
        ))
        .map_err(ProtectedMinimumError::Sqlite)?;
    let steer_rows = steer_stmt
        .query_map(
            (session.as_str(), current.as_str(), until_i64, row_limit),
            |row| row.get::<_, i64>(0),
        )
        .map_err(ProtectedMinimumError::Sqlite)?;
    for row in steer_rows {
        let seq = row.map_err(ProtectedMinimumError::Sqlite)?;
        let value = u64::try_from(seq).map_err(|_| ProtectedMinimumError::NegativeSequence)?;
        if first.is_none_or(|origin| origin.value() != value) {
            collected.insert(value);
        }
    }

    // 2. First explicit human prompt promoted after each prior compaction boundary.
    let anchor_limit = i64::try_from(MAX_COMPACTION_ANCHORS)
        .map_err(|_| ProtectedMinimumError::RowBoundOutOfRange)?;
    let mut cmp_stmt = store
        .connection()
        .prepare(&format!(
            "SELECT seq FROM event
             WHERE aggregate_family = 'session' AND aggregate_id = ?1 AND {visible}
               AND type IN ('session.compaction.ended.1', 'session.compaction.ended.2')
               AND seq < ?2
             ORDER BY seq DESC LIMIT ?3"
        ))
        .map_err(ProtectedMinimumError::Sqlite)?;
    let cmp_rows = cmp_stmt
        .query_map((session.as_str(), until_i64, anchor_limit), |row| {
            row.get::<_, i64>(0)
        })
        .map_err(ProtectedMinimumError::Sqlite)?;
    let mut next_user_stmt = store
        .connection()
        .prepare(&format!(
            "SELECT seq FROM session_message
             WHERE session_id = ?1 AND {visible}
               AND type = 'user' AND id <> ?2 AND seq > ?3 AND seq < ?4
             ORDER BY (seq < 0) DESC, seq ASC LIMIT 1"
        ))
        .map_err(ProtectedMinimumError::Sqlite)?;
    for row in cmp_rows {
        let cmp_seq = row.map_err(ProtectedMinimumError::Sqlite)?;
        let mut following = next_user_stmt
            .query_map(
                (session.as_str(), current.as_str(), cmp_seq, until_i64),
                |r| r.get::<_, i64>(0),
            )
            .map_err(ProtectedMinimumError::Sqlite)?;
        if let Some(next_row) = following.next() {
            let seq = next_row.map_err(ProtectedMinimumError::Sqlite)?;
            let value = u64::try_from(seq).map_err(|_| ProtectedMinimumError::NegativeSequence)?;
            if first.is_none_or(|origin| origin.value() != value) {
                collected.insert(value);
            }
        }
    }

    Ok(collected.into_iter().rev().map(EventSeq::new).collect())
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

/// Keep the opening of an input past its share of `budget`, where its
/// objective usually stands, with a reference to the full durable original.
pub(crate) fn bound_retained(message: &mut PromotedMessage, budget: SelectionBudget) -> bool {
    let framing = admission::message_charge("")
        .ok()
        .and_then(|units| usize::try_from(units).ok())
        .unwrap_or(usize::MAX);
    let size = |text: &str| match budget.units {
        Some(_) => escaped(text).saturating_add(framing),
        None => text.len(),
    };
    let bytes = message.text.len();
    if size(&message.text) <= budget.each {
        return false;
    }
    let note = shortened_note(message.input.as_str(), bytes, budget.history_tool);
    let room = budget.each.saturating_sub(size(&note));
    let keep = match budget.units {
        Some(_) => {
            let mut used = 0usize;
            message
                .text
                .char_indices()
                .find_map(|(at, ch)| {
                    used += escaped_len(ch);
                    (used > room).then_some(at)
                })
                .unwrap_or(bytes)
        }
        None => message.text.floor_char_boundary(room),
    };
    message.text.truncate(keep);
    message.text.push_str(&note);
    true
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
mod tests {
    use super::*;
    use grapt_session::inbox::{AdmitRequest, Inbox, PromoteScope, SyntheticAdmitRequest};
    use grapt_store::AggregateId;
    use grapt_types::{ClockAuthority, DeliveryMode, EventId, EventVersion, Timestamp};

    #[derive(Debug)]
    struct TestClock;
    impl ClockAuthority for TestClock {
        fn now(&self) -> Timestamp {
            Timestamp::from_millis(1_788_220_800_000)
        }
    }

    struct TestHost;
    impl ToolOutputFormatHost for TestHost {
        fn builtin_tools(&self) -> &'static [&'static str] {
            &[]
        }
        fn decode_permission_ask(
            &self,
            _: &serde_json::Value,
        ) -> Result<
            Option<crate::continuation::tool_outputs::PermissionAskRow>,
            Box<dyn std::error::Error + Send + Sync + 'static>,
        > {
            Ok(None)
        }
        fn replay_image(
            &self,
            _: &str,
        ) -> Result<
            (grapt_provider::CodexToolText, grapt_provider::InputImages),
            Box<dyn std::error::Error + Send + Sync + 'static>,
        > {
            Err("unused".into())
        }
        fn codemode_public_cause(
            &self,
            _: grapt_types::ToolFailureReason,
            _: &str,
        ) -> Option<String> {
            None
        }
        fn report_diagnostic(&self, _: String) {}
    }

    fn promote(
        inbox: &mut Inbox,
        session: &SessionId,
        id: &str,
        text: &str,
        delivery: DeliveryMode,
        synthetic: bool,
    ) -> Result<(), String> {
        let msg_id: MessageId = id
            .parse()
            .map_err(|e: grapt_types::IdError| e.to_string())?;
        let admit: EventId = format!("evt_a_{id}")
            .parse()
            .map_err(|e: grapt_types::IdError| e.to_string())?;
        let prom: EventId = format!("evt_p_{id}")
            .parse()
            .map_err(|e: grapt_types::IdError| e.to_string())?;
        if synthetic {
            inbox
                .admit_synthetic(SyntheticAdmitRequest {
                    event_id: &admit,
                    session,
                    input: &msg_id,
                    text,
                    description: None,
                    metadata: None,
                    delivery,
                    resume: true,
                    created_ms: 100,
                })
                .map_err(|e| e.to_string())?;
        } else {
            inbox
                .admit(AdmitRequest {
                    event_id: &admit,
                    session,
                    input: &msg_id,
                    text,
                    delivery,
                    resume: true,
                    created_ms: 100,
                })
                .map_err(|e| e.to_string())?;
        }
        inbox
            .promote_next(
                session,
                PromoteScope::InputAtIdle,
                &mut || prom.clone(),
                101,
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn record_compaction_marker(
        inbox: &mut Inbox,
        session: &SessionId,
        id: &str,
    ) -> Result<(), String> {
        let writer = inbox
            .store()
            .fencing_token(&AggregateId::Session(session.clone()))
            .map_err(|e| e.to_string())?;
        let cmp_evt: EventId = id
            .parse()
            .map_err(|e: grapt_types::IdError| e.to_string())?;
        let tx = inbox
            .store_mut()
            .governed_transaction()
            .map_err(|e| e.to_string())?;
        EventStore::append_within(
            &tx,
            grapt_store::AppendInput {
                id: &cmp_evt,
                aggregate: AggregateId::Session(session.clone()),
                writer,
                kind_name: "session.compaction.ended",
                version: EventVersion::new(2).ok_or("v2")?,
                created_ms: 102,
                data: &serde_json::json!({}),
            },
            &mut [],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?.discard();
        Ok(())
    }

    #[test]
    fn governing_objective_and_delayed_corrections_survive_20_plus_prompts_in_order(
    ) -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!("grapt-pm-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let artifacts = FilesystemArtifactStore::open(&dir, b"k".to_vec(), Box::new(TestClock))
            .map_err(|e| e.to_string())?;
        let mut store = EventStore::open_in_memory().map_err(|e| e.to_string())?;
        let session: SessionId = "ses_pm_order"
            .parse()
            .map_err(|e: grapt_types::IdError| e.to_string())?;
        store
            .elect_writer(&AggregateId::Session(session.clone()))
            .map_err(|e| e.to_string())?;
        let mut inbox = Inbox::new(store).map_err(|e| e.to_string())?;

        let objective = "GOVERNING OBJECTIVE: migrate parser to zero-copy";
        let steer = "CORRECTION STEER: preserve legacy wire framing";
        let post_cmp = "POST-COMPACTION CORRECTION: keep CLI flags";
        for (id, text, mode, syn) in [
            ("msg_0", objective, DeliveryMode::Queue, false),
            ("msg_syn", "synthetic wake", DeliveryMode::Queue, true),
            ("msg_steer", steer, DeliveryMode::Steer, false),
        ] {
            promote(&mut inbox, &session, id, text, mode, syn)?;
        }
        record_compaction_marker(&mut inbox, &session, "evt_cmp_1")?;
        promote(
            &mut inbox,
            &session,
            "msg_post",
            post_cmp,
            DeliveryMode::Queue,
            false,
        )?;
        for idx in 0..22 {
            let filler = format!("routine-{idx:02}: {}", "f".repeat(1200));
            promote(
                &mut inbox,
                &session,
                &format!("msg_r_{idx}"),
                &filler,
                DeliveryMode::Queue,
                false,
            )?;
        }
        promote(
            &mut inbox,
            &session,
            "msg_curr",
            "current ask",
            DeliveryMode::Queue,
            false,
        )?;

        let current: MessageId = "msg_curr"
            .parse()
            .map_err(|e: grapt_types::IdError| e.to_string())?;
        let budget = SelectionBudget {
            each: 16_384,
            total_tokens: 4_096,
            units: None,
            history_tool: true,
        };
        let selected = select_retained_users(
            &inbox,
            &artifacts,
            &TestHost,
            (&session, &current),
            EventSeq::new(u64::MAX >> 1),
            budget,
        )
        .map_err(|e| e.to_string())?;
        let texts: Vec<&str> = selected
            .items
            .iter()
            .filter_map(|item| match item {
                CodexInputItem::Message(m) => Some(m.content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(texts.first().copied(), Some(objective));
        let steer_pos = texts.iter().position(|t| *t == steer).ok_or("steer")?;
        let post_pos = texts.iter().position(|t| *t == post_cmp).ok_or("post")?;
        let newest_pos = texts
            .iter()
            .position(|t| t.starts_with("routine-21:"))
            .ok_or("newest")?;
        assert!(0 < steer_pos && steer_pos < post_pos && post_pos < newest_pos);
        assert!(!texts.iter().any(|t| t.contains("synthetic wake")));
        let origin_id: MessageId = "msg_0"
            .parse()
            .map_err(|e: grapt_types::IdError| e.to_string())?;
        let dedup = select_retained_users(
            &inbox,
            &artifacts,
            &TestHost,
            (&session, &origin_id),
            EventSeq::new(3),
            budget,
        )
        .map_err(|e| e.to_string())?;
        assert!(dedup.items.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn consolidated_uncertainty_notice_bounds_many_unknown_effects_to_one_item(
    ) -> Result<(), String> {
        let mut store = EventStore::open_in_memory().map_err(|e| e.to_string())?;
        let session: SessionId = "ses_pm_unc"
            .parse()
            .map_err(|e: grapt_types::IdError| e.to_string())?;
        store
            .elect_writer(&AggregateId::Session(session.clone()))
            .map_err(|e| e.to_string())?;
        assert!(
            consolidated_uncertainty_notice(&store, &session, EventSeq::new(100))
                .map_err(|e| e.to_string())?
                .is_none()
        );
        let writer = store
            .fencing_token(&AggregateId::Session(session.clone()))
            .map_err(|e| e.to_string())?;
        let tx = store.governed_transaction().map_err(|e| e.to_string())?;
        for idx in 0..12 {
            let evt: EventId = format!("evt_u_{idx}")
                .parse()
                .map_err(|e: grapt_types::IdError| e.to_string())?;
            let data = serde_json::json!({
                "attempt": "att_1",
                "call": format!("call_unknown_{idx:02}"),
                "outcome": {"kind": "failed", "reason": "effect-unknown"}
            });
            EventStore::append_within(
                &tx,
                grapt_store::AppendInput {
                    id: &evt,
                    aggregate: AggregateId::Session(session.clone()),
                    writer,
                    kind_name: "session.tool.terminal",
                    version: EventVersion::new(1).ok_or("v1")?,
                    created_ms: 100 + idx,
                    data: &data,
                },
                &mut [],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?.discard();
        let notice = consolidated_uncertainty_notice(&store, &session, EventSeq::new(100))
            .map_err(|e| e.to_string())?
            .ok_or("expected consolidated notice")?;
        let CodexInputItem::Message(msg) = notice else {
            return Err("expected user message".into());
        };
        assert!(msg.content.starts_with(UNCERTAINTY_NOTICE_HEADER));
        assert!(msg.content.len() <= MAX_UNCERTAINTY_NOTICE_BYTES);
        assert!(msg.content.contains(EARLIER_UNKNOWN_MARKER));
        assert!(msg.content.contains("call_unknown_11"));
        Ok(())
    }
}
