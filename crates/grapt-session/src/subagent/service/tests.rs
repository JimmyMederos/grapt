use super::*;
use delivery::{
    acknowledge_presented_using, acknowledge_using, claim_using, deliver_using,
    publish_background_using, MailWriter,
};

/// The delivery status of an operation row, after strict decode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::subagent) enum DeliveryStatus {
    Unclaimed,
    Delivering(DeliveryClaimId, ClaimRoute),
    Delivered(DeliveryClaimId, ClaimRoute),
    Failed(DeliveryClaimId, ClaimRoute),
    Quarantined(DeliveryClaimId, ClaimRoute),
    Acknowledged(DeliveryClaimId, ClaimRoute, DeliverySettlement),
    Cleaned(DeliveryClaimId, ClaimRoute, DeliverySettlement),
}

/// An owning store for subagent lifecycle fixtures.
#[derive(Debug)]
pub(in crate::subagent) struct SubagentService {
    store: EventStore,
    limits: DeliveryLimits,
}

impl<'a> MailWriter<'a> {
    fn unconditional(store: &'a mut EventStore) -> Self {
        Self::new(store, &|| false)
    }
}

impl SubagentService {
    pub fn new(store: EventStore, limits: DeliveryLimits) -> Result<Self, SubagentError> {
        ensure_schema_on(&store)?;
        Ok(Self { store, limits })
    }

    pub fn store(&self) -> &EventStore {
        &self.store
    }

    /// Admit an operation (not yet running). The admission facts are immutable;
    /// a duplicate operation id is refused by the primary key. The effective
    /// graph is a required admission fact.
    pub fn open(
        &mut self,
        admission: &SubagentAdmission,
        created_ms: i64,
    ) -> Result<(), SubagentError> {
        open_on(&self.store, admission, created_ms)
    }

    /// Start an admitted operation running under a runtime generation.
    pub fn start(
        &mut self,
        operation: &SubagentOperationId,
        generation: u64,
        updated_ms: i64,
    ) -> Result<CasOutcome, SubagentError> {
        start_on(
            &mut self.store,
            operation,
            RuntimeGeneration::new(generation),
            updated_ms,
        )
    }

    /// Settle a running operation to a domain terminal. Delivery is untouched —
    /// terminal does NOT imply delivered.
    pub fn settle(
        &mut self,
        operation: &SubagentOperationId,
        terminal: &SubagentTerminal,
        updated_ms: i64,
    ) -> Result<CasOutcome, SubagentError> {
        settle_on(&mut self.store, operation, terminal, updated_ms)
    }

    /// A running operation whose external effect is ambiguous (a dead runtime
    /// with a possibly-live provider/tool effect) becomes ExternallyAmbiguous —
    /// never auto-replayed; a later `reconcile` moves it to a terminal.
    pub fn mark_ambiguous(
        &mut self,
        operation: &SubagentOperationId,
        evidence: &AmbiguityEvidence,
        updated_ms: i64,
    ) -> Result<CasOutcome, SubagentError> {
        self.cas_status(
            operation,
            "UPDATE subagent_operation
             SET status = 'ambiguous', evidence = ?2, generation = NULL, time_updated = ?3
             WHERE operation_id = ?1 AND status = 'running'",
            rusqlite::params![operation.as_str(), evidence.as_str(), updated_ms],
            &["running"],
        )
    }

    /// Reconcile an ExternallyAmbiguous operation to a domain terminal. This is
    /// the ONLY path out of ambiguity — there is no auto-replay.
    pub fn reconcile(
        &mut self,
        operation: &SubagentOperationId,
        terminal: &SubagentTerminal,
        updated_ms: i64,
    ) -> Result<CasOutcome, SubagentError> {
        let status = terminal.status_str();
        let terminal = TerminalColumns::from_terminal(terminal)?;
        self.cas_status(
            operation,
            "UPDATE subagent_operation
             SET status = ?2, output = ?3, error = ?4, reason = ?5,
                 artifact_id = ?6, artifact_length = ?7, artifact_digest = ?8,
                 artifact_disposition = ?9, evidence = NULL, time_updated = ?10
             WHERE operation_id = ?1 AND status = 'ambiguous'",
            rusqlite::params![
                operation.as_str(),
                status,
                terminal.output,
                terminal.error,
                terminal.reason,
                terminal.artifact_id,
                terminal.artifact_length,
                terminal.artifact_digest,
                terminal.artifact_disposition,
                updated_ms
            ],
            &["ambiguous"],
        )
    }

    /// Cleanup is a separate terminal transition after acknowledgment. It
    /// never erases the operation, delivery claim, artifact reference or event.
    pub fn cleanup(
        &mut self,
        operation: &SubagentOperationId,
        claim: &str,
        generation: u64,
        cleaned_ms: i64,
    ) -> Result<CasOutcome, SubagentError> {
        let claim_id = test_claim_id(claim);
        let generation = RuntimeGeneration::new(generation);
        let tx = self.store.governed_transaction()?;
        let outcome = match decode_row(&tx, operation)? {
            Some(DecodedRow {
                delivery:
                    DecodedDelivery::Claimed {
                        id,
                        generation: claimed_generation,
                        acknowledged: true,
                        cleaned,
                        ..
                    },
                ..
            }) if id == claim_id && claimed_generation == generation => {
                if cleaned {
                    CasOutcome::AlreadyTerminal
                } else {
                    let updated = tx.execute(
                        "UPDATE subagent_operation SET time_cleaned = ?2, time_updated = ?2
                         WHERE operation_id = ?1 AND claim_id = ?3 AND claim_generation = ?4
                           AND time_acknowledged IS NOT NULL AND time_cleaned IS NULL",
                        rusqlite::params![
                            operation.as_str(),
                            cleaned_ms,
                            claim_id.as_str(),
                            generation_to_i64(generation)?
                        ],
                    )?;
                    exactly_one(operation, updated)?;
                    CasOutcome::Applied
                }
            }
            _ => CasOutcome::NotLive,
        };
        tx.commit()?.discard();
        Ok(outcome)
    }

    /// Recover after a runtime replacement: every operation still `running`
    /// under a generation OTHER than `current`, and every operation still
    /// `admitted`, settles `Cancelled(ProcessLoss)` — never replayed. Called
    /// before `current` admits anything, so an `admitted` row was left by a
    /// runtime that died between admission and start and has no owner left to
    /// start or settle it. All selected ids are strictly decoded BEFORE any
    /// mutation, so a corrupt id fails closed without a partial write.
    pub fn settle_dead_generation(
        &mut self,
        current: u64,
        updated_ms: i64,
    ) -> Result<Vec<SubagentOperationId>, SubagentError> {
        settle_dead_generation_on(&mut self.store, RuntimeGeneration::new(current), updated_ms)
    }

    fn cas_status(
        &mut self,
        operation: &SubagentOperationId,
        sql: &str,
        params: impl rusqlite::Params,
        from_states: &[&str],
    ) -> Result<CasOutcome, SubagentError> {
        cas_status_on(&mut self.store, operation, sql, params, from_states)
    }

    /// Publish at most eight finished background operations. Stable identities
    /// let a crash between claim and delivery resume that exact handoff.
    pub fn publish_background_on(
        store: &mut EventStore,
        parent: &SessionId,
        limits: DeliveryLimits,
    ) -> Result<usize, SubagentError> {
        publish_background_using(&mut MailWriter::unconditional(store), parent, limits)
    }

    /// Release inbox capacity only for a result already captured with a permit.
    pub fn acknowledge_presented_on(
        store: &mut EventStore,
        parent: &SessionId,
    ) -> Result<(), SubagentError> {
        acknowledge_presented_using(&mut MailWriter::unconditional(store), parent)
    }

    /// Claim the delivery of a settled, undelivered operation, binding the
    /// EXACT delivery coordinates. Exactly-once: the first claim wins; any later
    /// claim loses. The claim route MUST match the operation's mode.
    pub fn claim(
        &mut self,
        operation: &SubagentOperationId,
        claim: &DeliveryClaim,
        updated_ms: i64,
    ) -> Result<ClaimOutcome, SubagentError> {
        claim_using(
            &mut MailWriter::unconditional(&mut self.store),
            operation,
            claim,
            updated_ms,
        )
    }

    /// Deliver a background result as an artifact-backed operation-delivery
    /// fact. It is never a user input and carries no steer/queue mode.
    pub fn deliver(
        &mut self,
        operation: &SubagentOperationId,
        claim: &str,
        generation: u64,
        event: &str,
        created_ms: i64,
    ) -> Result<CasOutcome, SubagentError> {
        deliver_using(
            &mut MailWriter::unconditional(&mut self.store),
            self.limits,
            operation,
            &test_claim_id(claim),
            RuntimeGeneration::new(generation),
            &event
                .parse()
                .unwrap_or_else(|error| panic!("fixture event {event}: {error}")),
            created_ms,
        )
    }

    /// Acknowledge one exact delivered fact and release its parent-inbox
    /// capacity. Delivery remains auditable on the operation row.
    pub fn acknowledge(
        &mut self,
        operation: &SubagentOperationId,
        claim: &str,
        generation: u64,
        acknowledged_ms: i64,
    ) -> Result<CasOutcome, SubagentError> {
        acknowledge_using(
            &mut MailWriter::unconditional(&mut self.store),
            operation,
            &test_claim_id(claim),
            RuntimeGeneration::new(generation),
            acknowledged_ms,
        )
    }

    pub fn status(
        &self,
        id: &SubagentOperationId,
    ) -> Result<OperationStatus, Box<dyn std::error::Error>> {
        Ok(self.get(id)?.ok_or("missing operation")?.0)
    }

    pub fn delivery(
        &self,
        id: &SubagentOperationId,
    ) -> Result<DeliveryStatus, Box<dyn std::error::Error>> {
        Ok(self.get(id)?.ok_or("missing operation")?.1)
    }

    /// The strictly-decoded status and delivery of an operation. Delegates to
    /// the single strict decoder, so a malformed persisted target surfaces as
    /// `Corruption` here too.
    pub fn get(
        &self,
        operation: &SubagentOperationId,
    ) -> Result<Option<(OperationStatus, DeliveryStatus)>, SubagentError> {
        let Some(row) = decode_row(self.store.connection(), operation)? else {
            return Ok(None);
        };
        let delivery = match row.delivery {
            DecodedDelivery::Unclaimed => DeliveryStatus::Unclaimed,
            DecodedDelivery::Claimed {
                id,
                route,
                delivered,
                settlement,
                acknowledged,
                cleaned,
                ..
            } => {
                let settled = settlement.ok_or_else(|| SubagentError::Corruption {
                    operation: operation.clone(),
                    reason: "delivered state has no durable settlement".into(),
                });
                if cleaned {
                    DeliveryStatus::Cleaned(id, route, settled?)
                } else if acknowledged {
                    DeliveryStatus::Acknowledged(id, route, settled?)
                } else if delivered {
                    match settled? {
                        DeliverySettlement::Completed => DeliveryStatus::Delivered(id, route),
                        DeliverySettlement::Failed => DeliveryStatus::Failed(id, route),
                        DeliverySettlement::Quarantined => DeliveryStatus::Quarantined(id, route),
                    }
                } else {
                    DeliveryStatus::Delivering(id, route)
                }
            }
        };
        Ok(Some((row.status, delivery)))
    }
}

fn test_claim_id(raw: &str) -> DeliveryClaimId {
    DeliveryClaimId::new(raw).unwrap_or_else(|| panic!("fixture claim {raw}"))
}
