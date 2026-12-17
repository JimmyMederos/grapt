//! What a restart settles before the server admits any work.
//!
//! The inbox and executor do not exist yet, so nothing can be running. The
//! attempt receipts, forms and statuses process loss left open are settled
//! here, and so are the nested tool runs that died with the process, for every
//! Session the crash interrupted: one recorded as running or waiting, or one
//! with an open attempt receipt. Each lost run gains exactly the unknown-effect
//! terminal `/reconcile` would record. A run left open on a Session that was
//! already idle is not process loss this pass can prove, so it keeps
//! `/reconcile`, and startup never scans every Session's history.
//!
//! An open receipt or an active status is the only durable mark that a crash
//! interrupted its Session, so a Session's lost runs are settled before either
//! mark is cleared. If they cannot be, the marks stay and the next start finds
//! the Session again. Sessions are visited page by page as each pass reads
//! them, so nothing here grows with the number of interrupted Sessions.
//!
//! Every step reports what it skipped as a warning and lets startup continue.
//! A Session's settlement commits on its own; nothing after it can undo or
//! misreport it.
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;

use grapt_runtime::{recover_process_loss_attempts, Clock, EventIds};
use grapt_store::{AttemptRecordCeiling, OsRandomIds, SystemClock};
use grapt_types::SessionId;

use grapt_extensions::mcp::elicitation;

use grapt_engine::auto_resume;

#[derive(Debug, thiserror::Error)]
pub(super) enum StartupRecoveryError {
    #[error("{0}")]
    Resume(#[from] auto_resume::ResumeError),
    #[error("{0}")]
    Attempts(#[from] grapt_runtime::ProcessLossRecoveryError),
    #[error("{0}")]
    Questions(#[from] crate::tools::ask::QuestionError),
    #[error("{0}")]
    Forms(#[from] elicitation::RecoveryError),
    #[error("{0}")]
    Permissions(#[from] grapt_permission::PermissionHttpError),
}

#[derive(Debug, thiserror::Error)]
enum LostToolRunsError {
    #[error("its lost tool runs could not be read: {0}")]
    Unreadable(#[source] crate::continuation::OrphanScan),
    #[error("its lost tool runs could not be recorded: {0}")]
    Reconcile(#[from] grapt_runtime::NestedReconcileError),
}

/// Cancel the permission requests a previous service process left open; see
/// [`grapt_permission::PermissionHttpState::cancel_abandoned`]. Returns a line
/// per request it had to skip.
fn recover_permissions(
    store: &mut grapt_store::EventStore,
    ids: &dyn grapt_types::IdAuthority,
    clock: &dyn grapt_types::ClockAuthority,
) -> Result<Vec<String>, grapt_permission::PermissionHttpError> {
    let mint = || {
        format!("evt_{}", ids.mint().as_str())
            .parse()
            .map_err(|error: grapt_types::IdError| {
                grapt_permission::PermissionHttpError::Identity(error.to_string())
            })
    };
    let (cancelled, skipped) = grapt_permission::PermissionHttpState::cancel_abandoned(
        store,
        mint,
        clock.now().as_millis(),
    )?;
    if cancelled > 0 {
        grapt_extensions::server_log::info(format_args!(
            "startup: cancelled {cancelled} permission request(s) left open by the previous \
             process; their approvers are gone"
        ));
    }
    Ok(skipped)
}

pub(super) fn recover(
    service_root: &Path,
    store: &mut grapt_store::EventStore,
    ids: &Arc<OsRandomIds>,
    clock: &Arc<SystemClock>,
    receipt_bytes: NonZeroU32,
) -> Result<(), StartupRecoveryError> {
    auto_resume::ensure_schema_if_missing(store)?;
    let runtime_ids = crate::production_backing::RuntimeEventIds(Arc::clone(ids));
    let runtime_clock = crate::production_backing::RuntimeClock(Arc::clone(clock));
    let mut attempt_first = |store: &mut grapt_store::EventStore, session: &SessionId| {
        settle_lost_tool_runs(service_root, store, session, &runtime_ids, &runtime_clock)
    };
    let attempts = recover_process_loss_attempts(
        store,
        clock.as_ref(),
        AttemptRecordCeiling::new(receipt_bytes),
        &mut attempt_first,
    )?;
    for warning in &attempts.warnings {
        grapt_extensions::server_log::warn(format_args!(
            "startup warning reason=attempt-recovery-skipped detail={warning}"
        ));
    }
    if attempts.warnings_omitted > 0 {
        grapt_extensions::server_log::warn(format_args!(
            "startup warning reason=attempt-recovery-skipped detail={} more not listed",
            attempts.warnings_omitted
        ));
    }
    let pre_recovery_forms = auto_resume::fence_pre_recovery_form_sessions(store, clock.as_ref())?;
    let mut forms = crate::tools::ask::recover(store, ids.as_ref(), clock.as_ref())?;
    forms.extend(elicitation::recover(store, ids.as_ref(), clock.as_ref())?);
    for warning in &forms {
        grapt_extensions::server_log::warn(format_args!(
            "startup warning reason=form-recovery-skipped detail={warning}"
        ));
    }
    let mut status_first = |store: &mut grapt_store::EventStore, session: &SessionId| {
        settle_lost_tool_runs(service_root, store, session, &runtime_ids, &runtime_clock)?;
        match auto_resume::enqueue_if_eligible(
            store,
            session,
            &pre_recovery_forms,
            clock.as_ref(),
            ids.as_ref(),
        )? {
            auto_resume::EnqueueOutcome::Ignored => {}
            auto_resume::EnqueueOutcome::SkippedFenced => {
                grapt_extensions::server_log::info(format_args!(
                    "session {session}: automatic resume skipped reason=pending-approval-or-form-fenced"
                ));
            }
            auto_resume::EnqueueOutcome::SkippedIneligible { reason } => {
                grapt_extensions::server_log::info(format_args!(
                    "session {session}: automatic resume skipped reason={reason}"
                ));
            }
            auto_resume::EnqueueOutcome::StoppedAtCap { attempts } => {
                grapt_extensions::server_log::warn(format_args!(
                    "session {session}: automatic resume stopped after {attempts} attempts (cap={})",
                    auto_resume::MAX_AUTO_RESUME_ATTEMPTS
                ));
            }
            auto_resume::EnqueueOutcome::Queued {
                turn_origin_seq,
                attempts,
            } => {
                grapt_extensions::server_log::info(format_args!(
                    "session {session}: queued interrupted turn for automatic resume origin_seq={turn_origin_seq} attempts={attempts}/{}",
                    auto_resume::MAX_AUTO_RESUME_ATTEMPTS
                ));
            }
        }
        Ok(())
    };
    crate::session_status::SessionStatusEmitter::recover(store, clock, ids, &mut status_first);
    // Last, so every pass above saw the open approvals: this start still does
    // not resume past a decision nobody made, and the next is not held by it.
    for warning in recover_permissions(store, ids.as_ref(), clock.as_ref())? {
        grapt_extensions::server_log::warn(format_args!(
            "startup warning reason=permission-recovery-skipped detail={warning}"
        ));
    }
    Ok(())
}

/// Record one interrupted Session's lost tool runs as unknown, in one
/// transaction; the caller holds its writer. An error keeps the Session's
/// crash marks for the next start. A history `/reconcile` refuses too, being
/// corrupt or larger than reconciliation may settle, is reported and does not
/// hold the Session's marks back, since no later start could settle it either.
fn settle_lost_tool_runs(
    service_root: &Path,
    store: &mut grapt_store::EventStore,
    session: &SessionId,
    ids: &dyn EventIds,
    clock: &dyn Clock,
) -> Result<(), LostToolRunsError> {
    let orphans = match crate::continuation::orphaned_nested(store, session) {
        Ok(orphans) => orphans,
        Err(crate::continuation::OrphanScan::Unsettleable(reason)) => {
            grapt_extensions::server_log::warn(format_args!(
                "startup warning reason=lost-tool-runs-unsettleable detail=session {session}: \
                 {reason}; neither restart nor /reconcile can record them"
            ));
            return Ok(());
        }
        Err(error @ crate::continuation::OrphanScan::Unreadable(_)) => {
            return Err(LostToolRunsError::Unreadable(error));
        }
    };
    if orphans.is_empty() {
        return Ok(());
    }
    let artifacts = match crate::production_backing::open_artifacts(service_root) {
        Ok(store) => Some(store),
        Err(error) => {
            grapt_extensions::server_log::warn(format_args!(
                "startup warning reason=lost-tool-runs-artifact-store-unavailable detail=session {session}: {error}"
            ));
            None
        }
    };
    grapt_runtime::reconcile_orphaned_nested_with_artifacts(
        store,
        session,
        &orphans,
        ids,
        clock,
        artifacts.as_ref(),
    )?;
    grapt_extensions::server_log::info(format_args!(
        "session {session}: recorded {} tool runs lost at restart as unknown",
        orphans.len()
    ));
    Ok(())
}
