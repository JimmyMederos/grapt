//! Promotion of pending inputs into projected Session history and owner-issued
//! automatic-resume input lifecycle.

use grapt_store::{
    AggregateId, AppendInput, Appended, EventStore, GovernedTransaction, HeldWriters,
};
use grapt_types::{DeliveryMode, EventId, EventVersion, MessageId, SessionId, TurnOwner};
use rusqlite::OptionalExtension as _;
use serde_json::json;

use super::shell_delivery::promotion_order;
use super::{
    Inbox, InboxError, InboxProjector, InboxStore, PendingInput, PromoteOutcome, PromoteScope,
    Promoted, PromotedInput, PromotedInputKind,
};

impl Inbox {
    /// Register an owner-issued automatic-resume synthetic input binding inside
    /// the caller's governed transaction, fencing against stale writer epochs
    /// and retiring any earlier inactive resume inputs for the session out of
    /// `session_pending` atomically. Refuses a stream (NORMAL) transaction.
    pub fn register_resume_input_within(
        tx: &GovernedTransaction<'_>,
        writer: grapt_store::FencedWriter,
        session: &SessionId,
        input: &MessageId,
        turn_origin_seq: u64,
    ) -> Result<(), InboxError> {
        // These rows are resume authority and carry no event the store's
        // durability policy would check, so the policy is checked here.
        tx.require_durable_commit()?;
        EventStore::verify_writer_within(tx, &AggregateId::Session(session.clone()), writer)?;
        let seq = i64::try_from(turn_origin_seq)
            .map_err(|_| InboxError::PendingBound("resume turn origin seq exceeds SQLite range"))?;
        tx.execute(
            "UPDATE session_resume_input SET active = 0
             WHERE session_id = ?1 AND input_id != ?2 AND active != 0",
            rusqlite::params![session.as_str(), input.as_str()],
        )?;
        tx.execute(
            "DELETE FROM session_pending
             WHERE session_id = ?1 AND input_type = 'synthetic'
               AND id IN (
                   SELECT input_id FROM session_resume_input
                   WHERE session_id = ?1 AND active = 0
               )",
            [session.as_str()],
        )?;
        tx.execute(
            "INSERT INTO session_resume_input (session_id, input_id, turn_origin_seq, active)
             VALUES (?1, ?2, ?3, 1)
             ON CONFLICT(session_id, input_id) DO UPDATE SET
                 turn_origin_seq = excluded.turn_origin_seq,
                 active = 1",
            rusqlite::params![session.as_str(), input.as_str(), seq],
        )?;
        Ok(())
    }

    /// Retire all active automatic-resume bindings for `session` and remove
    /// their queued synthetic rows from `session_pending` inside the caller's
    /// governed transaction after verifying the caller's elected writer epoch.
    /// Refuses a stream (NORMAL) transaction.
    pub fn retire_resume_inputs_within(
        tx: &GovernedTransaction<'_>,
        writer: grapt_store::FencedWriter,
        session: &SessionId,
    ) -> Result<usize, InboxError> {
        // These rows are resume authority and carry no event the store's
        // durability policy would check, so the policy is checked here.
        tx.require_durable_commit()?;
        EventStore::verify_writer_within(tx, &AggregateId::Session(session.clone()), writer)?;
        tx.execute(
            "UPDATE session_resume_input SET active = 0
             WHERE session_id = ?1 AND active != 0",
            [session.as_str()],
        )?;
        let removed = tx.execute(
            "DELETE FROM session_pending
             WHERE session_id = ?1 AND input_type = 'synthetic'
               AND id IN (
                   SELECT input_id FROM session_resume_input
                   WHERE session_id = ?1 AND active = 0
               )",
            [session.as_str()],
        )?;
        Ok(removed)
    }

    /// Look up the owner-issued `turn_origin_seq` for a synthetic resume input.
    /// Fails closed if `session_resume_input` is absent or corrupt.
    pub fn resume_input_origin(
        conn: &rusqlite::Connection,
        session: &SessionId,
        input: &str,
    ) -> Result<Option<u64>, InboxError> {
        let origin: Option<i64> = conn
            .query_row(
                "SELECT turn_origin_seq FROM session_resume_input
                 WHERE session_id = ?1 AND input_id = ?2",
                rusqlite::params![session.as_str(), input],
                |row| row.get(0),
            )
            .optional()?;
        match origin.filter(|value| *value > 0) {
            Some(value) => u64::try_from(value)
                .map(Some)
                .map_err(|_| InboxError::PendingBound("resume turn origin seq negative")),
            None => Ok(None),
        }
    }

    fn auto_resume_input_eligible_within(
        tx: &GovernedTransaction<'_>,
        held: &HeldWriters,
        aggregate: &AggregateId,
        session: &SessionId,
        candidate: &PendingInput,
    ) -> Result<bool, InboxError> {
        if candidate.kind != PromotedInputKind::Synthetic {
            return Ok(true);
        }
        let binding: Option<(i64, i64)> = tx
            .query_row(
                "SELECT active, turn_origin_seq FROM session_resume_input
                 WHERE session_id = ?1 AND input_id = ?2",
                rusqlite::params![session.as_str(), candidate.input.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((active, turn_origin_seq)) = binding else {
            return Ok(true);
        };
        if active == 0 {
            EventStore::verify_writer_within(tx, aggregate, held.token(aggregate)?)?;
            tx.execute(
                "DELETE FROM session_pending
                 WHERE session_id = ?1 AND id = ?2 AND input_type = 'synthetic'",
                rusqlite::params![session.as_str(), candidate.input.as_str()],
            )?;
            return Ok(false);
        }
        let newer_human: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM event
                 WHERE aggregate_family = 'session' AND aggregate_id = ?1
                   AND type = 'session.input.admitted.1'
                   AND seq > ?2
                   AND CASE WHEN json_valid(data)
                       THEN COALESCE(json_extract(data, '$.input.type'), json_extract(data, '$.kind'), 'user') = 'user'
                            AND COALESCE(json_extract(data, '$.input.data.metadata.origin'), '') != 'seat-startup'
                       ELSE 0
                   END
                 LIMIT 1",
                rusqlite::params![session.as_str(), turn_origin_seq],
                |row| row.get(0),
            )
            .optional()?;
        if newer_human.is_some() {
            EventStore::verify_writer_within(tx, aggregate, held.token(aggregate)?)?;
            tx.execute(
                "UPDATE session_resume_input SET active = 0
                 WHERE session_id = ?1 AND input_id = ?2",
                rusqlite::params![session.as_str(), candidate.input.as_str()],
            )?;
            tx.execute(
                "DELETE FROM session_pending
                 WHERE session_id = ?1 AND id = ?2 AND input_type = 'synthetic'",
                rusqlite::params![session.as_str(), candidate.input.as_str()],
            )?;
            return Ok(false);
        }
        Ok(true)
    }

    /// The background result that opened the turn `session` runs, while no
    /// visible user input has joined it.
    pub fn woken_by_within(
        connection: &rusqlite::Connection,
        session: &SessionId,
    ) -> Result<Option<MessageId>, InboxError> {
        let visibility =
            grapt_store::history_visibility::HistoryVisibility::read(connection, session)?;
        super::woken_turn::turn_opener(connection, session, i64::MAX, &visibility.sql("seq"))
    }
}

impl<S: InboxStore> Inbox<S> {
    /// The durable sequence at which a promoted input entered projected
    /// history, or `None` if this input has not been promoted into this
    /// Session.
    ///
    /// This is the read that lets an execution adapter prove a promotion is
    /// durable before it builds a Step on top of it: the projected user
    /// message and the promoted event commit in one transaction, so a row
    /// here means the transcript boundary has actually happened.
    pub fn promoted_cursor(
        &self,
        session: &SessionId,
        input: &MessageId,
    ) -> Result<Option<u64>, InboxError> {
        let seq: Option<i64> = self
            .store
            .connection()
            .query_row(
                "SELECT seq FROM session_message
                 WHERE id = ?1 AND session_id = ?2 AND type IN ('user', 'synthetic')",
                rusqlite::params![input.as_str(), session.as_str()],
                |r| r.get(0),
            )
            .map(Some)
            .or_else(|e| {
                if e == rusqlite::Error::QueryReturnedNoRows {
                    Ok(None)
                } else {
                    Err(e)
                }
            })?;
        match seq {
            None => Ok(None),
            Some(raw) => u64::try_from(raw).map(Some).map_err(|_| {
                // A negative sequence is corruption, not a position. Returning
                // it as 0 would place a Step before history it must follow.
                InboxError::Corruption {
                    input: input.clone(),
                    reason: format!("projected message sequence {raw} is negative"),
                }
            }),
        }
    }

    /// Read the exact projected user message produced by promotion.
    pub fn promoted_input(
        &self,
        session: &SessionId,
        input: &MessageId,
    ) -> Result<PromotedInput, InboxError> {
        let (text, seq, metadata_bounded, metadata): (String, i64, bool, Option<String>) =
            self.store.connection().query_row(
                "SELECT text, seq,
                    metadata_json IS NULL OR length(CAST(metadata_json AS BLOB)) <= 65536,
                    CASE WHEN length(CAST(metadata_json AS BLOB)) <= 65536 THEN metadata_json END
             FROM session_message
             WHERE id = ?1 AND session_id = ?2 AND type IN ('user', 'synthetic')",
                rusqlite::params![input.as_str(), session.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
        if !metadata_bounded {
            return Err(InboxError::PendingBound(
                "promoted metadata exceeds 65536 bytes",
            ));
        }
        let metadata = metadata
            .map(|raw| serde_json::from_str(&raw))
            .transpose()
            .map_err(|_| InboxError::Corruption {
                input: input.clone(),
                reason: "promoted metadata is invalid JSON".into(),
            })?;
        let seq = u64::try_from(seq).map_err(|_| InboxError::Corruption {
            input: input.clone(),
            reason: format!("projected message sequence {seq} is negative"),
        })?;
        if !grapt_store::history_visibility::HistoryVisibility::read(
            self.store.connection(),
            session,
        )?
        .contains(seq)
        {
            return Err(InboxError::Corruption {
                input: input.clone(),
                reason: "requested input was removed from the conversation".into(),
            });
        }
        Ok(PromotedInput {
            text,
            seq,
            metadata,
        })
    }

    /// Who owns approvals during `input`'s turn: `input` itself when it is a
    /// user input, or the latest visible promoted user input before `input`
    /// when `input` is synthetic, and then whether a background result opened
    /// that turn.
    pub fn approval_owner(
        &self,
        session: &SessionId,
        input: &MessageId,
    ) -> Result<TurnOwner, InboxError> {
        let (kind, seq): (String, i64) = self.store.connection().query_row(
            "SELECT type, seq
             FROM session_message
             WHERE id = ?1 AND session_id = ?2 AND type IN ('user', 'synthetic')",
            rusqlite::params![input.as_str(), session.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let raw_seq = u64::try_from(seq).map_err(|_| InboxError::Corruption {
            input: input.clone(),
            reason: format!("projected message sequence {seq} is negative"),
        })?;
        let visibility = grapt_store::history_visibility::HistoryVisibility::read(
            self.store.connection(),
            session,
        )?;
        if !visibility.contains(raw_seq) {
            return Err(InboxError::Corruption {
                input: input.clone(),
                reason: "requested input was removed from the conversation".into(),
            });
        }
        if kind == "user" {
            return Ok(Some(input.clone()).into());
        }
        let visible = visibility.sql("seq");
        let sql = format!(
            "SELECT id FROM session_message
             WHERE session_id = ?1 AND type = 'user' AND seq < ?2 AND ({visible})
             ORDER BY seq DESC LIMIT 1"
        );
        let owner: Option<String> = self
            .store
            .connection()
            .query_row(&sql, rusqlite::params![session.as_str(), seq], |row| {
                row.get(0)
            })
            .optional()?;
        let owner = owner
            .map(|raw| {
                raw.parse::<MessageId>()
                    .map_err(|_| InboxError::Corruption {
                        input: input.clone(),
                        reason: format!("owning user message id {raw:?} is invalid"),
                    })
            })
            .transpose()?;
        Ok(TurnOwner {
            input: owner,
            woken: super::woken_turn::turn_opener(
                self.store.connection(),
                session,
                i64::MAX,
                &visible,
            )?
            .is_some(),
        })
    }

    /// Promote every eligible pending input at this boundary. Each iteration
    /// selects the NEXT eligible input under the same immediate transaction
    /// that appends its promoted event and consumes it —
    /// concurrent promoters serialize into ordering, never a stale plan.
    /// `mint` is infallible, so a boundary can never end part-complete for
    /// want of an id.
    pub fn promote(
        &mut self,
        session: &SessionId,
        scope: PromoteScope,
        mint: &mut dyn FnMut() -> EventId,
        created_ms: i64,
    ) -> Result<Vec<Promoted>, InboxError> {
        let mut promoted = Vec::new();
        let mut queue_taken = false;
        loop {
            // Once a queued input has been taken, the remaining iterations are
            // steer-only: `InputAtIdle` permits one ordinary queued input per
            // boundary.
            let scope = if queue_taken {
                PromoteScope::Steer
            } else {
                scope
            };
            match self.promote_next(session, scope, mint, created_ms)? {
                Some(next) => {
                    queue_taken |= next.delivery == DeliveryMode::Queue;
                    promoted.push(next);
                }
                None => break,
            }
        }
        Ok(promoted)
    }

    /// Promote AT MOST ONE pending input, in one immediate transaction.
    ///
    /// This is the unit an execution drain needs. One input, one transaction:
    /// the caller decides how many of these make a boundary, and a queued
    /// input's promotion is separated from the Step that answers it by a real
    /// decision rather than by a loop it cannot interrupt.
    ///
    /// A drain calls this repeatedly at one boundary to promote a batch of
    /// steers — which is correct, because the user typed all of them into the
    /// same turn — but never to sweep a queue: exactly one queued input is
    /// offered per idle boundary, and continuation is reevaluated before
    /// another.
    ///
    /// The order is still the law: the earliest steer wins, and a queued input
    /// is offered only under [`PromoteScope::InputAtIdle`], when no steer is
    /// eligible. A genuine human promotion also resumes previously stopped
    /// native notices before its next Step; it does not resume other queues.
    pub fn promote_next(
        &mut self,
        session: &SessionId,
        scope: PromoteScope,
        mint: &mut dyn FnMut() -> EventId,
        created_ms: i64,
    ) -> Result<Option<Promoted>, InboxError> {
        match self.promote_next_with_retirement(session, scope, mint, created_ms)? {
            PromoteOutcome::Promoted(promoted) => Ok(Some(promoted)),
            PromoteOutcome::RetiredOnly { .. } | PromoteOutcome::Empty => Ok(None),
        }
    }

    /// Promote the next eligible pending input, distinguishing an empty
    /// promotion that retired stale synthetic resume rows from a no-op so
    /// callers can refresh live pending-input listeners.
    pub fn promote_next_with_retirement(
        &mut self,
        session: &SessionId,
        scope: PromoteScope,
        mint: &mut dyn FnMut() -> EventId,
        created_ms: i64,
    ) -> Result<PromoteOutcome, InboxError> {
        let held = self.store.held_writers();
        let aggregate = AggregateId::Session(session.clone());
        let tx = self.store.governed_transaction()?;

        // A pending compaction never holds input: it runs inside the next
        // promoted input's first Step, so holding that input would leave it
        // pending forever.
        let outcome = {
            // A closed delivery vocabulary must reject corrupt durable work,
            // not hide it behind the valid-value filters below. Otherwise an
            // unknown row can strand a Session while this boundary reports no
            // eligible work.
            let invalid: Option<(String, String)> = tx
                .query_row(
                    "SELECT id, delivery FROM session_pending
                     WHERE session_id = ?1 AND delivery NOT IN ('steer', 'queue')
                     ORDER BY admitted_seq LIMIT 1",
                    [session.as_str()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map(Some)
                .or_else(|e| {
                    if e == rusqlite::Error::QueryReturnedNoRows {
                        Ok(None)
                    } else {
                        Err(e)
                    }
                })?;
            if let Some((input_raw, delivery_raw)) = invalid {
                let input: MessageId = input_raw.parse().map_err(|e: grapt_types::IdError| {
                    InboxError::CorruptPendingId {
                        raw: input_raw,
                        reason: e.to_string(),
                    }
                })?;
                return Err(InboxError::Corruption {
                    input,
                    reason: format!(
                        "pending delivery {delivery_raw:?} outside the closed vocabulary"
                    ),
                });
            }

            // Use the bounded, corroborated pending fold inside the promotion
            // transaction. A held or superseded native notice must not block a
            // later human input, and its authority must still be current here.
            let mut pending = Inbox::pending_inputs_within(&tx, session)?;
            pending.retain(|input| super::question_delivery::may_promote(input, scope));
            pending.sort_by_key(|input| promotion_order(input, scope));
            let mut next = None;
            let mut retired = 0usize;
            for candidate in pending {
                if candidate.delivery == DeliveryMode::Queue
                    && scope != PromoteScope::InputAtIdle
                    && !Inbox::resumed_native_queue_within(&tx, session, &candidate)?
                {
                    continue;
                }
                if !Inbox::native_mail_input_eligible_within(&tx, session, &candidate)? {
                    continue;
                }
                if Inbox::auto_resume_input_eligible_within(
                    &tx, &held, &aggregate, session, &candidate,
                )? {
                    next = Some(candidate);
                    break;
                }
                retired = retired.saturating_add(1);
            }
            let Some(selected) = next else {
                tx.commit()?.discard();
                return Ok(if retired > 0 {
                    PromoteOutcome::RetiredOnly { retired }
                } else {
                    PromoteOutcome::Empty
                });
            };
            Inbox::resume_native_mail_after_human_within(
                &tx, &held, session, &selected, created_ms,
            )?;
            let input = selected.input;
            let delivery = selected.delivery;

            let event_id = mint();
            let data = json!({
                "sessionID": session.as_str(),
                "inputID": input.as_str(),
            });
            let version = EventVersion::new(1).ok_or(InboxError::Version)?;
            let appended = EventStore::append_within(
                &tx,
                AppendInput {
                    id: &event_id,
                    aggregate: aggregate.clone(),
                    writer: held.token(&aggregate)?,
                    kind_name: "session.input.promoted",
                    version,
                    created_ms,
                    data: &data,
                },
                &mut [&mut InboxProjector],
            )?;
            tx.commit()?.discard();
            let seq = match appended {
                Appended::Committed { seq } | Appended::Idempotent { seq } => seq,
            };
            PromoteOutcome::Promoted(Promoted {
                input,
                delivery,
                seq,
            })
        };
        Ok(outcome)
    }
}
