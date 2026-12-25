//! Drive the interrupted turns startup recovery queued, and admit each one's
//! synthetic resume prompt once nothing newer has superseded it.
use super::*;
use crate::application::read_projection;
use grapt_api::SealedPrincipal;
use grapt_store::{gateway::GatewayError, EventStore};

use grapt_engine::auto_resume::{
    self as recovery, PendingRow, ResumeError, ResumeState, StoredRow, SyntheticProgress,
    AUTO_RESUME_PAGE_SIZE, MAX_AUTO_RESUME_ATTEMPTS,
};

#[cfg(test)]
#[path = "auto_resume_tests.rs"]
mod tests;

/// What admitting one synthetic resume prompt did.
pub(crate) enum AutoResumeAdmission {
    Submitted,
    Superseded(&'static str),
    /// The admission may have committed; the next claim reads it back.
    Unconfirmed(GatewayError),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum AutoResumeAdmissionError {
    #[error("{0}")]
    Writer(#[from] crate::writer_refusal::WriterRefusal),
    #[error("session agent identity is invalid")]
    AgentIdentity,
    #[error("{0}")]
    ChildClaim(#[source] subagent_lifecycle::ChildControlError),
    #[error("{0}")]
    Reservation(#[from] prompt_mailbox::PromptAdmissionError),
    #[error("{0}")]
    Wake(#[from] grapt_engine::wake_custody::WakeError),
    #[error("{0}")]
    EventId(String),
    #[error("{0}")]
    Recovery(#[from] ResumeError),
    #[error("{0}")]
    Inbox(#[from] grapt_session::inbox::InboxError),
    #[error("{0}")]
    Gateway(#[from] GatewayError),
    #[error("{0}")]
    Schedule(#[source] super::ScheduleAdmittedError),
    #[error("execution owner closed before accepting custody")]
    CustodyClosed(#[source] tokio::sync::oneshot::error::RecvError),
    #[error("{0}")]
    Rejected(String),
}

/// The synthetic input that resumes one interrupted turn.
pub(crate) struct AutoResumeInput {
    pub(crate) session: SessionId,
    pub(crate) input: MessageId,
    pub(crate) turn_origin_seq: u64,
    pub(crate) text: String,
    pub(crate) description: Option<String>,
    pub(crate) metadata: Option<Value>,
}

pub(crate) async fn submit_auto_resume(
    app: &ServerApplication,
    principal: SealedPrincipal,
    resume: AutoResumeInput,
) -> Result<AutoResumeAdmission, AutoResumeAdmissionError> {
    let AutoResumeInput {
        session,
        input,
        turn_origin_seq,
        text,
        description,
        metadata,
    } = resume;
    let record = app.get_record(&session)?;
    let agent = grapt_types::AgentId::new(record.agent.unwrap_or_else(|| "default".to_owned()))
        .ok_or(AutoResumeAdmissionError::AgentIdentity)?;
    app.ensure_session_writer(&session)?;
    subagent_lifecycle::claim_single_prompt(
        &app.control_gateway(),
        &app.clock,
        app.coordination.runtime_generation,
        &session,
    )
    .map_err(AutoResumeAdmissionError::ChildClaim)?;
    let reservation = app.coordination.prompt_mailbox.reserve()?;
    let wake = app
        .coordination
        .wake_slots
        .reserve_for_workspace(&session, Path::new(record.placement.directory()))?;
    let event = app
        .mint_event()
        .map_err(|error| AutoResumeAdmissionError::EventId(error.to_string()))?;
    let created_ms = app.clock.now().as_millis();
    let (owner, admitted_input, hub) = (session.clone(), input.clone(), Arc::clone(&app.hub));
    // The supersession check and the admission share one writer job, so
    // no newer human input can land between them. It runs on this task, so
    // a driver that is aborted and joined leaves no write behind.
    let gateway = app.inbox_gateway();
    let admitted = read_projection::blocking(|| {
        gateway.exclusive_blocking(move |inbox| {
            if let Some(reason) = recovery::verify_before_admission(
                inbox.store().connection(),
                &owner,
                turn_origin_seq,
            )? {
                return Ok(Err(reason));
            }
            let admission = inbox.admit_synthetic(grapt_session::inbox::SyntheticAdmitRequest {
                event_id: &event,
                session: &owner,
                input: &admitted_input,
                text: &text,
                description: description.as_deref(),
                metadata: metadata.as_ref(),
                delivery: DeliveryMode::Queue,
                resume: true,
                created_ms,
            })?;
            let seq = match &admission {
                AdmitOutcome::Admitted { seq, .. } => {
                    input_events::publish(inbox, &hub, &owner, *seq);
                    *seq
                }
                AdmitOutcome::Reconciled { .. } => {
                    inbox.admission_coordinates_in(&owner, &admitted_input)?.seq
                }
            };
            Ok::<_, AutoResumeAdmissionError>(Ok((admission, seq)))
        })
    });
    let admitted = match admitted {
        Ok(admitted) => admitted?,
        Err(error) if error.nothing_committed() => return Err(error.into()),
        Err(error) => return Ok(AutoResumeAdmission::Unconfirmed(error)),
    };
    let (admission, seq) = match admitted {
        Ok(admitted) => admitted,
        Err(reason) => return Ok(AutoResumeAdmission::Superseded(reason)),
    };
    if matches!(admission, AdmitOutcome::Admitted { .. }) {
        app.coordination.notify_activity();
    }
    if matches!(
        admission,
        AdmitOutcome::Reconciled {
            wake: grapt_session::inbox::WakeDisposition::Settled
        }
    ) {
        return Ok(AutoResumeAdmission::Superseded("retired_resume_input"));
    }
    if !should_execute(&admission) {
        return Ok(AutoResumeAdmission::Submitted);
    }
    let accepted = schedule_admitted(
        app,
        principal,
        AdmittedExecution::waking(session, input, seq, agent, reservation, wake),
    )
    .map_err(AutoResumeAdmissionError::Schedule)?;
    accepted
        .await
        .map_err(AutoResumeAdmissionError::CustodyClosed)?
        .map_err(|error| AutoResumeAdmissionError::Rejected(error.to_string()))?;
    Ok(AutoResumeAdmission::Submitted)
}

/// Background post-readiness driver: visits runnable `pending_resume` rows in
/// bounded pages, claims or reclaims each row durably before launching, and
/// atomically verifies no newer human input arrived while admitting the
/// deterministic synthetic resume prompt.
pub(crate) async fn drive(application: Arc<ServerApplication>, principal: SealedPrincipal) {
    let mut cursor = String::new();
    loop {
        let after = cursor.clone();
        // Recovery scans the writer: a saturated reader pool must not stall it.
        let page = on_writer(&application, move |inbox| {
            recovery::list_runnable_after(inbox.store().connection(), &after, AUTO_RESUME_PAGE_SIZE)
        });
        let rows = match page {
            Ok(rows) if rows.is_empty() => break,
            Ok(rows) => rows,
            Err(error) => {
                grapt_extensions::server_log::warn(format_args!(
                    "startup automatic resume scan stopped: {error}"
                ));
                break;
            }
        };
        if let Some(last) = rows.last() {
            cursor = last.session.as_str().to_owned();
        }
        for row in rows {
            drive_one(&application, &principal, row).await;
            tokio::task::yield_now().await;
        }
    }
}

fn settle_drive_outcome(
    application: &ServerApplication,
    row: &PendingRow,
    attempt: u32,
    state: ResumeState,
    reason: &str,
) {
    let now_ms = application.clock.now().as_millis();
    let (settled, reason_text) = (row.clone(), reason.to_owned());
    let retired = on_writer(application, move |inbox| {
        recovery::upsert_row(
            inbox.store_mut(),
            recovery::ResumeRowUpsert {
                session: &settled.session,
                turn_origin_seq: settled.turn_origin_seq,
                interrupted_execution_id: &settled.interrupted_execution_id,
                attempts: attempt,
                state,
                reason: Some(&reason_text),
                updated_at: now_ms,
            },
        )
    });
    let retired = match retired {
        Ok(retired) => retired,
        Err(ResumeWriterError::Recovery(error)) => {
            grapt_extensions::server_log::warn(format_args!(
                "session {}: automatic resume outcome was not recorded: {error}",
                row.session
            ));
            return;
        }
        Err(ResumeWriterError::Gateway(error)) => {
            grapt_extensions::server_log::warn(format_args!(
                "session {}: automatic resume outcome is unconfirmed: {error}",
                row.session
            ));
            return;
        }
    };
    if retired > 0 {
        application.hub.invalidate_session_because(
            &row.session,
            &format!(
                "session {}: retired automatic resume input ({reason})",
                row.session
            ),
        );
    }
}

async fn drive_one(
    application: &Arc<ServerApplication>,
    principal: &SealedPrincipal,
    row: PendingRow,
) {
    let (claimant, claimed) = (Arc::clone(application), row.clone());
    // A claim is a durable recovery write: it runs on the writer.
    let claim = on_writer(application, move |inbox| {
        claim_row(&claimant, inbox.store_mut(), &claimed)
    });
    let (attempt, budget, background_timeout) = match claim {
        Ok(ClaimOutcome::Launch {
            attempt,
            budget,
            background_timeout,
        }) => (attempt, budget, background_timeout),
        Ok(ClaimOutcome::Skip) => return,
        Err(error) => {
            grapt_extensions::server_log::warn(format_args!(
                "session {}: automatic resume claim failed: {error}",
                row.session
            ));
            return;
        }
    };
    let message_id =
        match recovery::synthetic_message_id(&row.session, row.turn_origin_seq, attempt) {
            Ok(id) => id,
            Err(error) => {
                grapt_extensions::server_log::warn(format_args!(
                    "session {}: automatic resume message id failed: {error}",
                    row.session
                ));
                return;
            }
        };
    let text = format!(
        "The server restarted while your previous turn was in progress (interrupted execution {}; resume attempt {attempt} of {MAX_AUTO_RESUME_ATTEMPTS}). Any tool runs lost during the restart have been settled in history. Inspect the session state and continue the user's task without repeating completed side effects.",
        row.interrupted_execution_id
    );
    let mut metadata = json!({
        "kind": "auto_resume",
        "turnOriginSeq": row.turn_origin_seq,
        "interruptedExecutionID": row.interrupted_execution_id,
        "attempt": attempt,
        "maxAttempts": MAX_AUTO_RESUME_ATTEMPTS,
    });
    if let Some(budget) = budget {
        metadata["maxBudgetUsd"] = json!(budget.amount().amount());
    }
    if let Some(limit) = background_timeout {
        metadata["backgroundTimeoutMs"] = json!(limit.as_ms());
    }
    let outcome = submit_auto_resume(
        application,
        principal.clone(),
        AutoResumeInput {
            session: row.session.clone(),
            input: message_id,
            turn_origin_seq: row.turn_origin_seq,
            text,
            description: Some("Automatic resume after server restart".to_owned()),
            metadata: Some(metadata),
        },
    )
    .await;
    match outcome {
        Ok(AutoResumeAdmission::Submitted) => {
            grapt_extensions::server_log::info(format_args!(
                "session {}: automatic resume started origin_seq={} attempt={attempt}/{MAX_AUTO_RESUME_ATTEMPTS}",
                row.session, row.turn_origin_seq
            ));
        }
        Ok(AutoResumeAdmission::Superseded(reason)) => {
            settle_drive_outcome(application, &row, attempt, ResumeState::Completed, reason);
            grapt_extensions::server_log::info(format_args!(
                "session {}: automatic resume superseded before admission reason={reason}",
                row.session
            ));
        }
        Ok(AutoResumeAdmission::Unconfirmed(error)) => {
            // Left running: the next claim reads back whether it was admitted.
            grapt_extensions::server_log::warn(format_args!(
                "session {}: automatic resume admission is unconfirmed: {error}",
                row.session
            ));
        }
        Err(error) => {
            settle_drive_outcome(
                application,
                &row,
                attempt,
                ResumeState::Stopped,
                "resume_submission_failed",
            );
            grapt_extensions::server_log::warn(format_args!(
                "session {}: automatic resume submission failed: {error}",
                row.session
            ));
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum ResumeWriterError<E: std::error::Error> {
    #[error("{0}")]
    Gateway(#[from] GatewayError),
    #[error("{0}")]
    Recovery(#[source] E),
}

/// A recovery writer job run on the driver's own task: aborting and joining
/// the driver cannot leave it running.
fn on_writer<T: Send + 'static, E: std::error::Error + Send + 'static>(
    application: &ServerApplication,
    work: impl FnOnce(&mut grapt_session::inbox::LentInbox<'_>) -> Result<T, E> + Send + 'static,
) -> Result<T, ResumeWriterError<E>> {
    let gateway = application.inbox_gateway();
    read_projection::blocking(|| gateway.exclusive_blocking(work))?
        .map_err(ResumeWriterError::Recovery)
}

#[derive(Clone, Copy)]
struct CarriedLimits {
    budget: Option<grapt_types::UsdLimit>,
    background_timeout: Option<grapt_types::BackgroundTimeout>,
}

enum ClaimOutcome {
    /// Launch resume `attempt`, under the USD and background limits the turn has left.
    Launch {
        attempt: u32,
        budget: Option<grapt_types::UsdLimit>,
        background_timeout: Option<grapt_types::BackgroundTimeout>,
    },
    Skip,
}

fn claim_next_attempt(
    application: &ServerApplication,
    store: &mut EventStore,
    (session, current): (&SessionId, &StoredRow),
    now_ms: i64,
    limits: CarriedLimits,
) -> Result<ClaimOutcome, ResumeError> {
    if current.attempts >= MAX_AUTO_RESUME_ATTEMPTS {
        recovery::upsert_row(
            store,
            recovery::ResumeRowUpsert {
                session,
                turn_origin_seq: current.turn_origin_seq,
                interrupted_execution_id: &current.interrupted_execution_id,
                attempts: current.attempts,
                state: ResumeState::Stopped,
                reason: Some("max_auto_resume_attempts_exceeded"),
                updated_at: now_ms,
            },
        )?;
        recovery::record_cap_status(store, &application.clock, &application.ids, session)?;
        return Ok(ClaimOutcome::Skip);
    }
    let next_attempt = current.attempts.saturating_add(1);
    let msg_id = recovery::synthetic_message_id(session, current.turn_origin_seq, next_attempt)?;
    recovery::upsert_row_with_input(
        store,
        recovery::ResumeRowUpsert {
            session,
            turn_origin_seq: current.turn_origin_seq,
            interrupted_execution_id: &current.interrupted_execution_id,
            attempts: next_attempt,
            state: ResumeState::Running,
            reason: None,
            updated_at: now_ms,
        },
        Some(&msg_id),
    )?;
    Ok(ClaimOutcome::Launch {
        attempt: next_attempt,
        budget: limits.budget,
        background_timeout: limits.background_timeout,
    })
}

/// The limits an automatic resume carries, or `None` once the row was stopped
/// because the turn's spend is used up or cannot be read back.
fn carried_limits(
    application: &ServerApplication,
    store: &mut EventStore,
    (session, current): (&SessionId, &StoredRow),
    now_ms: i64,
) -> Result<Option<CarriedLimits>, ResumeError> {
    let carried =
        super::resume_budget::carried(application, store, session, current.turn_origin_seq)
            .and_then(|budget| {
                let background_timeout = super::resume_budget::origin_background_timeout(
                    store,
                    session,
                    current.turn_origin_seq,
                )?;
                Ok(CarriedLimits {
                    budget,
                    background_timeout,
                })
            });
    let refusal = match carried {
        Ok(limits) => return Ok(Some(limits)),
        Err(refusal) => refusal,
    };
    recovery::upsert_row(
        store,
        recovery::ResumeRowUpsert {
            session,
            turn_origin_seq: current.turn_origin_seq,
            interrupted_execution_id: &current.interrupted_execution_id,
            attempts: current.attempts,
            state: ResumeState::Stopped,
            reason: Some(refusal.reason()),
            updated_at: now_ms,
        },
    )?;
    grapt_extensions::server_log::warn(format_args!(
        "session {session}: automatic resume stopped reason={} cause={refusal:?}",
        refusal.reason()
    ));
    let notice = refusal.notice();
    let (clock, ids) = (&application.clock, &application.ids);
    recovery::record_stop_status(store, clock, ids, session, &notice)?;
    Ok(None)
}

fn claim_row(
    application: &ServerApplication,
    store: &mut EventStore,
    row: &PendingRow,
) -> Result<ClaimOutcome, ResumeError> {
    let now_ms = application.clock.now().as_millis();
    let Some(current) = recovery::load_row(store.connection(), &row.session)? else {
        return Ok(ClaimOutcome::Skip);
    };
    if current.turn_origin_seq != row.turn_origin_seq {
        return Ok(ClaimOutcome::Skip);
    }
    if let Some(reason) = recovery::verify_before_admission(
        store.connection(),
        &row.session,
        current.turn_origin_seq,
    )? {
        let next_state = if reason.starts_with("superseded") {
            ResumeState::Completed
        } else {
            ResumeState::Stopped
        };
        let retired = recovery::upsert_row(
            store,
            recovery::ResumeRowUpsert {
                session: &row.session,
                turn_origin_seq: current.turn_origin_seq,
                interrupted_execution_id: &current.interrupted_execution_id,
                attempts: current.attempts,
                state: next_state,
                reason: Some(reason),
                updated_at: now_ms,
            },
        )?;
        if retired > 0 {
            application.hub.invalidate_session_because(
                &row.session,
                &format!(
                    "session {}: retired stale automatic resume input",
                    row.session
                ),
            );
        }
        return Ok(ClaimOutcome::Skip);
    }
    if matches!(current.state, ResumeState::Completed | ResumeState::Stopped) {
        return Ok(ClaimOutcome::Skip);
    }
    let Some(limits) = carried_limits(application, store, (&row.session, &current), now_ms)? else {
        return Ok(ClaimOutcome::Skip);
    };
    match current.state {
        ResumeState::Pending => {
            claim_next_attempt(application, store, (&row.session, &current), now_ms, limits)
        }
        ResumeState::Running => {
            let msg_id = recovery::synthetic_message_id(
                &row.session,
                current.turn_origin_seq,
                current.attempts,
            )?;
            match recovery::synthetic_input_progress(store.connection(), &row.session, &msg_id)? {
                SyntheticProgress::Started => {
                    recovery::upsert_row(
                        store,
                        recovery::ResumeRowUpsert {
                            session: &row.session,
                            turn_origin_seq: current.turn_origin_seq,
                            interrupted_execution_id: &current.interrupted_execution_id,
                            attempts: current.attempts,
                            state: ResumeState::Completed,
                            reason: Some("already_started"),
                            updated_at: now_ms,
                        },
                    )?;
                    Ok(ClaimOutcome::Skip)
                }
                SyntheticProgress::NotPromoted => {
                    recovery::upsert_row_with_input(
                        store,
                        recovery::ResumeRowUpsert {
                            session: &row.session,
                            turn_origin_seq: current.turn_origin_seq,
                            interrupted_execution_id: &current.interrupted_execution_id,
                            attempts: current.attempts,
                            state: ResumeState::Running,
                            reason: None,
                            updated_at: now_ms,
                        },
                        Some(&msg_id),
                    )?;
                    Ok(ClaimOutcome::Launch {
                        attempt: current.attempts,
                        budget: limits.budget,
                        background_timeout: limits.background_timeout,
                    })
                }
                SyntheticProgress::PromotedNotStarted => {
                    claim_next_attempt(application, store, (&row.session, &current), now_ms, limits)
                }
            }
        }
        ResumeState::Completed | ResumeState::Stopped => Ok(ClaimOutcome::Skip),
    }
}
