//! Durable instruction application service and rebuildable Session-owned cache.
//!
//! The durable log contains only changed source keys and content hashes. Blob
//! values are content-addressed once. The ordered Session log and blob table
//! reproduce the `instruction_state` fold cache.

use crate::instruction::InstructionDeltaError;
use grapt_store::{AggregateId, AppendInput, Appended, EventStore, WriteError};
use grapt_types::{
    EventId, EventSeq, EventVersion, ForkBoundaryError, ForkLineageError, InstructionEpoch,
    InstructionHash, InstructionKey, SessionId,
};
use serde_json::Value;
use std::collections::BTreeMap;

mod decode;
mod history;
mod inspect;
mod projection;
mod request_history;
mod storage;

use history::{
    check_cache, decode_observations, decode_required, fold_history, resolve_delta, resolve_map,
    write_folded_state, CacheStatus, Fold, Observed,
};
pub use projection::InstructionProjector;
use storage::{
    decode_entry, ensure_tables, insert_blob, instruction_event_data, load_blob, load_entry,
};

#[derive(Debug, Clone, PartialEq)]
pub enum InstructionValue {
    Text(String),
    Structured(Value),
}

impl InstructionValue {
    fn stored(&self) -> String {
        match self {
            Self::Text(value) => value.clone(),
            Self::Structured(value) => grapt_store::event::canonical_string(value),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SourceObservation {
    /// Retain the first available value for this Session, including across
    /// instruction-epoch changes. Used for a model's immutable tool catalog.
    AvailableOnce {
        key: InstructionKey,
        value: InstructionValue,
    },
    /// Retain the first available value within the current instruction epoch,
    /// refreshing after compaction, rewind, or move so cache prefixes stay
    /// stable within an epoch without freezing values for a Session's lifetime.
    AvailableForEpoch {
        key: InstructionKey,
        value: InstructionValue,
    },
    /// Write the value only as an instruction epoch begins: the Session's
    /// first instructions, or the first after compaction, rewind, or move.
    /// Within an epoch neither a missing nor a different value is written.
    AvailableAtEpochStart {
        key: InstructionKey,
        value: InstructionValue,
    },
    Available {
        key: InstructionKey,
        value: InstructionValue,
    },
    Unavailable {
        key: InstructionKey,
    },
    Removed {
        key: InstructionKey,
    },
    /// Remove the value only as an instruction epoch begins. Within an epoch
    /// it stays, like one [`Self::AvailableAtEpochStart`] would replace.
    RemovedAtEpochStart {
        key: InstructionKey,
    },
}

impl SourceObservation {
    fn key(&self) -> &InstructionKey {
        match self {
            Self::Available { key, .. }
            | Self::AvailableOnce { key, .. }
            | Self::AvailableForEpoch { key, .. }
            | Self::AvailableAtEpochStart { key, .. }
            | Self::Unavailable { key }
            | Self::Removed { key }
            | Self::RemovedAtEpochStart { key } => key,
        }
    }
}

#[derive(Debug)]
pub struct RefreshInput {
    pub event: EventId,
    pub session: SessionId,
    pub created_ms: i64,
    /// Sources that must be observed before the first complete delta commits.
    pub required: Vec<InstructionKey>,
    /// Missing keys mean "not sampled". `Unavailable` is explicit and retains
    /// the prior value after initialization.
    pub observations: Vec<SourceObservation>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshOutcome {
    Updated { seq: EventSeq, changed: usize },
    Unchanged,
}

/// A committed refresh and what its input was chosen from.
#[derive(Debug)]
pub struct RecordedRefresh {
    pub outcome: RefreshOutcome,
    /// What the Session recorded before the refresh, in the order asked for.
    pub recorded: Vec<RecordedValue>,
    /// Changes the open epoch does not take, which the next one begins with.
    pub held_back: Vec<InstructionChange>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedInstruction {
    pub key: InstructionKey,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstructionChange {
    Value(ResolvedInstruction),
    Removed { key: InstructionKey },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstructionUpdate {
    pub seq: EventSeq,
    pub changes: Vec<InstructionChange>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstructionHistory {
    pub epoch: InstructionEpoch,
    pub through: EventSeq,
    pub initial: Vec<ResolvedInstruction>,
    pub updates: Vec<InstructionUpdate>,
    /// Journal rows this read could not decode and left out of the fold.
    pub skipped: Vec<SkippedInstructionEvent>,
}

impl InstructionHistory {
    /// No row of the journal could be read: `None` when there were none, else
    /// an empty history that still names every skipped row.
    pub(in crate::instruction) fn unreadable(
        skipped: Vec<SkippedInstructionEvent>,
    ) -> Option<Self> {
        (!skipped.is_empty()).then(|| Self {
            epoch: InstructionEpoch::FIRST,
            through: EventSeq::FIRST,
            initial: Vec::new(),
            updates: Vec::new(),
            skipped,
        })
    }
}

/// One instruction journal row a fold could not decode, for example one an
/// older or newer writer left. The fold goes on without it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedInstructionEvent {
    pub session: SessionId,
    pub seq: Option<EventSeq>,
    pub reason: String,
}

impl std::fmt::Display for SkippedInstructionEvent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.seq {
            Some(seq) => write!(
                formatter,
                "session {} seq {}: {}",
                self.session,
                seq.value(),
                self.reason
            ),
            None => write!(formatter, "session {}: {}", self.session, self.reason),
        }
    }
}

/// Current applicable values, and the journal rows the read left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentInstructions {
    /// `None` when the Session has no active instruction history.
    pub values: Option<Vec<ResolvedInstruction>>,
    pub skipped: Vec<SkippedInstructionEvent>,
}

/// What a Session's instructions record for one key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordedValue {
    /// The Session has never had instructions: it is new.
    Never,
    /// Its instructions, or the last ones a move or rewind cleared, lack it.
    Absent,
    Present(String),
    /// Journal rows could not be read, so what it records is unknown.
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryOutcome {
    Applied,
    Unchanged,
}

#[derive(Debug, thiserror::Error)]
pub enum InstructionError {
    #[error("instruction entry exceeds {bound}")]
    EntryBound { bound: &'static str },
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("event store: {0}")]
    Store(#[from] WriteError),
    #[error("event decode: {0}")]
    Decode(#[from] grapt_store::DecodeError),
    #[error("instruction state is corrupt: {reason}")]
    Corruption { reason: String },
    #[error("instruction state is corrupt: {field} is invalid JSON: {source}")]
    CacheJson {
        field: &'static str,
        #[source]
        source: serde_json::Error,
    },
    #[error("instruction state is corrupt: {field} contains an invalid hash for {key}: {source}")]
    CacheHash {
        field: &'static str,
        key: InstructionKey,
        #[source]
        source: grapt_types::instruction::InstructionHashParseError,
    },
    #[error("instruction state is corrupt: {0}")]
    RequestBlobHash(#[source] grapt_types::instruction::InstructionHashParseError),
    #[error("instruction state is corrupt: instruction blob {hash} {source}")]
    BlobUtf8 {
        hash: InstructionHash,
        #[source]
        source: std::str::Utf8Error,
    },
    #[error("instruction state is corrupt: {field} has an invalid identity: {source}")]
    CorruptIdentity {
        field: String,
        #[source]
        source: grapt_types::IdError,
    },
    #[error("instruction state is corrupt: session.compaction.ended.2 payload is invalid: {0}")]
    CompactionPayload(#[source] grapt_store::event::session_compaction::PayloadError),
    #[error("instruction state is corrupt: {0}")]
    RevertPayload(#[source] grapt_store::event::session_revert::PayloadError),

    #[error("initial instruction discovery is incomplete for {keys:?}")]
    InitialIncomplete { keys: Vec<String> },
    #[error("instruction observation repeats source {key}")]
    DuplicateObservation { key: String },
    #[error("required instruction source repeats {key}")]
    DuplicateRequired { key: String },
    #[error("instruction-relevant event {kind}.{version} is unsupported")]
    UnsupportedVersion { kind: String, version: u32 },
    #[error("instruction entry time {updated_ms} precedes its prior time {prior_ms}")]
    TimeRegression { prior_ms: i64, updated_ms: i64 },
    #[error("instruction delta: {0}")]
    Delta(#[from] InstructionDeltaError),
    /// A durable `session.forked` fact did not satisfy the promoted boundary
    /// law. Typed rather than folded into `Corruption` so the exact refusal
    /// survives the seam.
    #[error("instruction fork boundary: {0}")]
    ForkBoundary(#[from] ForkBoundaryError),
    /// The fork chain itself was refused while walking it.
    #[error("instruction fork lineage: {0}")]
    ForkLineage(#[from] ForkLineageError),
}

/// What a refresh writes and what it leaves to the next instruction epoch.
#[derive(Default)]
struct Settled {
    changed: BTreeMap<InstructionKey, Option<InstructionHash>>,
    held_back: Vec<InstructionChange>,
    /// Whether an event must close the boundary even if nothing changed.
    seal_epoch: bool,
}

/// Judge each observation against the values `next` begins with, storing the
/// text of every value it takes.
fn settle(
    tx: &rusqlite::Transaction<'_>,
    observations: BTreeMap<InstructionKey, Observed>,
    mut next: BTreeMap<InstructionKey, InstructionHash>,
    mid_epoch: bool,
    after_compaction: bool,
) -> Result<Settled, InstructionError> {
    let mut settled = Settled::default();
    for (key, observation) in observations {
        match observation {
            Observed::Available { hash, value, pin } => {
                let per_epoch = matches!(
                    pin,
                    history::ObservationPin::OncePerEpoch | history::ObservationPin::EpochStart
                );
                settled.seal_epoch |= per_epoch && after_compaction;
                let pinned = match pin {
                    history::ObservationPin::Always => false,
                    history::ObservationPin::OncePerSession => next.contains_key(&key),
                    history::ObservationPin::OncePerEpoch => next.contains_key(&key) && mid_epoch,
                    history::ObservationPin::EpochStart => mid_epoch,
                };
                if next.get(&key) == Some(&hash) {
                    continue;
                }
                if pinned {
                    if per_epoch {
                        let change = ResolvedInstruction { key, value };
                        settled.held_back.push(InstructionChange::Value(change));
                    }
                    continue;
                }
                insert_blob(tx, hash, &value)?;
                next.insert(key.clone(), hash);
                settled.changed.insert(key, Some(hash));
            }
            Observed::Unavailable => {}
            Observed::Removed { pin } => {
                let per_epoch = pin == history::ObservationPin::EpochStart;
                settled.seal_epoch |= per_epoch && after_compaction;
                if per_epoch && mid_epoch {
                    if next.contains_key(&key) {
                        settled.held_back.push(InstructionChange::Removed { key });
                    }
                } else if next.remove(&key).is_some() {
                    settled.changed.insert(key, None);
                }
            }
        }
    }
    Ok(settled)
}

#[derive(Debug, Default)]
pub struct InstructionService;

impl InstructionService {
    pub fn ensure_tables(store: &mut EventStore) -> Result<(), InstructionError> {
        if storage::schema_is_current(store.connection())? {
            return Ok(());
        }
        let tx = store.governed_transaction()?;
        ensure_tables(&tx)?;
        tx.commit()?.discard();
        Ok(())
    }

    /// [`Self::ensure_tables`] inside a transaction the caller holds, so a
    /// composition can install several owners' schemas in one commit.
    pub fn ensure_tables_within(tx: &rusqlite::Transaction<'_>) -> Result<(), InstructionError> {
        ensure_tables(tx)
    }

    pub fn refresh(
        store: &mut EventStore,
        input: RefreshInput,
    ) -> Result<RefreshOutcome, InstructionError> {
        let session = input.session.clone();
        Self::refresh_folded(store, &session, |_, _| Ok((input, Vec::new())))
            .map(|refreshed| refreshed.outcome)
    }

    /// Read what `session` currently records for `key` without mutating the journal.
    pub fn recorded_value(
        store: &EventStore,
        session: &SessionId,
        key: &InstructionKey,
    ) -> Result<RecordedValue, InstructionError> {
        let fold = fold_history(store.connection(), session)?;
        recorded_in(store.connection(), &fold, key)
    }

    /// Refresh with an input chosen from what the Session records for each
    /// of `keys`, in order, read from the same fold the refresh applies, so
    /// the journal is read once. A move or rewind clears the Session's
    /// instructions but not what it began with, so a cleared Session answers
    /// from the values it last held.
    pub fn refresh_recorded<E: From<InstructionError>>(
        store: &mut EventStore,
        session: &SessionId,
        keys: &[InstructionKey],
        build: impl FnOnce(&[RecordedValue]) -> Result<RefreshInput, E>,
    ) -> Result<RecordedRefresh, E> {
        Self::refresh_folded(store, session, |conn, fold| {
            let recorded = keys
                .iter()
                .map(|key| recorded_in(conn, fold, key))
                .collect::<Result<Vec<_>, _>>()?;
            Ok((build(&recorded)?, recorded))
        })
    }

    fn refresh_folded<E: From<InstructionError>>(
        store: &mut EventStore,
        session: &SessionId,
        build: impl FnOnce(
            &rusqlite::Connection,
            &Fold,
        ) -> Result<(RefreshInput, Vec<RecordedValue>), E>,
    ) -> Result<RecordedRefresh, E> {
        let held = store.held_writers();
        let aggregate = AggregateId::Session(session.clone());
        let tx = store
            .governed_transaction()
            .map_err(InstructionError::from)?;
        ensure_tables(&tx)?;
        // Refresh folds the journal and checks the cache before it appends, so
        // a corrupt cache fails closed here; its projector then continues from
        // the cache this check just proved.
        let fold = fold_history(&tx, session)?;
        let cache = check_cache(&tx, session, &fold)?;
        if cache != CacheStatus::Present {
            write_folded_state(&tx, session, fold.persistable())?;
        }
        let (input, recorded) = build(&tx, &fold)?;
        if input.session != *session {
            return Err(InstructionError::Corruption {
                reason: "refresh input names another Session".into(),
            }
            .into());
        }
        let (outcome, held_back) = Self::apply_refresh(tx, held, aggregate, fold, input)?;
        Ok(RecordedRefresh {
            outcome,
            recorded,
            held_back,
        })
    }

    fn apply_refresh(
        tx: grapt_store::GovernedTransaction<'_>,
        held: grapt_store::HeldWriters,
        aggregate: AggregateId,
        fold: Fold,
        input: RefreshInput,
    ) -> Result<(RefreshOutcome, Vec<InstructionChange>), InstructionError> {
        let after_compaction = fold.after_compaction;
        let truth = fold.history;
        let required = decode_required(input.required)?;
        let observations = decode_observations(input.observations)?;

        if truth.is_none() {
            let incomplete = required
                .iter()
                .filter(|key| {
                    observations
                        .get(*key)
                        .is_none_or(|observation| matches!(observation, Observed::Unavailable))
                })
                .map(ToString::to_string)
                .collect::<Vec<_>>();
            if !incomplete.is_empty() {
                return Err(InstructionError::InitialIncomplete { keys: incomplete });
            }
        }

        let current = truth
            .as_ref()
            .map(|truth| truth.state.current.clone())
            .unwrap_or_default();
        let mid_epoch = truth.is_some() && !after_compaction;
        let Settled {
            changed,
            held_back,
            seal_epoch,
        } = settle(&tx, observations, current, mid_epoch, after_compaction)?;

        if truth.is_some() && changed.is_empty() && !seal_epoch {
            tx.commit()?.discard();
            return Ok((RefreshOutcome::Unchanged, held_back));
        }

        let data = instruction_event_data(&input.session, &changed);
        let version = EventVersion::new(2).ok_or_else(|| InstructionError::UnsupportedVersion {
            kind: "session.instructions.updated".into(),
            version: 2,
        })?;
        let mut projector = InstructionProjector;
        let appended = EventStore::append_within(
            &tx,
            AppendInput {
                id: &input.event,
                aggregate: aggregate.clone(),
                writer: held.token(&aggregate)?,
                kind_name: "session.instructions.updated",
                version,
                created_ms: input.created_ms,
                data: &data,
            },
            &mut [&mut projector],
        )?;
        let seq = match appended {
            Appended::Committed { seq } => seq,
            Appended::Idempotent { seq } => {
                return Err(InstructionError::Corruption {
                    reason: format!(
                        "instruction event retry at sequence {seq} is outside the active durable state"
                    ),
                });
            }
        };
        tx.commit()?.discard();
        let outcome = if truth.is_some() && changed.is_empty() {
            RefreshOutcome::Unchanged
        } else {
            RefreshOutcome::Updated {
                seq: EventSeq::new(seq),
                changed: changed.len(),
            }
        };
        Ok((outcome, held_back))
    }

    pub fn history(
        store: &EventStore,
        session: &SessionId,
    ) -> Result<Option<InstructionHistory>, InstructionError> {
        let fold = fold_history(store.connection(), session)?;
        check_cache(store.connection(), session, &fold)?;
        let Some(truth) = fold.history else {
            return Ok(InstructionHistory::unreadable(fold.skipped));
        };
        Ok(Some(InstructionHistory {
            epoch: truth.state.epoch,
            through: truth.state.through,
            initial: resolve_map(store.connection(), &truth.state.initial)?,
            updates: truth
                .updates
                .iter()
                .map(|update| {
                    Ok(InstructionUpdate {
                        seq: update.seq,
                        changes: resolve_delta(store.connection(), &update.delta)?,
                    })
                })
                .collect::<Result<_, InstructionError>>()?,
            skipped: fold.skipped,
        }))
    }

    /// Current applicable values, validated against the same journal and cache
    /// as chronological instruction history.
    pub fn current(
        store: &EventStore,
        session: &SessionId,
    ) -> Result<CurrentInstructions, InstructionError> {
        let fold = fold_history(store.connection(), session)?;
        check_cache(store.connection(), session, &fold)?;
        let values = fold
            .state()
            .map(|state| resolve_map(store.connection(), &state.current))
            .transpose()?;
        Ok(CurrentInstructions {
            values,
            skipped: fold.skipped,
        })
    }

    #[cfg(test)]
    pub fn rebuild(
        store: &mut EventStore,
        session: &SessionId,
    ) -> Result<Option<InstructionHistory>, InstructionError> {
        let tx = store.governed_transaction()?;
        ensure_tables(&tx)?;
        let fold = fold_history(&tx, session)?;
        write_folded_state(&tx, session, fold.persistable())?;
        tx.commit()?.discard();
        Self::history(store, session)
    }

    pub fn put_entry(
        store: &mut EventStore,
        session: &SessionId,
        key: &InstructionKey,
        value: &str,
        updated_ms: i64,
    ) -> Result<EntryOutcome, InstructionError> {
        if key.as_str().len() > 256 {
            return Err(InstructionError::EntryBound {
                bound: "256 key bytes",
            });
        }
        if value.len() > 65_536 {
            return Err(InstructionError::EntryBound {
                bound: "65,536 value bytes",
            });
        }
        let tx = store.governed_transaction()?;
        ensure_tables(&tx)?;
        storage::entry_bounds(&tx, session, Some((key, value.len())))?;
        let existing = load_entry(&tx, session, key)?;
        if existing
            .as_ref()
            .is_some_and(|entry| !entry.removed && entry.value.as_deref() == Some(value))
        {
            tx.commit()?.discard();
            return Ok(EntryOutcome::Unchanged);
        }
        if let Some(entry) = &existing {
            if updated_ms < entry.updated_ms {
                return Err(InstructionError::TimeRegression {
                    prior_ms: entry.updated_ms,
                    updated_ms,
                });
            }
        }
        let created = existing.map_or(updated_ms, |entry| entry.created_ms);
        if updated_ms < created {
            return Err(InstructionError::TimeRegression {
                prior_ms: created,
                updated_ms,
            });
        }
        tx.execute(
            "INSERT INTO instruction_entry
                (session_id, key, value, removed, time_created, time_updated)
             VALUES (?1, ?2, ?3, 0, ?4, ?5)
             ON CONFLICT(session_id, key) DO UPDATE SET
                value = excluded.value, removed = 0, time_updated = excluded.time_updated",
            rusqlite::params![session.as_str(), key.as_str(), value, created, updated_ms],
        )?;
        tx.commit()?.discard();
        Ok(EntryOutcome::Applied)
    }

    pub fn remove_entry(
        store: &mut EventStore,
        session: &SessionId,
        key: &InstructionKey,
        updated_ms: i64,
    ) -> Result<EntryOutcome, InstructionError> {
        let tx = store.governed_transaction()?;
        ensure_tables(&tx)?;
        storage::entry_bounds(&tx, session, None)?;
        let Some(existing) = load_entry(&tx, session, key)? else {
            tx.commit()?.discard();
            return Ok(EntryOutcome::Unchanged);
        };
        if existing.removed {
            tx.commit()?.discard();
            return Ok(EntryOutcome::Unchanged);
        }
        if updated_ms < existing.updated_ms {
            return Err(InstructionError::TimeRegression {
                prior_ms: existing.updated_ms,
                updated_ms,
            });
        }
        tx.execute(
            "UPDATE instruction_entry
             SET value = NULL, removed = 1, time_updated = ?3
             WHERE session_id = ?1 AND key = ?2",
            rusqlite::params![session.as_str(), key.as_str(), updated_ms],
        )?;
        tx.commit()?.discard();
        Ok(EntryOutcome::Applied)
    }

    pub fn entries(
        store: &EventStore,
        session: &SessionId,
    ) -> Result<Vec<ResolvedInstruction>, InstructionError> {
        storage::entry_bounds(store.connection(), session, None)?;
        let mut stmt = store.connection().prepare(
            "SELECT key, value, removed, time_created, time_updated
             FROM instruction_entry WHERE session_id = ?1 ORDER BY key",
        )?;
        let mut rows = stmt.query([session.as_str()])?;
        let mut entries = Vec::new();
        while let Some(row) = rows.next()? {
            let key_raw: String = row.get(0)?;
            let entry = decode_entry(row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)?;
            if entry.removed {
                continue;
            }
            entries.push(ResolvedInstruction {
                key: InstructionKey::new(key_raw).ok_or_else(|| InstructionError::Corruption {
                    reason: "instruction entry has an empty key".into(),
                })?,
                value: entry.value.ok_or_else(|| InstructionError::Corruption {
                    reason: "live instruction entry has no value".into(),
                })?,
            });
        }
        Ok(entries)
    }
}

/// What `fold` records for `key`; unreadable when it had to skip rows.
fn recorded_in(
    conn: &rusqlite::Connection,
    fold: &Fold,
    key: &InstructionKey,
) -> Result<RecordedValue, InstructionError> {
    if !fold.skipped.is_empty() {
        return Ok(RecordedValue::Unreadable);
    }
    let values = match (&fold.history, &fold.cleared) {
        (Some(history), _) => &history.state.current,
        (None, Some(cleared)) => cleared,
        (None, None) => return Ok(RecordedValue::Never),
    };
    match values.get(key) {
        Some(hash) => Ok(RecordedValue::Present(load_blob(conn, *hash)?)),
        None => Ok(RecordedValue::Absent),
    }
}
