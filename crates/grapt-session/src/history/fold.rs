//! Deterministic fold of recorded history facts.
use super::kinds::BINDING_EVIDENCE_KINDS;
use super::model::{
    AssistantMessage, CapturedContentItem, CommittedPosition, HistoryError, HistoryRow,
    MessageContent, StepTerminal,
};
use super::omission::{HistoryOmission, HistoryOmissionClass};
use grapt_event::{session_message, session_step_ended, session_step_failed};
use grapt_types::{
    ContentKind, ContentOrdinal, MessageId, PhysicalAttemptId, RecordedAttemptUsage, StepNumber,
    ToolCallId,
};
use serde_json::Value;
use std::collections::HashMap;

pub(super) mod stored;

/// The accumulating fold.
///
/// `Default` is deliberate and safe: an empty fold is an empty history, which
/// is the truthful answer for a Session that has produced nothing. That is not
/// the case for a durable OWNER, which must not have a zero-argument
/// constructor — this type writes nothing.
#[derive(Debug, Default)]
pub struct MessageHistory {
    order: Vec<MessageId>,
    messages: HashMap<MessageId, Opened>,
    items: HashMap<MessageId, Vec<CapturedContentItem>>,
    terminals: HashMap<u32, StepTerminal>,
    terminal_positions: HashMap<u32, CommittedPosition>,
    completion_observations: HashMap<u32, grapt_event::session_step_observed::CompletionObservedAt>,
    /// Content items whose opening fact is not in the folded range. A measured
    /// fact about head compaction, not a failure — see the module docs.
    orphaned_items: u64,
    /// Rows or replay steps this fold could not read and therefore left out,
    /// in sequence order. A shorter transcript must never be reported as a
    /// complete one, so each omission is carried and surfaced. See
    /// [`HistoryOmission`].
    omissions: Vec<HistoryOmission>,
    /// Usage observations, latest phase last, keyed by attempt. Kept in
    /// observation order so a reconciliation is visibly a LATER fact rather
    /// than an overwrite of an earlier one.
    /// Keyed by the OWNER type, never by its text. `PhysicalAttemptId` is
    /// hashable, so a `String` key bought nothing and cost the property the
    /// project enforces mechanically: an attempt identity that has been
    /// flattened to text can be built from any string, and the read model then
    /// has a second, unvalidated way to name an attempt.
    usage: HashMap<PhysicalAttemptId, Vec<RecordedAttemptUsage>>,
    usage_positions: HashMap<PhysicalAttemptId, Vec<CommittedPosition>>,
    // Explicit durable message/attempt bindings, in first-observed order.
    // A pre-visibility retry can open a block under the existing Step message.
    message_attempts: HashMap<MessageId, Vec<PhysicalAttemptId>>,
    attempt_messages: HashMap<PhysicalAttemptId, MessageId>,
    /// The message that carries each model-visible tool call, so a tool
    /// terminal can bind a retry that produced only tool calls.
    call_messages: HashMap<ToolCallId, MessageId>,
}

#[derive(Debug, Clone)]
pub(super) struct Opened {
    pub(super) selection: Option<session_message::AssistantSelection>,
    pub(super) attempt: PhysicalAttemptId,
    pub(super) step: StepNumber,
    seq: u64,
    pub(super) committed: Option<CommittedPosition>,
}

impl MessageHistory {
    /// Folds one durable row.
    ///
    /// Rows this history does not own return `Ok(())` untouched: the log is one
    /// family-tagged union and the inbox, permission, form and campaign
    /// clusters are not this fold's business.
    pub fn apply(&mut self, row: HistoryRow<'_>) -> Result<(), HistoryError> {
        self.apply_committed(row, None)
    }

    pub(super) fn apply_committed(
        &mut self,
        row: HistoryRow<'_>,
        committed: Option<CommittedPosition>,
    ) -> Result<(), HistoryError> {
        let (seq, kind_name, data) = (row.seq, row.kind_name, row.data);
        let applied = match (row.kind_name, row.kind_version) {
            ("session.assistant-message.opened", 1 | 2) => self.open(row, committed),
            ("session.content-block.opened", 1) => self.open_block(row),
            ("session.content.appended", 1) => self.append(row, committed),
            ("session.usage.observed", 1) => self.observe(row, committed, true),
            ("session.usage.observed", 2) => self.observe(row, committed, false),
            ("session.step.ended", 2 | 3) => self.end(row, committed),
            ("session.step.failed", 2 | 3) => self.fail(row, committed),
            // Binding evidence, not an owned kind.
            (name, 1) if BINDING_EVIDENCE_KINDS.contains(&name) => self.bind_tool_attempt(row),
            // Every other (name, version) pair — including an owned name at a
            // version this fold does not read, which is how the ORACLE's v1
            // spellings arrive — is not this fold's business. Refusing those
            // would break a migrated history that legitimately carries them.
            _ => return Ok(()),
        };
        // A row this fold OWNS but cannot decode costs that one item and is
        // recorded, never the whole transcript: the writer is allowed to be
        // wrong and the reader must still answer. A structural contradiction is
        // a different fact and keeps refusing — two items at one ordinal, a
        // reopened message or a resurrected Step terminal says the log as a
        // whole cannot be read as this history, and degrading it would hide
        // exactly the defect the fold exists to catch.
        match applied {
            Err(error) if matches!(error, HistoryError::Payload { .. }) => {
                self.record_unreadable(seq, kind_name, data, &error);
                Ok(())
            }
            other => other,
        }
    }

    fn open(
        &mut self,
        row: HistoryRow<'_>,
        committed: Option<CommittedPosition>,
    ) -> Result<(), HistoryError> {
        let fact = match row.kind_version {
            2 => session_message::decode_opened_v2(row.data),
            _ => session_message::decode_opened(row.data),
        }
        .map_err(|source| HistoryError::Payload {
            kind: "session.assistant-message.opened.1",
            seq: row.seq,
            reason: source.to_string(),
        })?;
        let message = fact.message().clone();
        if self.messages.contains_key(&message) {
            return Err(HistoryError::ReopenedMessage {
                message: message.as_str().to_owned(),
                seq: row.seq,
            });
        }
        self.bind_attempt(&message, fact.attempt(), row.seq)?;
        self.order.push(message.clone());
        self.messages.insert(
            message,
            Opened {
                selection: fact.selection().cloned(),
                attempt: fact.attempt().clone(),
                step: fact.step(),
                seq: row.seq,
                committed,
            },
        );
        Ok(())
    }

    fn bind_attempt(
        &mut self,
        message: &MessageId,
        attempt: &PhysicalAttemptId,
        seq: u64,
    ) -> Result<(), HistoryError> {
        if self
            .attempt_messages
            .get(attempt)
            .is_some_and(|prior| prior != message)
        {
            return Err(HistoryError::Contradiction {
                kind: "session.content-block.opened",
                seq,
                reason: "one Physical Attempt cannot belong to two assistant messages".into(),
            });
        }
        self.attempt_messages
            .insert(attempt.clone(), message.clone());
        let attempts = self.message_attempts.entry(message.clone()).or_default();
        if !attempts.contains(attempt) {
            attempts.push(attempt.clone());
        }
        Ok(())
    }

    /// A pre-visibility retry that produces only tool calls opens no content
    /// block, so its tool terminals are the durable evidence that the retried
    /// attempt belongs to the Step's message — and that its usage is the
    /// message's. Only a call already appended to a message binds; nested
    /// CodeMode calls and summary attempts never do. An attempt already bound to
    /// another message is left alone. A corrupt terminal is absent evidence
    /// for every reader (`StoredTerminal`): here it leaves usage absent, not wrong.
    fn bind_tool_attempt(&mut self, row: HistoryRow<'_>) -> Result<(), HistoryError> {
        let Ok(fact) = grapt_event::session_tool_terminal::decode(row.data) else {
            return Ok(());
        };
        let Some(message) = self.call_messages.get(fact.call()).cloned() else {
            return Ok(());
        };
        if self
            .attempt_messages
            .get(fact.attempt())
            .is_some_and(|bound| bound != &message)
        {
            return Ok(());
        }
        self.bind_attempt(&message, fact.attempt(), row.seq)
    }

    fn open_block(&mut self, row: HistoryRow<'_>) -> Result<(), HistoryError> {
        let fact = session_message::decode_block_opened(row.data).map_err(|source| {
            HistoryError::Payload {
                kind: "session.content-block.opened.1",
                seq: row.seq,
                reason: source.to_string(),
            }
        })?;
        self.bind_attempt(fact.message(), fact.attempt(), row.seq)
    }

    fn append(
        &mut self,
        row: HistoryRow<'_>,
        committed: Option<CommittedPosition>,
    ) -> Result<(), HistoryError> {
        let fact =
            session_message::decode_appended(row.data).map_err(|source| HistoryError::Payload {
                kind: "session.content.appended.1",
                seq: row.seq,
                reason: source.to_string(),
            })?;
        let message = fact.message().clone();
        if !self.messages.contains_key(&message) {
            self.orphaned_items = self.orphaned_items.saturating_add(1);
        }
        if let ContentKind::Tool { call } = fact.item().kind() {
            self.call_messages.insert(call.clone(), message.clone());
        }
        let ordinal = fact.item().ordinal();
        let items = self.items.entry(message.clone()).or_default();
        if items.iter().any(|held| held.item.ordinal() == ordinal) {
            return Err(HistoryError::DuplicateOrdinal {
                message: message.as_str().to_owned(),
                ordinal: ordinal.value(),
            });
        }
        items.push(CapturedContentItem {
            item: fact.item().clone(),
            disposition: fact.disposition(),
            committed,
        });
        Ok(())
    }

    fn observe(
        &mut self,
        row: HistoryRow<'_>,
        committed: Option<CommittedPosition>,
        legacy_v1: bool,
    ) -> Result<(), HistoryError> {
        let (attempt, usage) = if legacy_v1 {
            let fact = session_message::decode_observed_v1(row.data).map_err(|source| {
                HistoryError::Payload {
                    kind: "session.usage.observed.1",
                    seq: row.seq,
                    reason: source.to_string(),
                }
            })?;
            (
                fact.attempt().clone(),
                RecordedAttemptUsage::LegacyV1(fact.usage().clone()),
            )
        } else {
            let fact = session_message::decode_observed(row.data).map_err(|source| {
                HistoryError::Payload {
                    kind: "session.usage.observed.2",
                    seq: row.seq,
                    reason: source.to_string(),
                }
            })?;
            (
                fact.attempt().clone(),
                RecordedAttemptUsage::V2(fact.usage().clone()),
            )
        };
        self.usage.entry(attempt.clone()).or_default().push(usage);
        if let Some(committed) = committed {
            self.usage_positions
                .entry(attempt)
                .or_default()
                .push(committed);
        }
        Ok(())
    }

    fn end(
        &mut self,
        row: HistoryRow<'_>,
        committed: Option<CommittedPosition>,
    ) -> Result<(), HistoryError> {
        let (fact, completed_at) = if row.kind_version == 3 {
            let observed =
                grapt_event::session_step_observed::decode_ended(row.data).map_err(|source| {
                    HistoryError::Payload {
                        kind: "session.step.ended.3",
                        seq: row.seq,
                        reason: source.to_string(),
                    }
                })?;
            (*observed.fact(), Some(observed.completed_at()))
        } else {
            let fact =
                session_step_ended::decode(row.data).map_err(|source| HistoryError::Payload {
                    kind: "session.step.ended.2",
                    seq: row.seq,
                    reason: source.to_string(),
                })?;
            (fact, None)
        };
        self.settle(
            fact.step(),
            StepTerminal::Ended {
                completion: fact.completion(),
            },
            row.seq,
            committed,
            completed_at,
        )
    }

    fn fail(
        &mut self,
        row: HistoryRow<'_>,
        committed: Option<CommittedPosition>,
    ) -> Result<(), HistoryError> {
        let (fact, completed_at) = if row.kind_version == 3 {
            let observed =
                grapt_event::session_step_observed::decode_failed(row.data).map_err(|source| {
                    HistoryError::Payload {
                        kind: "session.step.failed.3",
                        seq: row.seq,
                        reason: source.to_string(),
                    }
                })?;
            (observed.fact().clone(), Some(observed.completed_at()))
        } else {
            let fact =
                session_step_failed::decode(row.data).map_err(|source| HistoryError::Payload {
                    kind: "session.step.failed.2",
                    seq: row.seq,
                    reason: source.to_string(),
                })?;
            (fact, None)
        };
        self.settle(
            fact.step(),
            StepTerminal::Failed {
                reason: fact.reason().clone(),
            },
            row.seq,
            committed,
            completed_at,
        )
    }

    /// A Step settles ONCE.
    ///
    /// The second terminal is refused even when it is byte-identical to the
    /// first. An idempotent RETRY never reaches here — the store reconciles it
    /// at the append chokepoint and it appears in the log exactly once — so a
    /// second row at a different sequence is a second FACT, and a fold that
    /// tolerated it would report a resurrected Step as ordinary history.
    fn settle(
        &mut self,
        step: StepNumber,
        terminal: StepTerminal,
        seq: u64,
        committed: Option<CommittedPosition>,
        completed_at: Option<grapt_event::session_step_observed::CompletionObservedAt>,
    ) -> Result<(), HistoryError> {
        if self.terminals.contains_key(&step.value()) {
            return Err(HistoryError::ResurrectedTerminal {
                step: step.value(),
                seq,
            });
        }
        if let Some(at) = completed_at {
            if self.messages.values().any(|opened| {
                opened.step == step
                    && opened
                        .committed
                        .as_ref()
                        .is_some_and(|position| at.as_millis() < position.created_ms)
            }) {
                return Err(HistoryError::Contradiction {
                    kind: "session.step.completion",
                    seq,
                    reason: "completion observation precedes assistant opening".into(),
                });
            }
            self.completion_observations.insert(step.value(), at);
        }
        self.terminals.insert(step.value(), terminal);
        if let Some(committed) = committed {
            self.terminal_positions.insert(step.value(), committed);
        }
        Ok(())
    }

    /// Content items whose opening fact was outside the folded range.
    pub fn orphaned_items(&self) -> u64 {
        self.orphaned_items
    }

    /// Every usage observation for one attempt, in observation order.
    pub fn usage_for(&self, attempt: &PhysicalAttemptId) -> &[RecordedAttemptUsage] {
        match self.usage.get(attempt) {
            Some(observations) => observations,
            None => &[],
        }
    }

    /// Session accounting includes every recorded attempt, including failed
    /// requests that produced no block and therefore have no visible message.
    /// Reconcile each attempt independently; phases of distinct attempts must
    /// never overwrite one another's billable counts.
    pub fn usage_attempts(
        &self,
    ) -> impl Iterator<Item = (&PhysicalAttemptId, &[RecordedAttemptUsage])> {
        self.usage
            .iter()
            .map(|(attempt, observations)| (attempt, observations.as_slice()))
    }

    pub(super) fn attempts(&self) -> impl Iterator<Item = &PhysicalAttemptId> {
        self.attempt_messages
            .keys()
            .chain(self.usage_without_message())
    }

    pub(super) fn attempt_count(&self) -> usize {
        self.attempt_messages.len() + self.usage_without_message().count()
    }

    fn usage_without_message(&self) -> impl Iterator<Item = &PhysicalAttemptId> {
        self.usage
            .keys()
            .filter(|attempt| !self.attempt_messages.contains_key(*attempt))
    }

    pub(super) fn opening_for(&self, attempt: &PhysicalAttemptId) -> Option<&Opened> {
        self.attempt_messages
            .get(attempt)
            .and_then(|message| self.messages.get(message))
    }

    pub(super) fn step_terminal(&self, step: StepNumber) -> Option<&StepTerminal> {
        self.terminals.get(&step.value())
    }

    pub(super) fn terminal_position(&self, step: StepNumber) -> Option<&CommittedPosition> {
        self.terminal_positions.get(&step.value())
    }

    pub(super) fn completion_at(
        &self,
        step: StepNumber,
    ) -> Option<grapt_event::session_step_observed::CompletionObservedAt> {
        self.completion_observations.get(&step.value()).copied()
    }

    fn message_usage_attempt(&self, message: &MessageId) -> Option<&PhysicalAttemptId> {
        self.message_attempts
            .get(message)
            .and_then(|attempts| attempts.last())
    }

    fn message_usage_positions(
        &self,
        message: &MessageId,
    ) -> impl Iterator<Item = &CommittedPosition> {
        self.message_attempts
            .get(message)
            .into_iter()
            .flatten()
            .flat_map(|attempt| self.usage_positions.get(attempt).into_iter().flatten())
    }

    /// The newest typed Step-terminal commit, independent of whether that Step
    /// opened an assistant message.
    ///
    /// A pre-first-fragment failure has a durable `session.step.failed.2` fact
    /// but no `session.assistant-message.opened.1` fact. Consumers that walk
    /// [`Self::messages`] cannot see that terminal and are tempted to fall back
    /// to an older admission position. Keeping terminal positions on the
    /// Session fold makes absence truthful without coupling terminal identity
    /// to provider content.
    pub fn latest_terminal_committed(&self) -> Option<&CommittedPosition> {
        self.terminal_positions
            .values()
            .max_by_key(|committed| committed.seq)
    }

    /// The folded history, in the order the messages were opened.
    ///
    /// Building the ordered sequences happens HERE rather than during the fold
    /// because an ordinal gap is only knowable once every item has arrived: a
    /// fold that refused a gap as it saw one would refuse every out-of-order
    /// arrival, and the log does not promise the store's append order matches
    /// the ordinal order for items written in one transaction.
    pub fn messages(&self) -> Result<Vec<AssistantMessage>, HistoryError> {
        let mut out = Vec::with_capacity(self.order.len());
        for message in &self.order {
            let opened = match self.messages.get(message) {
                Some(opened) => opened,
                // Structurally unreachable: `order` and `messages` are written
                // together in `open`. Represented rather than unwrapped.
                None => continue,
            };
            let content = match self.items.get(message) {
                None => None,
                Some(items) => {
                    let mut items = items.clone();
                    items.sort_by_key(|held| held.item.ordinal().value());
                    Some(
                        MessageContent::new(items).ok_or_else(|| HistoryError::SparseContent {
                            message: message.as_str().to_owned(),
                        })?,
                    )
                }
            };
            let updated = self.message_updated(opened, message);
            let usage_attempt = self
                .message_usage_attempt(message)
                .unwrap_or(&opened.attempt);
            out.push(AssistantMessage {
                selection: opened.selection.clone(),
                message: message.clone(),
                attempt: opened.attempt.clone(),
                step: opened.step,
                opened_at_seq: opened.seq,
                opened: opened.committed.clone(),
                content,
                terminal: self.terminals.get(&opened.step.value()).cloned(),
                terminal_committed: self.terminal_positions.get(&opened.step.value()).cloned(),
                completed_at: self
                    .completion_observations
                    .get(&opened.step.value())
                    .copied(),
                usage_attempt: usage_attempt.clone(),
                usage: self.usage.get(usage_attempt).cloned().unwrap_or_default(),
                updated_ms: self.message_updated_ms(opened, message),
                updated,
            });
        }
        Ok(out)
    }

    fn message_updated(&self, opened: &Opened, message: &MessageId) -> Option<CommittedPosition> {
        let opening = opened.committed.iter();
        let content = self
            .items
            .get(message)
            .into_iter()
            .flatten()
            .filter_map(|held| held.committed.as_ref());
        let usage = self.message_usage_positions(message);
        let terminal = self
            .terminal_positions
            .get(&opened.step.value())
            .into_iter();
        opening
            .chain(content)
            .chain(usage)
            .chain(terminal)
            .max_by_key(|committed| committed.seq)
            .cloned()
    }

    fn message_updated_ms(&self, opened: &Opened, message: &MessageId) -> Option<i64> {
        let opening = opened.committed.as_ref().map(|held| held.created_ms);
        let content = self
            .items
            .get(message)
            .into_iter()
            .flatten()
            .filter_map(|held| {
                held.committed
                    .as_ref()
                    .map(|committed| committed.created_ms)
            });
        let usage = self
            .message_usage_positions(message)
            .map(|committed| committed.created_ms);
        let terminal = self
            .terminal_positions
            .get(&opened.step.value())
            .map(|committed| committed.created_ms);
        opening
            .into_iter()
            .chain(content)
            .chain(usage)
            .chain(terminal)
            .max()
    }

    /// The first ordinal a new content item for this message may claim.
    ///
    /// Used by the durable owner to stamp the next item. Derived from what is
    /// DURABLE rather than from a counter the owner keeps, so a restarted
    /// owner resumes at the true position instead of overwriting ordinal zero.
    pub fn next_ordinal(&self, message: &MessageId) -> ContentOrdinal {
        let highest = self
            .items
            .get(message)
            .and_then(|items| items.iter().map(|held| held.item.ordinal().value()).max());
        match highest {
            None => ContentOrdinal::FIRST,
            Some(value) => ContentOrdinal::new(value.saturating_add(1)),
        }
    }
}

impl MessageHistory {
    /// Whether one stored row's payload decodes as the contract its kind
    /// names, decided by the fold's own dispatch.
    ///
    /// The gap scan asks this instead of folding the whole range: a fresh fold
    /// carries no state, so the probe is O(1) in memory and cannot disagree
    /// with [`MessageHistory::apply`] about what a decodable payload is.
    ///
    /// The answer is the probe's own OMISSION, never an escaping error:
    /// [`MessageHistory::apply`] already degrades an undecodable owned payload
    /// to a recorded gap and answers `Ok(())`, so inspecting the returned
    /// error would classify every such payload as readable. A structural
    /// contradiction is not a decode failure and still answers `true`; the
    /// real read refuses it rather than reporting it as a gap.
    pub fn payload_is_readable(kind_name: &str, kind_version: u32, data: &Value) -> bool {
        let mut probe = Self::default();
        let applied = probe.apply(HistoryRow {
            seq: 0,
            kind_name,
            kind_version,
            data,
        });
        match applied {
            Ok(()) => probe.omissions.is_empty(),
            Err(error) => !matches!(error, HistoryError::Payload { .. }),
        }
    }
}

impl MessageHistory {
    /// Every fact this fold left out because it could not be read, in sequence
    /// order. Empty means the transcript is complete; it never means "nothing
    /// was checked".
    pub fn omissions(&self) -> &[HistoryOmission] {
        &self.omissions
    }

    /// Record one fact the fold left out. The reader calls this instead of
    /// refusing the whole read, so one bad row costs that item and is named.
    pub fn omit(&mut self, omission: HistoryOmission) {
        self.omissions.push(omission);
    }

    /// Record the outcome of one row whose payload did not decode.
    ///
    /// The caller reaches this only for [`HistoryError::Payload`]: a structural
    /// contradiction (two items at one ordinal, an attempt in two messages, a
    /// terminal that precedes its opening) still refuses, because degrading it
    /// would present an unreadable transcript as a merely shorter one.
    fn record_unreadable(&mut self, seq: u64, kind_name: &str, data: &Value, error: &HistoryError) {
        // Attribute the gap to a message where the payload proves one, so a
        // replay can drop that message's tool pairs rather than send a provider
        // an orphaned call or result.
        let message = self.omitted_message(kind_name, data);
        self.omit(HistoryOmission {
            seq,
            kind: kind_name.to_owned(),
            class: HistoryOmissionClass::Undecodable,
            detail: error.to_string(),
            message,
        });
    }

    /// The message an unreadable row belongs to, when its payload still yields
    /// the identity. A payload that cannot even name its message is unattached,
    /// and a usage row is attached through the attempt it names.
    fn omitted_message(&self, kind_name: &str, data: &Value) -> Option<MessageId> {
        match kind_name {
            "session.content-block.opened" => session_message::decode_block_opened(data)
                .ok()
                .map(|fact| fact.message().clone()),
            "session.content.appended" => session_message::decode_appended(data)
                .ok()
                .map(|fact| fact.message().clone()),
            "session.assistant-message.opened" => session_message::decode_opened_v2(data)
                .or_else(|_| session_message::decode_opened(data))
                .ok()
                .map(|fact| fact.message().clone()),
            "session.usage.observed" => session_message::decode_observed(data)
                .ok()
                .and_then(|fact| self.attempt_messages.get(fact.attempt()).cloned()),
            _ => None,
        }
    }
}
