use super::{
    read_sequence_cursor, AppendInput, Appended, CaughtUp, EventStore, FencedWriter, HeldWriters,
    Projector, ProjectorError, WriteError,
};
use crate::event::AggregateId;
use crate::notify::CommittedNotices;
use crate::persistence::election::{Election, LostWriterState};
use crate::persistence::governed::GovernedTransaction;
use crate::projection::{ProjectionId, ProjectionStatus};

#[cfg(test)]
use crate::persistence::governed::WriteGate;

impl EventStore {
    /// Elects this store instance as the writer for `aggregate` and holds the
    /// resulting epoch for later appends.
    ///
    /// EXPLICIT by contract. Nothing else in this crate calls it — in
    /// particular no append path does, because a writer that elected itself on
    /// the way past the fence could never be stale, and the refusal would be
    /// unreachable rather than merely untested.
    pub fn elect_writer(&mut self, aggregate: &AggregateId) -> Result<Election, WriteError> {
        self.elect_writer_inner(aggregate, false)
    }

    /// Claim an unused identity without transferring an existing writer. Even
    /// an interrupted creation's durable claim requires a new identity.
    pub fn claim_new_writer(&mut self, aggregate: &AggregateId) -> Result<Election, WriteError> {
        self.elect_writer_inner(aggregate, true)
    }

    /// Read-only identity availability; an interrupted claim remains visible.
    pub fn aggregate_claimed(&self, aggregate: &AggregateId) -> Result<bool, WriteError> {
        Self::aggregate_claimed_on(self.connection(), aggregate)
    }

    fn aggregate_claimed_on(
        conn: &rusqlite::Connection,
        aggregate: &AggregateId,
    ) -> Result<bool, WriteError> {
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM event WHERE aggregate_family=?1 AND aggregate_id=?2)
             OR EXISTS(SELECT 1 FROM event_sequence WHERE aggregate_family=?1 AND aggregate_id=?2)
             OR EXISTS(SELECT 1 FROM aggregate_writer WHERE aggregate_family=?1 AND aggregate_id=?2)",
            rusqlite::params![crate::persistence::election::family_of(aggregate), crate::persistence::election::identity_of(aggregate)],
            |row| row.get(0),
        )?)
    }

    fn elect_writer_inner(
        &mut self,
        aggregate: &AggregateId,
        require_fresh: bool,
    ) -> Result<Election, WriteError> {
        let tx = GovernedTransaction::begin_with_projection(
            &mut self.conn,
            self.gate.clone(),
            self.read_projection.clone(),
            self.commit_executor.clone(),
        )?;
        if require_fresh && Self::aggregate_claimed_on(&tx, aggregate)? {
            return Err(WriteError::AggregateClaimed {
                aggregate: aggregate.clone(),
            });
        }
        let outcome = crate::persistence::election::elect(&tx, tx.gate(), aggregate, &self.owner)?;
        // Election changes no fact feed. Claims and transfers use the existing
        // writer row; only a committed domain fact publishes an advisory notice.
        tx.commit()?.discard();
        self.held.insert(aggregate.clone(), outcome.epoch());
        Ok(outcome)
    }

    /// Elect this instance as `aggregate`'s writer and run `work` with the
    /// new token in the SAME transaction. The election and `work`'s writes
    /// commit together or not at all: when `work` refuses, the writer row is
    /// rolled back and this instance holds no new epoch, so a failed start
    /// never fences the rightful writer. A failed commit, or work that ends
    /// the transaction itself ([`WriteError::ElectionOutcomeUnknown`]), may
    /// have committed: see [`Self::reclaim_held_writer_if`].
    pub fn elect_writer_with<T, E>(
        &mut self,
        aggregate: &AggregateId,
        work: impl FnOnce(&GovernedTransaction<'_>, FencedWriter) -> Result<T, E>,
    ) -> Result<Result<(Election, T), E>, WriteError> {
        let witness = crate::ids::savepoint_name().map_err(WriteError::ElectionWitness)?;
        let owner = self.owner.clone();
        let tx = self.governed_transaction()?;
        tx.execute_batch(&format!("SAVEPOINT {witness}"))?;
        let outcome = crate::persistence::election::elect(&tx, tx.gate(), aggregate, &owner)?;
        let epoch = outcome.epoch();
        let worked = work(&tx, FencedWriter { epoch });
        // The witness is gone when the work ended the transaction, whether or
        // not it began another: then nothing here can say what committed.
        let ended = |step: &str| tx.is_autocommit() || tx.execute_batch(step).is_err();
        let done = match worked {
            Ok(done) if !ended(&format!("RELEASE SAVEPOINT {witness}")) => done,
            Err(refusal) if !ended(&format!("ROLLBACK TO SAVEPOINT {witness}")) => {
                return Ok(Err(refusal));
            }
            _ => return Err(WriteError::ElectionOutcomeUnknown),
        };
        tx.commit()?.discard();
        self.held.insert(aggregate.clone(), epoch);
        Ok(Ok((outcome, done)))
    }

    /// After an election whose answer was lost, hold the epoch the store
    /// durably records for THIS instance, if it records one and `check`
    /// accepts the state it reads. Both run in one immediate transaction, so
    /// no commit lands between the check and the adoption. Reads only: it
    /// never elects, transfers or moves an epoch, so it cannot fence another
    /// owner; `None` means `check` refused, or another owner, or no owner,
    /// holds `aggregate`.
    pub fn reclaim_held_writer_if<T>(
        &mut self,
        aggregate: &AggregateId,
        check: impl FnOnce(&GovernedTransaction<'_>) -> Option<T>,
    ) -> Result<Option<(FencedWriter, T)>, WriteError> {
        let this = self.owner.clone();
        let reclaimed = {
            let tx = self.governed_transaction()?;
            match crate::persistence::election::current(&tx, aggregate)? {
                Some((owner, epoch)) if owner == this => {
                    check(&tx).map(|accepted| (epoch, accepted))
                }
                _ => None,
            }
        };
        Ok(reclaimed.map(|(epoch, accepted)| {
            self.held.insert(aggregate.clone(), epoch);
            (FencedWriter { epoch }, accepted)
        }))
    }

    /// Whether the store durably records THIS instance as `aggregate`'s
    /// writer at the epoch it holds. A cached token another owner has since
    /// fenced is not ownership.
    pub fn holds_current_writer(&mut self, aggregate: &AggregateId) -> Result<bool, WriteError> {
        let Some(&held) = self.held.get(aggregate) else {
            return Ok(false);
        };
        let elected = {
            let tx = self.governed_transaction()?;
            crate::persistence::election::current(&tx, aggregate)?
        };
        Ok(matches!(elected, Some((owner, epoch)) if owner == self.owner && epoch == held))
    }

    /// The fencing token this instance holds for `aggregate`.
    ///
    /// Returns the epoch recorded by the last successful writer election or claim
    /// on THIS instance, which is exactly what makes a lost owner detectable:
    /// after another instance takes ownership, this one still offers the epoch
    /// it held, and the database refuses it.
    pub fn fencing_token(&self, aggregate: &AggregateId) -> Result<FencedWriter, WriteError> {
        self.held_writers().token(aggregate)
    }

    /// An owned snapshot of every epoch this instance holds. Take it before
    /// opening a transaction on this store; see [`HeldWriters`].
    pub fn held_writers(&self) -> HeldWriters {
        HeldWriters(self.held.clone())
    }

    /// Release this instance's cached epoch after an aggregate becomes terminal.
    /// This does not revoke previously issued tokens or change durable fencing.
    pub fn release_held_writer(&mut self, aggregate: &AggregateId) {
        self.held.remove(aggregate);
    }

    /// This instance's governed-write lift, for the deliberate-injection module.
    ///
    /// `#[cfg(test)]` because production has no caller: the store's own governed
    /// statements take the lift from the transaction they run in, and the only
    /// other writer of governed rows is [`hostile_rows`], which is itself
    /// test-sealed. Compiling this accessor into a release build would publish a
    /// crate-internal capability with no user.
    #[cfg(test)]
    pub(in crate::persistence) fn gate(&self) -> &WriteGate {
        &self.gate
    }

    /// THE write chokepoint. Opens the one immediate transaction a caller may
    /// make domain decisions and append inside (pair with `append_within`).
    ///
    /// It replaces `connection_mut`, which returned a raw `&mut Connection` and
    /// therefore let every consumer choose its own isolation level and write any
    /// table it could name — including the four this store governs. The returned
    /// [`GovernedTransaction`] still exposes the full read/query surface through
    /// `Deref`; what it cannot do is write `event`, `event_sequence`,
    /// `aggregate_writer` or `engine_epoch`, because the connection carries an
    /// installed authorizer that refuses those at statement preparation.
    pub fn governed_transaction(&mut self) -> rusqlite::Result<GovernedTransaction<'_>> {
        self.transaction_with_policy(true)
    }

    /// Verify that `writer` is still the currently elected writer for
    /// `aggregate` inside `tx`, using the store's authoritative election fence.
    pub fn verify_writer_within(
        tx: &GovernedTransaction<'_>,
        aggregate: &AggregateId,
        writer: FencedWriter,
    ) -> Result<(), WriteError> {
        crate::persistence::election::fence(tx, aggregate, writer.epoch())?;
        Ok(())
    }

    /// Fixture-only durable injection, store-owned: the transaction opens and
    /// closes on this store's connection and the rows take the store's own
    /// one-statement lift. It exists for the counterexample states no
    /// admission would accept (see [`crate::fixture_rows`]); the
    /// write-chokepoint gate pins its consumers to the reviewed fixture
    /// files, so it cannot become a production write route.
    pub fn fixture_rows(&self) -> rusqlite::Result<crate::fixture_rows::FixtureRows<'_>> {
        crate::fixture_rows::FixtureRows::begin(&self.conn, &self.gate)
    }

    /// NORMAL commits for streaming content, block openings and usage only.
    /// Intent events and operational authority writes refuse this transaction.
    pub fn stream_transaction(&mut self) -> rusqlite::Result<GovernedTransaction<'_>> {
        self.transaction_with_policy(false)
    }

    fn transaction_with_policy(
        &mut self,
        durable: bool,
    ) -> rusqlite::Result<GovernedTransaction<'_>> {
        let timing = self.timing.clone();
        let start = timing.as_ref().map(|observer| observer.now());
        GovernedTransaction::begin_with_policy(
            &mut self.conn,
            self.gate.clone(),
            self.read_projection.clone(),
            self.commit_executor.clone(),
            durable,
        )
        .map(|mut tx| {
            tx.timing_begin = start.zip(timing.as_ref().map(|observer| observer.now()));
            tx.timing = timing;
            tx
        })
    }

    /// Append one durable event and run every projector in the SAME immediate
    /// transaction. Returns the committed sequence and the notices the commit
    /// released.
    ///
    /// The notices are returned rather than published here because the store
    /// owns no notifier: a bounded lossy fanout with subscriber interests is the
    /// event-feed surface, downstream of this lane. What this path does own is
    /// the ordering, and it cannot hand out a notice for a fact that did not
    /// commit — see [`crate::notify`].
    pub fn append(
        &mut self,
        input: AppendInput<'_>,
        projectors: &mut [&mut dyn Projector],
    ) -> Result<(Appended, CommittedNotices), WriteError> {
        let tx = self.governed_transaction()?;
        let appended = Self::append_within(&tx, input, projectors)?;
        let notices = tx.commit()?;
        Ok((appended, notices))
    }

    /// This projection's durable position against the aggregate's head.
    ///
    /// Refuses [`WriteError::WatermarkLeads`] rather than reporting a lead as
    /// ordinary lag; see [`crate::projection`] for why the read fails closed on
    /// a state this crate cannot write.
    pub fn projection_status(
        &self,
        projection: ProjectionId,
        aggregate: &AggregateId,
    ) -> Result<ProjectionStatus, WriteError> {
        crate::projection::status(&self.conn, projection, aggregate)
    }

    /// Inspects an aggregate for a lost writer's unfinished work.
    ///
    /// DETECTION ONLY, and the boundary is the point. It classifies from three
    /// durable coordinates — the elected `(owner, epoch)`, the allocated
    /// sequence cursor, and the durable head — and returns
    /// [`LostWriterState`]. It re-drives nothing, adopts nothing, quarantines
    /// nothing and writes nothing.
    ///
    /// Automatic re-drive is not merely unimplemented, it is refused. The
    /// writer epoch lives inside the envelope's canonical bytes, so re-writing
    /// a lost owner's event under the new epoch names a DIFFERENT fact and
    /// cannot reconcile as `Idempotent`
    /// (`F3B1A_RESIDUALS.md` item 9). A store that silently re-drove would be
    /// letting the new owner adopt the dead one's write.
    ///
    /// # Why this commits rather than rolls back
    ///
    /// Nothing above the commit writes, so committing persists nothing and a
    /// rollback would be equally correct today. It is a commit anyway, and
    /// deliberately: a rollback would ALSO discard a write if one ever appeared
    /// here, which would hide the exact regression R02 exists to catch. The
    /// "consumes no sequence" law is carried by the absence of a write, so the
    /// witness has to be able to see a write that appears.
    pub fn inspect_lost_writer(
        &mut self,
        aggregate: &AggregateId,
    ) -> Result<LostWriterState, WriteError> {
        let family = crate::persistence::election::family_of(aggregate);
        let identity = crate::persistence::election::identity_of(aggregate);
        let tx = self.governed_transaction()?;
        let elected = crate::persistence::election::current(&tx, aggregate)?;
        let cursor = read_sequence_cursor(&tx, family, identity)?;
        let head = crate::projection::head(&tx, aggregate)?;
        let state = crate::persistence::election::classify_lost_writer(elected, cursor, head);
        let notices = tx.commit()?;
        // An inspection names no new fact, so it publishes none.
        notices.discard();
        Ok(state)
    }

    /// Brings one lagging projection forward from durable truth.
    ///
    /// This is the recovery half of "may lag but never lead". A projection that
    /// is behind — a new projector over an existing aggregate, or one whose
    /// process died between two appends — is rebuilt by folding the events its
    /// watermark has not covered, in sequence order, advancing the watermark
    /// with each one inside ONE transaction.
    ///
    /// It appends no fact and therefore NAMES none: the returned notices are
    /// always empty. Re-projecting an already-durable event makes nothing newly
    /// observable, so publishing here would announce facts a subscriber was
    /// already entitled to have seen.
    ///
    /// Events are selected by `seq > watermark`, never `seq == watermark + 1`:
    /// within-aggregate sequences are monotonic-with-gaps, so a contiguity
    /// assumption would stall on an imported history.
    ///
    /// It reads through the same lead check the status read uses, and for the
    /// same reason. A watermark PAST the durable head selects no rows, so a
    /// recovery pass that read the position directly would report a corrupt
    /// projection as caught up and fold nothing — the one place where "may lag
    /// but never lead" would be silently discarded instead of enforced.
    pub fn catch_up(
        &mut self,
        aggregate: &AggregateId,
        projector: &mut dyn Projector,
    ) -> Result<CaughtUp, WriteError> {
        let projection = projector.projection();
        let tx = self.governed_transaction()?;
        let from = crate::projection::status(&tx, projection, aggregate)?.watermark();
        // -1 rather than 0: sequences are zero-based, so a projection that has
        // covered nothing must still see the event at sequence zero.
        let lower: i64 = match from {
            None => -1,
            Some(mark) => i64::try_from(mark).map_err(|_| WriteError::SequenceExhausted {
                aggregate: crate::persistence::election::identity_of(aggregate).to_owned(),
            })?,
        };
        // Collected before projecting: the statement borrows the transaction the
        // projector and the watermark advance both need.
        let rows: Vec<(String, i64, i64, String, String)> = {
            let mut stmt = tx.prepare(
                "SELECT id, seq, created, type,
                    CASE WHEN aggregate_family NOT IN ('form','mail') OR length(CAST(data AS BLOB)) <= 262144 THEN data END FROM event
                 WHERE aggregate_family = ?1 AND aggregate_id = ?2 AND seq > ?3
                 ORDER BY seq ASC LIMIT ?4",
            )?;
            let found = stmt.query_map(
                rusqlite::params![
                    crate::persistence::election::family_of(aggregate),
                    crate::persistence::election::identity_of(aggregate),
                    lower,
                    if matches!(aggregate, AggregateId::Form(_) | AggregateId::Mail(_)) {
                        129_i64
                    } else {
                        i64::MAX
                    }
                ],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                    ))
                },
            )?;
            found.collect::<Result<Vec<_>, _>>()?
        };

        if matches!(aggregate, AggregateId::Form(_) | AggregateId::Mail(_)) && rows.len() > 128 {
            return Err(crate::DecodeError::Form("global form replay row bound").into());
        }

        let mut projected = 0_u64;
        let mut watermark = from;
        for (id, seq, created, versioned_type, data_text) in rows {
            // Every row goes through the SAME closed decoder the replay path
            // uses. A projection rebuilt from rows the replay path refuses would
            // be a second, more permissive reading of durable truth.
            let event = crate::persistence::append::decode_fact(
                &id,
                crate::persistence::election::family_of(aggregate),
                crate::persistence::election::identity_of(aggregate),
                seq,
                created,
                &versioned_type,
                &data_text,
            )?;
            event.project(projector, &tx).map_err(|error| {
                let name = projection.as_str().to_owned();
                match error {
                    ProjectorError::Refused(message) => WriteError::Projector { name, message },
                    ProjectorError::Fact(source) => WriteError::ProjectorFact { name, source },
                    ProjectorError::Storage(source) => {
                        WriteError::ProjectorStorage { name, source }
                    }
                }
            })?;
            let seq = event.seq().value();
            crate::projection::advance(&tx, projection, aggregate, seq)?;
            watermark = Some(seq);
            projected += 1;
        }
        let notices = tx.commit()?;
        Ok(CaughtUp {
            projected,
            watermark,
            notices,
        })
    }

    /// The append+project law inside a CALLER-OWNED transaction: domain
    /// decision reads and this append commit or roll back together. Does NOT
    /// commit — the caller owns the transaction boundary. See
    /// `crate::persistence::append`, which holds the law itself.
    pub fn append_within(
        tx: &GovernedTransaction<'_>,
        input: AppendInput<'_>,
        projectors: &mut [&mut dyn Projector],
    ) -> Result<Appended, WriteError> {
        crate::persistence::append::within(tx, input, projectors)
    }

    pub(in crate::persistence) fn append_mail_progress_within(
        tx: &GovernedTransaction<'_>,
        input: AppendInput<'_>,
    ) -> Result<Appended, WriteError> {
        crate::persistence::append::event_within(tx, input, &mut [])
    }
}
