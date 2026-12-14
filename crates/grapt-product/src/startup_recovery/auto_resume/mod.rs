//! Bounded, idempotent automatic resume for crash-interrupted turns.
//!
//! Startup recovery records eligible interrupted sessions into `pending_resume`
//! in O(1) per recovered session (never scanning idle sessions). After server
//! readiness, `PromptDriver` runs `prompt_submission::auto_resume::drive` in
//! bounded pages: each eligible session has its attempt counter durably committed before launching a
//! synthetic resume turn with a collision-free deterministic `MessageId`.
//!
//! Non-resumable turns are never auto-resumed:
//! - Sessions with an unresolved or quarantined provider attempt, or an
//!   in-flight provider `ProcessLoss` step failure (Law D1).
//! - Child/subagent sessions, or parent sessions with active/lost subagent
//!   children.
//! - Sessions without a durable human prompt for the interrupted execution
//!   (excluding `seat-startup` and unpromoted queued inputs).
//! - Sessions with an open/suspended permission request, pending form, or
//!   pre-recovery interactive question.
//! - Sessions that reached [`MAX_AUTO_RESUME_ATTEMPTS`] for the same
//!   `turn_origin_seq` (preventing poison-turn crash loops).

mod store;
#[cfg(test)]
mod tests;

use std::collections::HashSet;

use grapt_session::service_state::{self, Action, Change, Kind, Reason, State};
use grapt_store::{EventStore, GovernedTransaction, OsRandomIds, SystemClock};
use grapt_types::{ClockAuthority, DeterministicAuthorities, SessionId};

use self::store::{
    has_active_or_lost_subagent_child, has_ambiguous_process_loss_step,
    has_pending_approval_or_form, has_unresolved_or_quarantined_attempt, interrupted_turn,
    is_child_session, latest_human_input_seq,
};
pub(crate) use self::store::{
    list_runnable_after, load_row, synthetic_input_progress, synthetic_message_id, upsert_row,
    upsert_row_with_input, PendingRow, ResumeRowUpsert, ResumeState, StoredRow, SyntheticProgress,
};

#[derive(Debug, thiserror::Error)]
pub(crate) enum ResumeError {
    #[error("pending_resume schema failed: {0}")]
    ResumeSchema(#[source] rusqlite::Error),
    #[error("inbox schema setup failed: {0}")]
    InboxSchemaSetup(#[source] grapt_session::inbox::InboxError),
    #[error("pending_resume schema transaction refused: {0}")]
    ResumeSchemaTransaction(#[source] rusqlite::Error),
    #[error("pending_resume schema commit failed: {0}")]
    ResumeSchemaCommit(#[source] rusqlite::Error),
    #[error("sqlite_master probe for {table} failed: {source}")]
    TableProbeForTable {
        table: String,
        #[source]
        source: rusqlite::Error,
    },
    #[error("pre-recovery form scan prepare failed: {0}")]
    PreRecoveryFormScanPrepare(#[source] rusqlite::Error),
    #[error("pre-recovery form scan failed: {0}")]
    PreRecoveryFormScan(#[source] rusqlite::Error),
    #[error("pre-recovery form row failed: {0}")]
    PreRecoveryFormRow(#[source] rusqlite::Error),
    #[error("pre-recovery form session id invalid: {0}")]
    PreRecoveryFormSessionId(#[source] grapt_types::IdError),
    #[error("pending_resume read prepare failed: {0}")]
    ResumeReadPrepare(#[source] rusqlite::Error),
    #[error("pending_resume read failed: {0}")]
    ResumeRead(#[source] rusqlite::Error),
    #[error("pending_resume writer fence failed: {0}")]
    ResumeWriterFence(#[source] grapt_store::WriteError),
    #[error("pending_resume upsert failed: {0}")]
    ResumeUpsert(#[source] rusqlite::Error),
    #[error("resume input registration failed: {0}")]
    ResumeInputRegistration(#[source] grapt_session::inbox::InboxError),
    #[error("resume input retirement failed: {0}")]
    ResumeInputRetirement(#[source] grapt_session::inbox::InboxError),
    #[error("human input ownership check failed: {0}")]
    HumanInputOwnershipCheck(#[source] rusqlite::Error),
    #[error("pending_resume writer election failed: {0}")]
    ResumeWriterElection(#[source] grapt_store::WriteError),
    #[error("pending_resume writer token failed: {0}")]
    ResumeWriterToken(#[source] grapt_store::WriteError),
    #[error("pending_resume transaction refused: {0}")]
    ResumeTransaction(#[source] rusqlite::Error),
    #[error("pending_resume commit failed: {0}")]
    ResumeCommit(#[source] rusqlite::Error),
    #[error("pending_resume list prepare failed: {0}")]
    ResumeListPrepare(#[source] rusqlite::Error),
    #[error("pending_resume list failed: {0}")]
    ResumeList(#[source] rusqlite::Error),
    #[error("pending_resume list row failed: {0}")]
    ResumeListRow(#[source] rusqlite::Error),
    #[error("pending_resume session id invalid: {0}")]
    ResumeSessionId(#[source] grapt_types::IdError),
    #[error("admitted input lookup failed: {0}")]
    AdmittedInputLookup(#[source] rusqlite::Error),
    #[error("execution start lookup failed: {0}")]
    ExecutionStartLookup(#[source] rusqlite::Error),
    #[error("previous execution terminal lookup failed: {0}")]
    PreviousExecutionTerminalLookup(#[source] rusqlite::Error),
    #[error("promoted input lookup failed: {0}")]
    PromotedInputLookup(#[source] rusqlite::Error),
    #[error("resume input lineage lookup failed: {0}")]
    ResumeInputLineageLookup(#[source] grapt_session::inbox::InboxError),
    #[error("human input lookup failed: {0}")]
    HumanInputLookup(#[source] rusqlite::Error),
    #[error("child session lookup failed: {0}")]
    ChildSessionLookup(#[source] rusqlite::Error),
    #[error("{table} lookup failed: {source}")]
    TableLookup {
        table: String,
        #[source]
        source: rusqlite::Error,
    },
    #[error("process-loss step lookup failed: {0}")]
    ProcessLossStepLookup(#[source] rusqlite::Error),
    #[error("step boundary lookup failed: {0}")]
    StepBoundaryLookup(#[source] rusqlite::Error),
    #[error("step terminal usage lookup failed: {0}")]
    StepTerminalUsageLookup(#[source] rusqlite::Error),
    #[error("permission_request lookup failed: {0}")]
    PermissionRequestLookup(#[source] rusqlite::Error),
    #[error("form_request lookup failed: {0}")]
    FormRequestLookup(#[source] rusqlite::Error),
    #[error("subagent_operation lookup failed: {0}")]
    SubagentOperationLookup(#[source] rusqlite::Error),
    #[error("synthetic promotion lookup failed: {0}")]
    SyntheticPromotionLookup(#[source] rusqlite::Error),
    #[error("next promotion lookup failed: {0}")]
    NextPromotionLookup(#[source] rusqlite::Error),
    #[error("synthetic execution start lookup failed: {0}")]
    SyntheticExecutionStartLookup(#[source] rusqlite::Error),
    #[error("auto-resume message id invalid: {0}")]
    AutoResumeMessageId(#[source] grapt_types::IdError),
    #[error("pending_resume turn_origin_seq negative")]
    OriginNegative(#[source] std::num::TryFromIntError),
    #[error("pending_resume attempts negative")]
    AttemptsInvalid(#[source] std::num::TryFromIntError),
    #[error("turn_origin_seq overflows SQLite INTEGER")]
    OriginOverflow(#[source] std::num::TryFromIntError),
    #[error("execution start seq negative")]
    ExecutionStartNegative(#[source] std::num::TryFromIntError),
    #[error("turn origin seq negative")]
    PromotedOriginNegative(#[source] std::num::TryFromIntError),
    #[error("human input seq negative")]
    HumanInputNegative(#[source] std::num::TryFromIntError),
    #[error("since_seq overflow")]
    SinceOverflow(#[source] std::num::TryFromIntError),
    #[error("pending_resume state invalid: {0}")]
    StateInvalid(String),
    #[error("{0}")]
    Limit(#[from] std::num::TryFromIntError),
    #[error("{0}")]
    ServiceState(#[from] grapt_session::service_state::ServiceStateError),
    #[error("cap status writer election failed: {0}")]
    CapStatusElection(#[source] grapt_store::WriteError),
}

/// Maximum automatic resume attempts for a single user turn (`turn_origin_seq`).
pub(crate) const MAX_AUTO_RESUME_ATTEMPTS: u32 = 2;
/// Sessions loaded per page during post-readiness automatic resume.
pub(crate) const AUTO_RESUME_PAGE_SIZE: usize = 32;

pub(crate) fn ensure_schema_within(tx: &GovernedTransaction<'_>) -> Result<(), ResumeError> {
    store::ensure_schema_within(tx)
}

pub(super) fn ensure_schema_if_missing(store: &mut EventStore) -> Result<(), ResumeError> {
    store::ensure_schema_if_missing(store)
}

/// Durably fence sessions that have pending forms or interactive questions
/// BEFORE `ask::recover` cancels them so even a second crash between
/// form cancellation and status recovery cannot erase the blocker. Performs
/// zero writes when no pending session forms exist.
pub(super) fn fence_pre_recovery_form_sessions(
    store: &mut EventStore,
    clock: &SystemClock,
) -> Result<HashSet<SessionId>, ResumeError> {
    let sessions = store::collect_pre_recovery_form_sessions(store.connection())?;
    if sessions.is_empty() {
        return Ok(sessions);
    }
    let now_ms = clock.now().as_millis();
    for session in &sessions {
        let snapshot = service_state::read(store.connection(), session)?;
        let Some(execution) = snapshot.execution else {
            continue;
        };
        let existing = load_row(store.connection(), session)?;
        let turn_origin_seq = interrupted_turn(store.connection(), session, &execution)?
            .map(|turn| turn.origin_seq)
            .or_else(|| existing.as_ref().map(|row| row.turn_origin_seq))
            .unwrap_or(0);
        let attempts = existing
            .as_ref()
            .filter(|row| row.turn_origin_seq == turn_origin_seq)
            .map_or(0, |row| row.attempts);
        upsert_row(
            store,
            ResumeRowUpsert {
                session,
                turn_origin_seq,
                interrupted_execution_id: execution.as_str(),
                attempts,
                state: ResumeState::Stopped,
                reason: Some("pending_approval_or_form"),
                updated_at: now_ms,
            },
        )?;
    }
    Ok(sessions)
}

/// Evaluate whether an interrupted session (holding its writer, right before
/// `service_state::recover` records `Disconnected`) should be queued for
/// automatic resume after readiness.
pub(super) fn enqueue_if_eligible(
    store: &mut EventStore,
    session: &SessionId,
    pre_recovery_forms: &HashSet<SessionId>,
    clock: &SystemClock,
    ids: &OsRandomIds,
) -> Result<(), ResumeError> {
    let snapshot = service_state::read(store.connection(), session)?;
    if !snapshot.state.active() {
        return Ok(());
    }
    let Some(execution) = snapshot.execution else {
        return Ok(());
    };
    if is_child_session(store.connection(), session)? {
        return Ok(());
    }
    let Some(turn) = interrupted_turn(store.connection(), session, &execution)? else {
        return Ok(());
    };
    let turn_origin_seq = turn.origin_seq;
    let now_ms = clock.now().as_millis();
    let existing = load_row(store.connection(), session)?;
    if existing.as_ref().is_some_and(|row| {
        row.state == ResumeState::Stopped
            && row.reason.as_deref() == Some("pending_approval_or_form")
            && row.interrupted_execution_id == execution.as_str()
    }) {
        grapt_extensions::server_log::info(format_args!(
            "session {session}: automatic resume skipped reason=pending-approval-or-form-fenced"
        ));
        return Ok(());
    }
    let attempts = existing
        .as_ref()
        .filter(|row| row.turn_origin_seq == turn_origin_seq)
        .map_or(0, |row| row.attempts);

    if let Some(reason) = ineligible_reason(
        store.connection(),
        session,
        turn.execution_start_seq,
        pre_recovery_forms,
    )? {
        upsert_row(
            store,
            ResumeRowUpsert {
                session,
                turn_origin_seq,
                interrupted_execution_id: execution.as_str(),
                attempts,
                state: ResumeState::Stopped,
                reason: Some(reason),
                updated_at: now_ms,
            },
        )?;
        grapt_extensions::server_log::info(format_args!(
            "session {session}: automatic resume skipped reason={reason}"
        ));
        return Ok(());
    }

    if attempts >= MAX_AUTO_RESUME_ATTEMPTS {
        upsert_row(
            store,
            ResumeRowUpsert {
                session,
                turn_origin_seq,
                interrupted_execution_id: execution.as_str(),
                attempts,
                state: ResumeState::Stopped,
                reason: Some("max_auto_resume_attempts_exceeded"),
                updated_at: now_ms,
            },
        )?;
        if let Err(error) = record_cap_status(store, clock, ids, session) {
            grapt_extensions::server_log::warn(format_args!(
                "session {session}: failed to record automatic resume cap status: {error}"
            ));
            return Err(error);
        }
        grapt_extensions::server_log::warn(format_args!(
            "session {session}: automatic resume stopped after {attempts} attempts (cap={MAX_AUTO_RESUME_ATTEMPTS})"
        ));
        return Ok(());
    }

    upsert_row(
        store,
        ResumeRowUpsert {
            session,
            turn_origin_seq,
            interrupted_execution_id: execution.as_str(),
            attempts,
            state: ResumeState::Pending,
            reason: None,
            updated_at: now_ms,
        },
    )?;
    grapt_extensions::server_log::info(format_args!(
        "session {session}: queued interrupted turn for automatic resume origin_seq={turn_origin_seq} attempts={attempts}/{MAX_AUTO_RESUME_ATTEMPTS}"
    ));
    Ok(())
}

fn ineligible_reason(
    conn: &rusqlite::Connection,
    session: &SessionId,
    execution_start_seq: u64,
    pre_recovery_forms: &HashSet<SessionId>,
) -> Result<Option<&'static str>, ResumeError> {
    if has_unresolved_or_quarantined_attempt(conn, session)? {
        return Ok(Some("unresolved_or_quarantined_attempt"));
    }
    if has_ambiguous_process_loss_step(conn, session, execution_start_seq)? {
        return Ok(Some("ambiguous_provider_attempt"));
    }
    if pre_recovery_forms.contains(session) || has_pending_approval_or_form(conn, session)? {
        return Ok(Some("pending_approval_or_form"));
    }
    if has_active_or_lost_subagent_child(conn, session)? {
        return Ok(Some("pending_subagent_child"));
    }
    Ok(None)
}

/// Atomic pre-admission guard run in the same writer job as `admit_synthetic`,
/// right before it, preventing a race with a concurrent user prompt or
/// newly-active execution.
pub(crate) fn verify_before_admission(
    conn: &rusqlite::Connection,
    session: &SessionId,
    turn_origin_seq: u64,
) -> Result<Option<&'static str>, ResumeError> {
    let status = service_state::read(conn, session)?;
    if status.state.active() {
        return Ok(Some("superseded_by_active_execution"));
    }
    if let Some(latest) = latest_human_input_seq(conn, session)? {
        if latest > turn_origin_seq {
            return Ok(Some("superseded_by_newer_prompt"));
        }
    }
    if has_pending_approval_or_form(conn, session)? {
        return Ok(Some("pending_approval_or_form"));
    }
    if has_active_or_lost_subagent_child(conn, session)? {
        return Ok(Some("pending_subagent_child"));
    }
    Ok(None)
}

/// Atomically settle an open automatic-resume claim and its active synthetic
/// resume binding inside the execution terminal's governed transaction.
///
/// Custody-tied: only settles when the completing execution's owned `input`
/// matches the active resume attempt (or a newer human input that superseded
/// `turn_origin_seq`), never for an unrelated or unowned wake.
pub(crate) fn settle_for_execution_within(
    tx: &GovernedTransaction<'_>,
    writer: grapt_store::FencedWriter,
    session: &SessionId,
    input: Option<&grapt_types::MessageId>,
    outcome: grapt_session::execution::Outcome,
    now_ms: i64,
) -> Result<usize, ResumeError> {
    let Some(input) = input else {
        return Ok(0);
    };
    if !store::table_exists(tx, "pending_resume")? {
        return Ok(0);
    }
    let Some(current) = load_row(tx, session)? else {
        return Ok(0);
    };
    if !matches!(current.state, ResumeState::Pending | ResumeState::Running) {
        return Ok(0);
    }
    let expected_resume_id =
        synthetic_message_id(session, current.turn_origin_seq, current.attempts)?;
    let matches_resume = *input == expected_resume_id;
    let superseded_by_newer_human = !matches_resume
        && store::is_newer_human_input_within(tx, session, input, current.turn_origin_seq)?;
    if !matches_resume && !superseded_by_newer_human {
        return Ok(0);
    }
    let (next_state, reason) = if superseded_by_newer_human {
        (ResumeState::Completed, "superseded_by_completed_execution")
    } else {
        match outcome {
            grapt_session::execution::Outcome::Succeeded => {
                (ResumeState::Completed, "execution_succeeded")
            }
            grapt_session::execution::Outcome::Failed => (ResumeState::Stopped, "execution_failed"),
            grapt_session::execution::Outcome::Interrupted => {
                (ResumeState::Stopped, "execution_interrupted")
            }
        }
    };
    store::upsert_row_within(
        tx,
        writer,
        ResumeRowUpsert {
            session,
            turn_origin_seq: current.turn_origin_seq,
            interrupted_execution_id: &current.interrupted_execution_id,
            attempts: current.attempts,
            state: next_state,
            reason: Some(reason),
            updated_at: now_ms,
        },
        None,
    )
}

/// Record a durable `Disconnected` status notice explaining that automatic
/// resume stopped due to the retry cap.
pub(crate) fn record_cap_status(
    store: &mut EventStore,
    clock: &SystemClock,
    ids: &OsRandomIds,
    session: &SessionId,
) -> Result<(), ResumeError> {
    let message = format!(
        "Automatic resume stopped after reaching the retry limit ({MAX_AUTO_RESUME_ATTEMPTS}); work so far is kept. Send a follow-up prompt to continue."
    );
    record_stop_status(store, clock, ids, session, &message)
}

/// Record why automatic resume stopped as the session's status, with the
/// follow-up that continues the turn.
pub(crate) fn record_stop_status(
    store: &mut EventStore,
    clock: &SystemClock,
    ids: &OsRandomIds,
    session: &SessionId,
    message: &str,
) -> Result<(), ResumeError> {
    let snapshot = service_state::read(store.connection(), session)?;
    let Some(execution) = snapshot.execution else {
        return Ok(());
    };
    let aggregate = grapt_store::AggregateId::Session(session.clone());
    let held = store.fencing_token(&aggregate).is_ok();
    if !held {
        store
            .elect_writer(&aggregate)
            .map_err(ResumeError::CapStatusElection)?;
    }
    let authorities = DeterministicAuthorities::new(clock, ids);
    let result = service_state::record(
        store,
        &authorities,
        session,
        &execution,
        State::described(
            Kind::Disconnected,
            Reason::ProcessLoss,
            message,
            Some(Action::FollowUp),
        ),
        // Once recovery has recorded the lost owner, this names why it stays stopped.
        if snapshot.state.active() {
            Change::Recover
        } else {
            Change::Restate
        },
    );
    if !held {
        store.release_held_writer(&aggregate);
    }
    result.map(|_| ()).map_err(ResumeError::from)
}
