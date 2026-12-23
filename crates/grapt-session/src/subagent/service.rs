//! Write-side subagent operation service over `grapt_store::EventStore`.
//!
//! `subagent_operation` is a durable, directly-written table (the oracle's
//! subagent state is not event-sourced — `waivers.json` corrected-expectation).
//! It is NOT a generic status with a nullable-field bag: CHECK constraints
//! encode the tagged state and delivery unions, so an impossible combination
//! (running+delivered, unclaimed+claim, terminal payload leftovers) cannot be
//! written, and every read strictly decodes and fails closed. Every transition
//! decides legality and writes inside ONE immediate transaction via conditional
//! SQL. The one durable EVENT the domain emits is a typed operation-delivery
//! fact on the PARENT, appended through the inbox seam in the same
//! transaction that marks the operation Delivered — and its payload is DERIVED
//! from the stored admission + terminal + claim, never caller-authored.

use crate::inbox::Inbox;
use crate::subagent::operation::{
    ArtifactBackedOutput, ClaimRoute, DeliveryClaim, DeliveryLimits, DeliverySettlement,
    OperationStatus, SubagentAdmission, SubagentCancelReason, SubagentMode, SubagentTerminal,
};
use grapt_store::EventStore;
use grapt_types::{
    AgentId, AmbiguityEvidence, ArtifactDigest, ArtifactId, ArtifactRef, CaptureDisposition,
    CasOutcome, DeliveryClaimId, EffectiveGraphId, EventId, MessageId, ModelId, ModelVariantId,
    OperationId, ProviderId, RuntimeGeneration, SessionId, SubagentOperationId, ToolCallId,
};

mod codec;
mod delivery;
mod followup;
mod listing;
mod message;
mod reads;
mod sender;

pub use delivery::reconcile_mail_on;
pub use followup::{authorize_message_on, send_message_unless_cancelled_on, ChildOperationContext};
pub use followup::{
    cancel_child_followups_on, cancel_followup_on, cancel_stale_followups_on, claim_followup_on,
    existing_followup_on, followup_cause_on, followup_on, followup_run_on, latest_followup_on,
    next_followup_on, queue_followup_on, queued_followups_on, FollowupCancelReason,
    FollowupDecision, FollowupReceipt, FollowupRun, FollowupStart, FollowupState,
};
pub use listing::{list_children_on, unsettled_on, ChildOperation, ChildOperationPage};
pub use message::AgentMessageReceipt;
pub use reads::{child_context_on, child_operation_on, next_generation_on};
pub use sender::AgentMessageRequest;

use codec::{
    decode_bounded_row, decode_row, exactly_one, generation_to_i64, status_label, TerminalColumns,
};
use message::admit_message_within;

#[derive(Debug, thiserror::Error)]
pub enum SubagentError {
    #[error("agent followup: {reason}")]
    Followup { reason: String },
    #[error("agent followup: {0}")]
    FollowupMessageDecode(#[source] grapt_store::agent_message::AgentMessageError),
    #[error("agent followup: {0}")]
    FollowupPresentationDecode(#[source] grapt_store::operation_mail::OperationMailDecodeError),
    #[error("agent message: {0}")]
    AgentMessageDecode(#[source] grapt_store::agent_message::AgentMessageError),
    #[error("agent message: {reason}")]
    AgentMessage { reason: String },
    #[error("agent message: agent message exceeds its text, identity or time bounds")]
    InvalidAgentMessage,
    #[error("agent message: the recipient's agent mailbox is full")]
    AgentMailboxFull,
    #[error("sqlite: malformed JSON")]
    TargetMailJson(#[source] serde_json::Error),
    #[error("sqlite: {0}")]
    TargetMailSqliteJson(#[source] rusqlite::Error),
    #[error("agent message: {context}{source}")]
    AgentMessageJson {
        context: &'static str,
        #[source]
        source: serde_json::Error,
    },
    #[error("agent message: {0}")]
    AgentMessageWrite(#[source] grapt_store::WriteError),
    #[error("agent message: {0}")]
    AgentMessageManifest(#[source] grapt_store::session_tool_identity::IdentityError),
    #[error("agent message: {context}: {source}")]
    AgentMessageIdentity {
        context: &'static str,
        #[source]
        source: grapt_types::IdError,
    },
    #[error("agent followup: {context}{source}")]
    FollowupJson {
        context: &'static str,
        #[source]
        source: serde_json::Error,
    },
    #[error("agent followup: {0}")]
    FollowupInboxEvent(#[source] crate::inbox::InboxEventError),
    #[error("agent mail presentation: {0}")]
    MailPresentation(#[source] crate::inbox::operation_mail::OperationMailError),
    #[error("agent mail reconciliation was cancelled")]
    MailReconciliationCancelled,
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Inbox(#[from] crate::inbox::InboxError),
    #[error("operation {operation}: durable record corrupt: {reason}")]
    Corruption {
        operation: SubagentOperationId,
        reason: String,
    },
    #[error("stored operation id {raw:?} is corrupt: {reason}")]
    CorruptOperationId { raw: String, reason: String },
    #[error("operation {operation}: claim route {route} does not match the {mode} mode")]
    MisroutedClaim {
        operation: SubagentOperationId,
        route: &'static str,
        mode: &'static str,
    },
    #[error("operation {operation}: cannot deliver a {route} claim as an operation delivery")]
    WrongRouteForDelivery {
        operation: SubagentOperationId,
        route: &'static str,
    },
    #[error(
        "operation {operation}: claim parent does not match the operation's immutable parent route"
    )]
    ClaimParentMismatch { operation: SubagentOperationId },
    #[error("operation {operation}: claim generation {presented} is stale; terminal generation is {terminal}")]
    StaleGeneration {
        operation: SubagentOperationId,
        presented: u64,
        terminal: u64,
    },
    #[error("operation {operation}: only a verified completed result can be delivered")]
    MissingDeliveryArtifact { operation: SubagentOperationId },
    #[error("runtime generation {value} does not fit the storage edge")]
    GenerationOutOfRange { value: u64 },
    #[error("artifact length {value} does not fit the storage edge")]
    ArtifactLengthOutOfRange { value: u64 },
    #[error("session {child} is recorded as the child of {count} subagent operations")]
    AmbiguousChild { child: String, count: usize },
}

/// Outcome of a delivery claim — the exactly-once arbiter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimOutcome {
    /// This claim took a settled, undelivered operation.
    Won,
    /// Another claim already holds it, it is not settled, or it is unknown.
    Lost,
}

/// A strictly-decoded operation row. The immutable admission identities (child,
/// agent, parent route) and the delivery coordinates are validated newtypes;
/// any malformed persisted value stops the operation before it acts on raw strings.
struct DecodedRow {
    child: SessionId,
    parent: SessionId,
    mode: SubagentMode,
    run_generation: Option<RuntimeGeneration>,
    status: OperationStatus,
    delivery: DecodedDelivery,
}

const START_OPERATION_SQL: &str = "UPDATE subagent_operation
    SET status='running',generation=?2,run_generation=?2,time_updated=?3
    WHERE operation_id=?1 AND status='admitted'";

/// Rows a replaced runtime left without an owner: running under another
/// generation, or admitted and never started (admission records none).
const DEAD_GENERATION: &str = "(status = 'running' AND generation IS NOT NULL AND generation <> ?1)
    OR status = 'admitted'";

/// The run generation of an operation that settled without ever starting.
///
/// No runtime runs under it: [`next_generation_on`] starts at 1. Settling an
/// admitted operation records it, so delivery can claim the terminal under
/// an explicit generation instead of finding none.
const NEVER_STARTED_GENERATION: RuntimeGeneration = RuntimeGeneration::FIRST;

/// Terminals an earlier build settled from `admitted` without recording
/// [`NEVER_STARTED_GENERATION`]; delivery could never claim them.
const STRANDED_NEVER_STARTED: &str = "status IN ('cancelled', 'failed') AND run_generation IS NULL";

const CREATE_SUBAGENT_OPERATION: &str = "CREATE TABLE IF NOT EXISTS subagent_operation (
    operation_id TEXT PRIMARY KEY,
    family_operation_id TEXT NOT NULL UNIQUE,
    child_session_id TEXT NOT NULL,
    parent_session_id TEXT NOT NULL,
    agent TEXT NOT NULL,
    model_provider TEXT,
    model_id TEXT,
    model_variant TEXT,
    description TEXT NOT NULL,
    mode TEXT NOT NULL CHECK (mode IN ('background', 'foreground')),
    tool_call_id TEXT,
    effective_graph_id TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN
        ('admitted', 'running', 'completed', 'failed', 'cancelled', 'ambiguous')),
    generation INTEGER,
    run_generation INTEGER,
    output TEXT,
    artifact_id TEXT,
    artifact_length INTEGER,
    artifact_digest TEXT,
    artifact_disposition TEXT,
    error TEXT,
    reason TEXT CHECK (reason IS NULL OR reason IN ('process-loss', 'interrupted')),
    evidence TEXT,
    delivery TEXT NOT NULL CHECK (delivery IN ('unclaimed', 'delivering', 'delivered')),
    delivery_settlement TEXT CHECK (delivery_settlement IS NULL OR delivery_settlement IN
        ('completed', 'failed', 'quarantined')),
    claim_id TEXT,
    claim_generation INTEGER,
    claim_route TEXT CHECK (claim_route IS NULL OR claim_route IN ('synthetic', 'tool-result')),
    target_parent TEXT,
    target_input TEXT,
    time_delivered INTEGER,
    time_acknowledged INTEGER,
    time_cleaned INTEGER,
    time_created INTEGER NOT NULL,
    time_updated INTEGER NOT NULL,
    CHECK ((status = 'running') = (generation IS NOT NULL)),
    CHECK ((status = 'completed') = (output IS NOT NULL)),
    CHECK ((status = 'completed') = (artifact_id IS NOT NULL)),
    CHECK ((artifact_id IS NULL) = (artifact_length IS NULL)),
    CHECK ((artifact_id IS NULL) = (artifact_digest IS NULL)),
    CHECK ((artifact_id IS NULL) = (artifact_disposition IS NULL)),
    CHECK ((status = 'failed') = (error IS NOT NULL)),
    CHECK ((status = 'cancelled') = (reason IS NOT NULL)),
    CHECK ((status = 'ambiguous') = (evidence IS NOT NULL)),
    CHECK ((delivery = 'unclaimed') = (claim_id IS NULL)),
    CHECK ((claim_id IS NULL) = (claim_route IS NULL)),
    CHECK ((claim_id IS NULL) = (claim_generation IS NULL)),
    CHECK ((claim_id IS NULL) = (target_parent IS NULL)),
    CHECK ((claim_id IS NULL) = (target_input IS NULL)),
    CHECK ((delivery = 'delivered') = (time_delivered IS NOT NULL)),
    CHECK ((delivery = 'delivered') = (delivery_settlement IS NOT NULL)),
    CHECK (delivery_settlement <> 'completed' OR status = 'completed'),
    CHECK (delivery_settlement <> 'failed' OR status IN ('failed', 'cancelled')),
    CHECK (delivery_settlement <> 'quarantined' OR status = 'ambiguous'),
    CHECK (time_acknowledged IS NULL OR delivery = 'delivered'),
    CHECK (time_cleaned IS NULL OR time_acknowledged IS NOT NULL),
    CHECK (delivery = 'unclaimed'
           OR status IN ('completed', 'failed', 'cancelled', 'ambiguous')),
    CHECK (target_parent IS NULL OR target_parent = parent_session_id),
    CHECK ((model_provider IS NULL) = (model_id IS NULL)),
    CHECK (model_variant IS NULL OR model_id IS NOT NULL)
);";

/// Install the subagent schema on a BORROWED store.
///
/// Idempotent, and safe to call on a store the product already opened: the
/// inbox seam shares this database, because delivery admits on the parent.
pub fn ensure_schema_on(store: &EventStore) -> Result<(), SubagentError> {
    Inbox::ensure_tables(store.connection())?;
    migrate_subagent_table(store.connection())?;
    store
        .connection()
        .execute_batch(CREATE_SUBAGENT_OPERATION)?;
    store
        .connection()
        .execute_batch(followup::CREATE_FOLLOWUP_TABLES)?;
    Ok(())
}

/// [`ensure_schema_on`] inside a transaction the caller holds, so a
/// composition can install several owners' schemas in one commit. A
/// legacy table needs its own migration transaction and is refused here;
/// upgrade it through [`ensure_schema_on`].
pub fn ensure_schema_within(tx: &rusqlite::Transaction<'_>) -> Result<(), SubagentError> {
    Inbox::ensure_tables(tx)?;
    migrate_subagent_table(tx)?;
    tx.execute_batch(CREATE_SUBAGENT_OPERATION)?;
    tx.execute_batch(followup::CREATE_FOLLOWUP_TABLES)?;
    Ok(())
}

fn migrate_subagent_table(conn: &rusqlite::Connection) -> Result<(), SubagentError> {
    let active_exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'table' AND name = 'subagent_operation'",
        [],
        |row| row.get(0),
    )?;
    if active_exists == 0 {
        return Ok(());
    }
    let family_column: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('subagent_operation')
             WHERE name = 'family_operation_id'",
        [],
        |row| row.get(0),
    )?;
    if family_column == 0 {
        let legacy_exists: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name = 'subagent_operation_legacy_synthetic'",
            [],
            |row| row.get(0),
        )?;
        if legacy_exists != 0 {
            return Err(SubagentError::Sqlite(rusqlite::Error::InvalidQuery));
        }
        conn.execute_batch(
            "BEGIN IMMEDIATE;
                 ALTER TABLE subagent_operation
                 RENAME TO subagent_operation_legacy_synthetic;
                 COMMIT;",
        )?;
        return Ok(());
    }
    let settlement_column: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('subagent_operation')
             WHERE name = 'delivery_settlement'",
        [],
        |row| row.get(0),
    )?;
    if settlement_column != 0 {
        return Ok(());
    }

    conn.execute_batch("BEGIN IMMEDIATE")?;
    let migrated = (|| -> Result<(), rusqlite::Error> {
        conn.execute_batch(
            "ALTER TABLE subagent_operation
                 RENAME TO subagent_operation_pre_delivery_settlement;",
        )?;
        conn.execute_batch(CREATE_SUBAGENT_OPERATION)?;
        conn.execute_batch(
            "INSERT INTO subagent_operation
                 (operation_id, family_operation_id, child_session_id, parent_session_id,
                  agent, model_provider, model_id, model_variant, description, mode,
                  tool_call_id, effective_graph_id, status, generation, run_generation,
                  output, artifact_id, artifact_length, artifact_digest, artifact_disposition,
                  error, reason, evidence, delivery, delivery_settlement, claim_id,
                  claim_generation, claim_route, target_parent, target_input, time_delivered,
                  time_acknowledged, time_cleaned, time_created, time_updated)
                 SELECT operation_id, family_operation_id, child_session_id, parent_session_id,
                        agent, model_provider, model_id, model_variant, description, mode,
                        tool_call_id, effective_graph_id, status, generation, run_generation,
                        output, artifact_id, artifact_length, artifact_digest,
                        artifact_disposition, error, reason, evidence, delivery,
                        CASE
                          WHEN delivery = 'delivered' AND status = 'completed' THEN 'completed'
                          WHEN delivery = 'delivered' AND status IN ('failed', 'cancelled')
                            THEN 'failed'
                          ELSE NULL
                        END,
                        claim_id, claim_generation, claim_route, target_parent, target_input,
                        time_delivered, time_acknowledged, time_cleaned, time_created, time_updated
                 FROM subagent_operation_pre_delivery_settlement;
                 DROP TABLE subagent_operation_pre_delivery_settlement;",
        )?;
        Ok(())
    })();
    match migrated {
        Ok(()) => conn.execute_batch("COMMIT")?,
        Err(error) => {
            let _rollback_result = conn.execute_batch("ROLLBACK");
            return Err(SubagentError::Sqlite(error));
        }
    }
    Ok(())
}

/// Admit one subagent operation against a BORROWED store.
pub fn open_on(
    store: &EventStore,
    admission: &SubagentAdmission,
    created_ms: i64,
) -> Result<(), SubagentError> {
    let admission_conn = store.connection();
    open_within(admission_conn, admission, created_ms)
}

fn open_within(
    admission_conn: &rusqlite::Connection,
    admission: &SubagentAdmission,
    created_ms: i64,
) -> Result<(), SubagentError> {
    let (mp, mi, mv) = match &admission.model {
        Some(model) => (
            Some(model.provider().as_str().to_owned()),
            Some(model.model().as_str().to_owned()),
            model.variant().as_ref().map(|v| v.as_str().to_owned()),
        ),
        None => (None, None, None),
    };
    admission_conn.execute(
        "INSERT INTO subagent_operation
             (operation_id, family_operation_id, child_session_id, parent_session_id, agent,
              model_provider, model_id, model_variant, description, mode,
              tool_call_id, effective_graph_id, status, delivery,
              time_created, time_updated)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                     'admitted', 'unclaimed', ?13, ?13)",
        rusqlite::params![
            admission.subagent.as_str(),
            admission.operation.as_str(),
            admission.child.as_str(),
            admission.parent.as_str(),
            admission.agent.as_str(),
            mp,
            mi,
            mv,
            admission.description,
            admission.mode.as_str(),
            admission.tool_call.as_ref().map(|t| t.as_str().to_owned()),
            admission.effective_graph.as_str(),
            created_ms,
        ],
    )?;
    Ok(())
}

/// Start an admitted operation against a BORROWED store.
pub fn start_on(
    store: &mut EventStore,
    operation: &SubagentOperationId,
    generation: RuntimeGeneration,
    updated_ms: i64,
) -> Result<CasOutcome, SubagentError> {
    let generation = generation_to_i64(generation)?;
    cas_status_on(
        store,
        operation,
        START_OPERATION_SQL,
        rusqlite::params![operation.as_str(), generation, updated_ms],
        &["admitted"],
    )
}

/// Settle a running operation against a BORROWED store.
///
/// The delivery state stays as it was until a separate delivery transition.
pub fn settle_on(
    store: &mut EventStore,
    operation: &SubagentOperationId,
    terminal: &SubagentTerminal,
    updated_ms: i64,
) -> Result<CasOutcome, SubagentError> {
    settle_from_on(store, operation, terminal, updated_ms, &["running"])
}

/// Terminalize an unclaimed admission without giving it a runtime owner.
/// A prompt that has already claimed the operation keeps custody.
pub fn settle_admitted_on(
    store: &mut EventStore,
    operation: &SubagentOperationId,
    terminal: &SubagentTerminal,
    updated_ms: i64,
) -> Result<CasOutcome, SubagentError> {
    settle_from_on(store, operation, terminal, updated_ms, &["admitted"])
}

/// Settle a failed submission that may have claimed its admission before
/// it could hand execution to the prompt driver.
pub fn settle_failed_submission_on(
    store: &mut EventStore,
    operation: &SubagentOperationId,
    terminal: &SubagentTerminal,
    updated_ms: i64,
) -> Result<CasOutcome, SubagentError> {
    settle_from_on(
        store,
        operation,
        terminal,
        updated_ms,
        &["admitted", "running"],
    )
}

fn settle_from_on(
    store: &mut EventStore,
    operation: &SubagentOperationId,
    terminal: &SubagentTerminal,
    updated_ms: i64,
    from_states: &[&str],
) -> Result<CasOutcome, SubagentError> {
    let status = terminal.status_str();
    let terminal = TerminalColumns::from_terminal(terminal)?;
    cas_status_on(
        store,
        operation,
        "UPDATE subagent_operation
             SET status = ?2, output = ?3, error = ?4, reason = ?5,
                 artifact_id = ?6, artifact_length = ?7, artifact_digest = ?8,
                 artifact_disposition = ?9, generation = NULL, time_updated = ?10,
                 run_generation = CASE WHEN status = 'admitted' THEN ?11
                                       ELSE run_generation END
             WHERE operation_id = ?1 AND status IN ('admitted', 'running')",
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
            updated_ms,
            generation_to_i64(NEVER_STARTED_GENERATION)?
        ],
        from_states,
    )
}

/// Settle admitted operations and operations left running by a dead runtime.
///
/// An admitted operation never started, so it settles under
/// [`NEVER_STARTED_GENERATION`]; terminals stranded without one get it too.
pub fn settle_dead_generation_on(
    store: &mut EventStore,
    current: RuntimeGeneration,
    updated_ms: i64,
) -> Result<Vec<SubagentOperationId>, SubagentError> {
    let current_gen = generation_to_i64(current)?;
    let never_started = generation_to_i64(NEVER_STARTED_GENERATION)?;
    let pending: bool = store.connection().query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM subagent_operation
                 WHERE ({DEAD_GENERATION}) OR ({STRANDED_NEVER_STARTED}))"
        ),
        [current_gen],
        |row| row.get(0),
    )?;
    if !pending {
        return Ok(Vec::new());
    }
    // Re-read and fully decode under the write transaction before changing rows.
    let tx = store.governed_transaction()?;
    let raw: Vec<String> = tx
        .prepare(&format!(
            "SELECT operation_id FROM subagent_operation
                     WHERE {DEAD_GENERATION} ORDER BY time_created"
        ))?
        .query_map([current_gen], |r| r.get::<_, String>(0))?
        .collect::<Result<_, _>>()?;
    let mut decoded = Vec::with_capacity(raw.len());
    for id in raw {
        let parsed =
            SubagentOperationId::new(id.clone()).ok_or(SubagentError::CorruptOperationId {
                raw: id,
                reason: "empty operation id".into(),
            })?;
        decode_row(&tx, &parsed)?;
        decoded.push(parsed);
    }
    tx.execute(
        &format!(
            "UPDATE subagent_operation SET run_generation = ?1 WHERE {STRANDED_NEVER_STARTED}"
        ),
        [never_started],
    )?;
    tx.execute(
        &format!(
            "UPDATE subagent_operation
                 SET status = 'cancelled', reason = 'process-loss', generation = NULL,
                     run_generation = CASE WHEN status = 'admitted' THEN ?3
                                           ELSE run_generation END,
                     time_updated = ?2
                 WHERE {DEAD_GENERATION}"
        ),
        rusqlite::params![current_gen, updated_ms, never_started],
    )?;
    tx.commit()?.discard();
    Ok(decoded)
}

fn cas_status_on(
    store: &mut EventStore,
    operation: &SubagentOperationId,
    sql: &str,
    params: impl rusqlite::Params,
    from_states: &[&str],
) -> Result<CasOutcome, SubagentError> {
    let tx = store.governed_transaction()?;
    // Full strict decode BEFORE any write: a constraint-compatible corrupt
    // identity fails closed with zero writes, never a blind status CAS.
    let outcome = match decode_row(&tx, operation)? {
        None => CasOutcome::NotLive,
        Some(row) if from_states.contains(&status_label(&row.status)) => {
            let n = tx.execute(sql, params)?;
            exactly_one(operation, n)?;
            CasOutcome::Applied
        }
        Some(_) => CasOutcome::AlreadyTerminal,
    };
    tx.commit()?.discard();
    Ok(outcome)
}

/// A fully-decoded delivery state. Every identity is a validated newtype, so a
/// corrupt persisted target cannot be trusted downstream — decode fails closed.
enum DecodedDelivery {
    Unclaimed,
    Claimed {
        id: DeliveryClaimId,
        route: ClaimRoute,
        parent: SessionId,
        input: MessageId,
        generation: RuntimeGeneration,
        delivered: bool,
        #[cfg(test)]
        settlement: Option<DeliverySettlement>,
        acknowledged: bool,
        #[cfg(test)]
        cleaned: bool,
    },
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(super) use tests::{DeliveryStatus, SubagentService};
