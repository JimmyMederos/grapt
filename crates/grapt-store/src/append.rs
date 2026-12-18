//! The append+project law: the one route that writes `event` and
//! `event_sequence`, inside a caller-owned [`GovernedTransaction`]. Fence,
//! idempotent replay, sequence allocation, projectors and the fact row commit
//! or roll back together; [`crate::EventStore::append_within`] is its public
//! door.
use crate::decode::{DecodeError, DecodedEvent};
use crate::event::{AggregateId, EventKind};
use crate::notify::DurableNotice;
use crate::persistence::form_fact::{decode_form_fact, DecodedFormFact};
use crate::persistence::governed::{GovernedTable, GovernedTransaction};
use crate::persistence::mail_fact::DecodedMailProgress;
use crate::persistence::write_error::{ProjectorError, WriteError};
use crate::persistence::write_model::{AppendInput, Appended, Projector, StoredRow};
use grapt_types::EventSeq;
use serde_json::Value;

pub(in crate::persistence) enum ProjectionFact {
    Session(DecodedEvent),
    Form(DecodedFormFact),
    Mail(DecodedMailProgress),
}

impl ProjectionFact {
    pub(in crate::persistence) fn seq(&self) -> EventSeq {
        match self {
            Self::Session(event) => event.seq,
            Self::Form(event) => event.seq,
            Self::Mail(event) => event.seq,
        }
    }

    pub(in crate::persistence) fn kind(&self) -> EventKind {
        match self {
            Self::Session(event) => event.kind,
            Self::Form(event) => event.kind,
            Self::Mail(_) => EventKind::MailPageRecordedV1,
        }
    }

    pub(in crate::persistence) fn data(&self) -> &Value {
        match self {
            Self::Session(event) => &event.data,
            Self::Form(event) => &event.data,
            Self::Mail(event) => &event.data,
        }
    }

    pub(in crate::persistence) fn project(
        &self,
        projector: &mut dyn Projector,
        tx: &rusqlite::Transaction<'_>,
    ) -> Result<(), ProjectorError> {
        match self {
            Self::Session(event) => projector.project(tx, event),
            Self::Form(event) => projector.project_form(tx, event),
            Self::Mail(_) => Err("mail progress has no external projector".into()),
        }
    }
}

pub(in crate::persistence) fn decode_fact(
    id: &str,
    family: &str,
    aggregate: &str,
    seq: i64,
    created_ms: i64,
    kind: &str,
    data: &str,
) -> Result<ProjectionFact, DecodeError> {
    match family {
        "session" => {
            let event = crate::decode::decode_row(id, aggregate, seq, created_ms, kind, data)?;
            if event.kind.is_global_form() || event.kind.is_native_mail() {
                return Err(DecodeError::Form("global form kind on session aggregate"));
            }
            Ok(ProjectionFact::Session(event))
        }
        "form" => {
            decode_form_fact(id, aggregate, seq, created_ms, kind, data).map(ProjectionFact::Form)
        }
        "mail" => crate::persistence::mail_fact::decode_mail_fact(
            id, aggregate, seq, created_ms, kind, data,
        )
        .map(ProjectionFact::Mail),
        _ => Err(DecodeError::Form("unsupported aggregate family")),
    }
}

/// The append+project law inside a CALLER-OWNED transaction: domain
/// decision reads and this append commit or roll back together. Does NOT
/// commit — the caller owns the transaction boundary.
///
/// The transaction is a [`GovernedTransaction`] and not a bare
/// [`rusqlite::Transaction`] BY TYPE, so the one path that writes `event`
/// and `event_sequence` is structurally reachable only from the chokepoint.
/// The two governed statements below run through the transaction's own gate,
/// one statement per lift; everything between them — the fence, the
/// idempotency read, the cursor read and the whole projector loop — runs with
/// the denial ON.
pub(in crate::persistence) fn within(
    tx: &GovernedTransaction<'_>,
    input: AppendInput<'_>,
    projectors: &mut [&mut dyn Projector],
) -> Result<Appended, WriteError> {
    if matches!(input.aggregate, AggregateId::Mail(_)) {
        return Err(WriteError::remote_mailbox(
            "mail progress must use the atomic page owner",
        ));
    }
    if input.kind_name == "session.mail.presented" {
        return Err(WriteError::remote_mailbox(
            "mail presentation must use the atomic capture owner",
        ));
    }
    if input.kind_name == "session.subagent-mail.presented" {
        return Err(WriteError::agent_result_mail(
            "mail presentation must use the atomic capture owner",
        ));
    }
    event_within(tx, input, projectors)
}

// The mailbox capture owner is the sole new-kind caller. Public generic
// appends cannot fabricate a fact without the atomic consumption checks.
pub(in crate::persistence) fn captured_mail_within(
    tx: &GovernedTransaction<'_>,
    input: AppendInput<'_>,
) -> Result<Appended, WriteError> {
    event_within(tx, input, &mut [])
}

pub(in crate::persistence) fn event_within(
    tx: &GovernedTransaction<'_>,
    input: AppendInput<'_>,
    projectors: &mut [&mut dyn Projector],
) -> Result<Appended, WriteError> {
    tx.attribute_timing(&input.aggregate, input.kind_name);
    let _append = tx.timing_span(grapt_types::timing::TimingStage::Append);
    let family = crate::persistence::election::family_of(&input.aggregate);
    let identity = crate::persistence::election::identity_of(&input.aggregate);
    let epoch_db = i64::from(input.writer.epoch.value());

    // FENCING FIRST — before the idempotency read, before the sequence
    // cursor, before any encoded byte, projection row or return value.
    //
    // The law is "compare before allocating `EventSeq` or writing bytes",
    // so this call's POSITION is the law, not merely its presence: a fence
    // that ran after allocation would leave a consumed sequence number
    // behind for a writer that was never allowed to write. The pairing of
    // `a_stale_writer_is_refused_before_any_sequence_is_consumed` with a
    // live append proves the gap is unconsumed rather than just refused.
    crate::persistence::election::fence(tx, &input.aggregate, input.writer.epoch)?;
    tx.require_event_policy(input.kind_name)?;

    let versioned_type = format!("{}.{}", input.kind_name, input.version.value());
    validate_append_payload(&input)?;
    let data_text = crate::event::canonical_string(input.data);
    let incoming_hash = crate::event::canonical_hash_hex(input.data);

    if let Some(replay) = reconcile(tx, &input, &versioned_type, &incoming_hash)? {
        return Ok(replay);
    }

    let next_seq = allocate_sequence(tx, family, identity)?;
    let next_seq_db = i64::try_from(next_seq).map_err(|_| WriteError::SequenceExhausted {
        aggregate: identity.to_owned(),
    })?;

    // Projectors run INSIDE the transaction, before the event insert —
    // the bus.ts ordering law. A projector failure rolls back everything.
    //
    // They run with the governed denial ON. The cursor lift above was
    // released by the time `execute` returned, and the event lift below is
    // not taken until after this loop, so a projector is foreign code
    // holding no governed-write capability: it can project into its own
    // tables and cannot touch the fact log or the election row.
    let event = decode_fact(
        input.id.as_str(),
        family,
        identity,
        next_seq_db,
        input.created_ms,
        &versioned_type,
        &data_text,
    )?;
    project_append(tx, &event, &input.aggregate, next_seq, projectors)?;

    tx.gate().execute(
        tx,
        GovernedTable::Event,
        "INSERT INTO event (id, aggregate_family, aggregate_id, seq, created, type, data, writer_epoch)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        rusqlite::params![
            input.id.as_str(),
            family,
            identity,
            next_seq_db,
            input.created_ms,
            versioned_type,
            data_text,
            epoch_db
        ],
    )?;

    // The fact, every authoritative projection row and every watermark are
    // now written in this transaction. Only NOW is a notice minted, and it
    // is minted into the transaction — nothing is published here, and the
    // carrier that could publish it is released only by a successful commit.
    //
    // The `Idempotent` arm returned long before this point, which is what
    // keeps an exact retry from minting a second notice for one fact.
    tx.push_notice(DurableNotice::new(
        input.id.clone(),
        input.aggregate.clone(),
        next_seq,
        event.kind(),
        input.writer.epoch,
    ));
    Ok(Appended::Committed { seq: next_seq })
}

fn reconcile(
    tx: &GovernedTransaction<'_>,
    input: &AppendInput<'_>,
    versioned_type: &str,
    incoming_hash: &str,
) -> Result<Option<Appended>, WriteError> {
    let family = crate::persistence::election::family_of(&input.aggregate);
    let identity = crate::persistence::election::identity_of(&input.aggregate);
    let epoch_db = i64::from(input.writer.epoch.value());
    // Idempotent replay-conflict check by event id. Oracle law
    // (bus.ts:255-266): an exact retry compares the FULL identity —
    // aggregate, type (name+version), created, and data — not data alone
    // (review round 2, item C). The v2 identity adds two coordinates the
    // oracle had no concept of: the aggregate FAMILY, and the WRITER EPOCH
    // that sits inside the envelope's canonical bytes. An event replayed
    // under a different epoch names a different fact, so it diverges rather
    // than reconciling — reconciling it would let a new owner adopt a lost
    // owner's write as its own.
    let existing: Option<StoredRow> = tx
        .query_row(
            "SELECT aggregate_family, aggregate_id, seq, created, type, data, writer_epoch
             FROM event WHERE id = ?1",
            [input.id.as_str()],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .map(Some)
        .or_else(|e| {
            if e == rusqlite::Error::QueryReturnedNoRows {
                Ok(None)
            } else {
                Err(e)
            }
        })?;
    if let Some((stored_family, agg, seq, created, stored_type, stored_data, stored_epoch)) =
        existing
    {
        // The stored row goes through the SAME closed decoder the replay
        // path uses, BEFORE any field is compared. An unmodelled kind, a
        // known name at an unknown version, a negative sequence, oversized
        // or unparseable data is refused HERE.
        //
        // Deciding first and decoding only on a parse error — the shape
        // this replaced — consulted the kind on no path a well-formed row
        // could take, so a row carrying `session.imaginary.7` settled as
        // `Idempotent` while `decode_for_replay` refused that same row.
        // A pre-check must never settle a shape replay rejects.
        let stored = decode_fact(
            input.id.as_str(),
            &stored_family,
            agg.as_str(),
            seq,
            created,
            &stored_type,
            &stored_data,
        )?;
        // The decoder already refused every negative sequence, so the
        // separate i64 -> u64 guard that stood here could no longer fire.
        // `CorruptSequence` remains live on the `event_sequence` cursor.
        let seq = stored.seq().value();
        if stored_family == family
            && agg == identity
            && stored_type == versioned_type
            && created == input.created_ms
            && stored_epoch == Some(epoch_db)
            && crate::event::canonical_hash_hex(stored.data()) == incoming_hash
        {
            return Ok(Some(Appended::Idempotent { seq }));
        }
        return Err(WriteError::Divergence {
            id: input.id.as_str().to_owned(),
        });
    }

    Ok(None)
}

/// Allocates the next sequence for one aggregate and stores the cursor.
///
/// Per-aggregate cursor: zero-based, `event_sequence.seq == MAX(event.seq)`.
/// Corrupt (negative) and exhausted cursors are typed refusals, never wraps or
/// sentinels (review round 2, item B).
///
/// Shared by the session and campaign append paths so there is exactly one
/// place a sequence can be minted. A campaign-local copy would be a second
/// allocator, and "no second canonical write route" would then be true only
/// of the INSERT and not of the cursor it depends on.
fn allocate_sequence(
    tx: &GovernedTransaction<'_>,
    family: &str,
    identity: &str,
) -> Result<u64, WriteError> {
    let next_seq: u64 = match tx.query_row(
        "SELECT seq FROM event_sequence WHERE aggregate_family = ?1 AND aggregate_id = ?2",
        rusqlite::params![family, identity],
        |r| r.get::<_, i64>(0),
    ) {
        Ok(last) => {
            let last = u64::try_from(last).map_err(|_| WriteError::CorruptSequence {
                aggregate: identity.to_owned(),
                value: last,
            })?;
            last.checked_add(1)
                .ok_or_else(|| WriteError::SequenceExhausted {
                    aggregate: identity.to_owned(),
                })?
        }
        Err(rusqlite::Error::QueryReturnedNoRows) => 0,
        Err(e) => return Err(e.into()),
    };
    let next_seq_db = i64::try_from(next_seq).map_err(|_| WriteError::SequenceExhausted {
        aggregate: identity.to_owned(),
    })?;
    tx.gate().execute(
        tx,
        GovernedTable::EventSequence,
        "INSERT INTO event_sequence (aggregate_family, aggregate_id, seq) VALUES (?1, ?2, ?3)
         ON CONFLICT(aggregate_family, aggregate_id) DO UPDATE SET seq = excluded.seq",
        rusqlite::params![family, identity, next_seq_db],
    )?;
    Ok(next_seq)
}

fn validate_append_payload(input: &AppendInput<'_>) -> Result<(), WriteError> {
    if matches!(input.aggregate, AggregateId::Form(_)) {
        crate::persistence::form_fact::bound_input(input.data)?;
    }
    if input.kind_name == "session.mail.presented" {
        if input.version.value() != 1 {
            return Err(WriteError::remote_mailbox(
                "unsupported mail presentation version",
            ));
        }
        crate::event::mail_presented::MailPresented::decode(input.data)
            .map_err(WriteError::remote_mail_undecodable)?;
    }
    if matches!(input.aggregate, AggregateId::Mail(_)) {
        crate::persistence::mail_fact::bound_input(input.data)?;
    }
    if input.kind_name == "session.subagent-mail.presented" {
        if !matches!(input.version.value(), 1 | 2) {
            return Err(WriteError::agent_result_mail(
                "unsupported operation mail version",
            ));
        }
        crate::event::operation_mail_presented::OperationMailPresented::decode_at(
            input.version.value(),
            input.data,
        )
        .map_err(WriteError::agent_result_mail_undecodable)?;
    }
    Ok(())
}

fn project_append(
    tx: &GovernedTransaction<'_>,
    event: &ProjectionFact,
    aggregate: &AggregateId,
    next_seq: u64,
    projectors: &mut [&mut dyn Projector],
) -> Result<(), WriteError> {
    for projector in projectors.iter_mut() {
        let projection = projector.projection();
        event.project(*projector, tx).map_err(|error| {
            let name = projection.as_str().to_owned();
            match error {
                ProjectorError::Refused(message) => WriteError::Projector { name, message },
                ProjectorError::Fact(source) => WriteError::ProjectorFact { name, source },
                ProjectorError::Storage(source) => WriteError::ProjectorStorage { name, source },
            }
        })?;
        // The watermark advances HERE — in the same transaction as the rows
        // that projector just wrote and as the event row below. Every
        // projector's position moves with the fact or with neither, which is
        // what makes "may lag but never lead" structural rather than a
        // convention the projectors are trusted to keep.
        //
        // A failing projector never reaches this line, but that is not what
        // rolls its watermark back: transaction atomicity is.
        // No mutation is claimed for the ordering
        // WITHIN the loop, because moving this line above the `project` call
        // is unobservable when the whole transaction is discarded either way.
        crate::projection::advance(tx, projection, aggregate, next_seq)?;
    }

    Ok(())
}
