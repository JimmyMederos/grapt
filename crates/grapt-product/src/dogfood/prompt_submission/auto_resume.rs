//! Drive the interrupted turns startup recovery queued, and admit each one's
//! synthetic resume prompt once nothing newer has superseded it.
use super::*;
use crate::dogfood::read_projection;
use grapt_api::SealedPrincipal;
use grapt_store::{gateway::GatewayError, EventStore};

use crate::startup_recovery::auto_resume::{
    self as recovery, PendingRow, ResumeError, ResumeState, StoredRow, SyntheticProgress,
    AUTO_RESUME_PAGE_SIZE, MAX_AUTO_RESUME_ATTEMPTS,
};

#[cfg(test)]
#[path = "auto_resume_tests.rs"]
mod tests;

/// What admitting one synthetic resume prompt did.
pub(in crate::dogfood) enum AutoResumeAdmission {
    Submitted,
    Superseded(&'static str),
    /// The admission may have committed; the next claim reads it back.
    Unconfirmed(GatewayError),
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum AutoResumeAdmissionError {
    #[error("{0}")]
    Writer(#[from] crate::dogfood::writer_refusal::WriterRefusal),
    #[error("session agent identity is invalid")]
    AgentIdentity,
    #[error("{0}")]
    ChildClaim(#[source] subagent::ChildControlError),
    #[error("{0}")]
    Reservation(#[from] prompt_driver::PromptAdmissionError),
    #[error("{0}")]
    Wake(#[from] crate::dogfood::wake_custody::WakeError),
    #[error("{0}")]
    EventId(String),
    #[error("{0}")]
    Recovery(#[from] ResumeError),
    #[error("{0}")]
    Inbox(#[from] grapt_session::inbox::InboxError),
    #[error("{0}")]
    Gateway(#[from] GatewayError),
    #[error("{0}")]
    Schedule(String),
    #[error("execution owner closed before accepting custody")]
    CustodyClosed(#[source] tokio::sync::oneshot::error::RecvError),
    #[error("{0}")]
    Rejected(String),
}

impl ServerApplication {
    #[allow(
        clippy::too_many_arguments,
        reason = "typed auto-resume admission coordinates"
    )]
    pub(in crate::dogfood) async fn submit_auto_resume(
        &self,
        principal: SealedPrincipal,
        session: SessionId,
        input: MessageId,
        turn_origin_seq: u64,
        text: String,
        description: Option<String>,
        metadata: Option<Value>,
    ) -> Result<AutoResumeAdmission, AutoResumeAdmissionError> {
        let record = self.get_record(&session)?;
        let agent = grapt_types::AgentId::new(record.agent.unwrap_or_else(|| "default".to_owned()))
            .ok_or(AutoResumeAdmissionError::AgentIdentity)?;
        self.ensure_session_writer(&session)?;
        subagent::claim_single_prompt(self, &session)
            .map_err(AutoResumeAdmissionError::ChildClaim)?;
        let reservation = self.prompt_mailbox.reserve()?;
        let wake = self
            .wake_slots
            .reserve_for_workspace(&session, Path::new(record.placement.directory()))?;
        let event = self
            .mint_event()
            .map_err(AutoResumeAdmissionError::EventId)?;
        let created_ms = self.clock.now().as_millis();
        let (owner, admitted_input, hub) = (session.clone(), input.clone(), Arc::clone(&self.hub));
        // The supersession check and the admission share one writer job, so
        // no newer human input can land between them. It runs on this task, so
        // a driver that is aborted and joined leaves no write behind.
        let gateway = self.inbox_gateway();
        let admitted = read_projection::blocking(|| {
            gateway.exclusive_blocking(move |inbox| {
                if let Some(reason) = recovery::verify_before_admission(
                    inbox.store().connection(),
                    &owner,
                    turn_origin_seq,
                )? {
                    return Ok(Err(reason));
                }
                let admission =
                    inbox.admit_synthetic(grapt_session::inbox::SyntheticAdmitRequest {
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
            self.agent_activity.send_replace(());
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
        let accepted = self
            .schedule_admitted(
                principal,
                session,
                input,
                seq,
                agent,
                reservation,
                Some(wake),
                None,
                None,
            )
            .map_err(AutoResumeAdmissionError::Schedule)?;
        accepted
            .await
            .map_err(AutoResumeAdmissionError::CustodyClosed)?
            .map_err(AutoResumeAdmissionError::Rejected)?;
        Ok(AutoResumeAdmission::Submitted)
    }
}

/// Background post-readiness driver: visits runnable `pending_resume` rows in
/// bounded pages, claims or reclaims each row durably before launching, and
/// atomically verifies no newer human input arrived while admitting the
/// deterministic synthetic resume prompt.
pub(in crate::dogfood) async fn drive(
    application: Arc<ServerApplication>,
    principal: SealedPrincipal,
) {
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
                crate::server_log::warn(format_args!(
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
            crate::server_log::warn(format_args!(
                "session {}: automatic resume outcome was not recorded: {error}",
                row.session
            ));
            return;
        }
        Err(ResumeWriterError::Gateway(error)) => {
            crate::server_log::warn(format_args!(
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
    let attempt = match claim {
        Ok(ClaimOutcome::Launch { attempt }) => attempt,
        Ok(ClaimOutcome::Skip) => return,
        Err(error) => {
            crate::server_log::warn(format_args!(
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
                crate::server_log::warn(format_args!(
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
    let metadata = json!({
        "kind": "auto_resume",
        "turnOriginSeq": row.turn_origin_seq,
        "interruptedExecutionID": row.interrupted_execution_id,
        "attempt": attempt,
        "maxAttempts": MAX_AUTO_RESUME_ATTEMPTS,
    });
    let outcome = application
        .submit_auto_resume(
            principal.clone(),
            row.session.clone(),
            message_id,
            row.turn_origin_seq,
            text,
            Some("Automatic resume after server restart".to_owned()),
            Some(metadata),
        )
        .await;
    match outcome {
        Ok(AutoResumeAdmission::Submitted) => {
            crate::server_log::info(format_args!(
                "session {}: automatic resume started origin_seq={} attempt={attempt}/{MAX_AUTO_RESUME_ATTEMPTS}",
                row.session, row.turn_origin_seq
            ));
        }
        Ok(AutoResumeAdmission::Superseded(reason)) => {
            settle_drive_outcome(application, &row, attempt, ResumeState::Completed, reason);
            crate::server_log::info(format_args!(
                "session {}: automatic resume superseded before admission reason={reason}",
                row.session
            ));
        }
        Ok(AutoResumeAdmission::Unconfirmed(error)) => {
            // Left running: the next claim reads back whether it was admitted.
            crate::server_log::warn(format_args!(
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
            crate::server_log::warn(format_args!(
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

enum ClaimOutcome {
    Launch { attempt: u32 },
    Skip,
}

fn claim_next_attempt(
    application: &ServerApplication,
    store: &mut EventStore,
    session: &SessionId,
    current: &StoredRow,
    now_ms: i64,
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
    })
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
    match current.state {
        ResumeState::Pending => {
            claim_next_attempt(application, store, &row.session, &current, now_ms)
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
                    })
                }
                SyntheticProgress::PromotedNotStarted => {
                    claim_next_attempt(application, store, &row.session, &current, now_ms)
                }
            }
        }
        ResumeState::Completed | ResumeState::Stopped => Ok(ClaimOutcome::Skip),
    }
}
