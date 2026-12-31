//! Synthetic input: admitted on the Session's writer and, when it asks to
//! resume, scheduled as an execution the Session starts at its next boundary.
use super::*;
use crate::application::synthetic_input::{
    Scheduled, Synthetic, SyntheticAdmission, SyntheticRefusal, SyntheticSubmitError,
};
use grapt_session::inbox::{InboxError, SeatMailWake};

/// What the turn a synthetic input starts takes over: a wake its caller has
/// already reserved, and the allowance of the run it continues.
#[derive(Default)]
pub(super) struct TakenOver {
    pub(super) wake: Option<grapt_engine::wake_custody::WakeReservation>,
    pub(super) spend: Option<grapt_runtime::SpendBudget>,
}

impl ServerApplication {
    pub(crate) async fn submit_synthetic(
        &self,
        principal: SealedPrincipal,
        synthetic: Synthetic,
    ) -> Result<Value, SyntheticSubmitError> {
        let (response, started) = self.schedule_synthetic(principal, synthetic).await?;
        if let Some(Scheduled { started, .. }) = started {
            started
                .await
                .map_err(SyntheticSubmitError::Custody)?
                .map_err(SyntheticSubmitError::Start)?;
        }
        Ok(response)
    }

    /// [`Self::submit_synthetic`] up to its scheduled execution, which a busy
    /// Session starts only at its next boundary. The receiver settles once
    /// the execution has started; `None` when nothing was scheduled.
    pub(crate) async fn schedule_synthetic(
        &self,
        principal: SealedPrincipal,
        synthetic: Synthetic,
    ) -> Result<(Value, Option<Scheduled>), SyntheticRefusal> {
        self.schedule_taking_over(principal, synthetic, TakenOver::default())
            .await
    }

    pub(super) async fn schedule_taking_over(
        &self,
        principal: SealedPrincipal,
        synthetic: Synthetic,
        taken: TakenOver,
    ) -> Result<(Value, Option<Scheduled>), SyntheticRefusal> {
        let unavailable = SyntheticRefusal::Unavailable;
        let session = &synthetic.session;
        let record = self
            .control_record(session)
            .map_err(SyntheticRefusal::lookup)?;
        let agent = grapt_types::AgentId::new(record.agent.unwrap_or_else(|| "default".to_owned()))
            .ok_or_else(|| SyntheticRefusal::Session("session agent identity is invalid".into()))?;
        self.ensure_session_writer(session)
            .map_err(|refusal| match refusal.is_unavailable() {
                true => unavailable(refusal.to_string()),
                false => SyntheticRefusal::Session(refusal.to_string()),
            })?;
        subagent_lifecycle::claim_single_prompt(
            &self.control_gateway(),
            &self.clock,
            self.coordination.runtime_generation,
            session,
        )
        .map_err(|error| unavailable(error.to_string()))?;
        if synthetic.admission != SyntheticAdmission::Ordinary {
            self.refuse_held(session).await?;
        }
        let (reservation, wake) = if synthetic.resume {
            let directory = Path::new(record.placement.directory());
            let slots = &self.coordination.wake_slots;
            let wake = match taken.wake {
                Some(wake) => slots.bind_reservation(wake, directory),
                None => slots.reserve_for_workspace(session, directory),
            };
            (
                Some(
                    self.coordination
                        .prompt_mailbox
                        .reserve()
                        .map_err(|error| unavailable(error.to_string()))?,
                ),
                Some(wake.map_err(|error| unavailable(error.to_string()))?),
            )
        } else {
            (None, None)
        };
        let created_ms = self.clock.now().as_millis();
        let (admission, input, seq) = self.admit_synthetic(&synthetic, created_ms).await?;
        if matches!(admission, AdmitOutcome::Admitted { .. }) {
            self.coordination.notify_activity();
        }
        let response = response(&synthetic, &input, seq, created_ms);
        if !should_execute(&admission) {
            return Ok((response, None));
        }
        let reservation = reservation.ok_or_else(|| {
            unavailable("synthetic wake lost its prompt execution reservation".into())
        })?;
        let execution = self
            .mint_execution()
            .map_err(|error| unavailable(error.to_string()))?;
        let (ended, closed) = tokio::sync::oneshot::channel();
        let execution = RequestedExecution {
            id: execution,
            inherited_spend: taken.spend.map(|spend| spend.only_for(input.clone())),
        };
        let started = schedule_admitted(
            self,
            principal,
            AdmittedExecution {
                session: synthetic.session,
                input,
                seq,
                agent,
                reservation,
                wake,
                child_execution: Some(execution),
                native_wake: None,
                ended: Some(ended),
            },
        )
        .map_err(|error| unavailable(error.to_string()))?;
        let scheduled = Scheduled {
            started,
            ended: closed,
        };
        Ok((response, Some(scheduled)))
    }

    /// A held Session refuses a mail or result wake before any capacity is
    /// reserved for it, so a full Session still answers `Held`. Admission
    /// checks again in its own transaction.
    async fn refuse_held(&self, session: &SessionId) -> Result<(), SyntheticRefusal> {
        let session = session.clone();
        let hold = self
            .control_gateway()
            .exclusive(move |inbox| inbox.native_mail_hold(&session))
            .await
            .map_err(|error| SyntheticRefusal::Unavailable(error.to_string()))?
            .map_err(SyntheticRefusal::inbox)?;
        match hold {
            Some(_) => Err(SyntheticRefusal::Held),
            None => Ok(()),
        }
    }

    /// Admit on the Session's writer: the input itself, or, for a seat's mail
    /// wake, the earlier mail wake still pending there. Returns what was
    /// admitted, the input to drive and its sequence.
    async fn admit_synthetic(
        &self,
        synthetic: &Synthetic,
        created_ms: i64,
    ) -> Result<(AdmitOutcome, MessageId, u64), SyntheticRefusal> {
        let event = self
            .mint_event()
            .map_err(|error| SyntheticRefusal::Unavailable(error.to_string()))?;
        let session = synthetic.session.clone();
        let input = synthetic.input.clone();
        let text = synthetic.text.clone();
        let description = synthetic.description.clone();
        let metadata = synthetic.metadata.clone();
        let (delivery, resume) = (synthetic.delivery, synthetic.resume);
        let admission = synthetic.admission.clone();
        let hub = Arc::clone(&self.hub);
        self.control_gateway()
            .exclusive(move |inbox| {
                let request = grapt_session::inbox::SyntheticAdmitRequest {
                    event_id: &event,
                    session: &session,
                    input: &input,
                    text: &text,
                    description: description.as_deref(),
                    metadata: metadata.as_ref(),
                    delivery,
                    resume,
                    created_ms,
                };
                let admission = match admission {
                    SyntheticAdmission::Ordinary => inbox.admit_synthetic(request)?,
                    SyntheticAdmission::SeatMail => match inbox.admit_seat_mail_wake(request)? {
                        SeatMailWake::Admitted(admission) => admission,
                        // The pending wake is driven as if retried.
                        SeatMailWake::Pending { input, seq } => {
                            let wake = grapt_session::inbox::WakeDisposition::WakeAdvised;
                            return Ok(Some((AdmitOutcome::Reconciled { wake }, input, seq)));
                        }
                        // Already taken: driving it again could only take other work.
                        SeatMailWake::Settled => {
                            let wake = grapt_session::inbox::WakeDisposition::Settled;
                            AdmitOutcome::Reconciled { wake }
                        }
                    },
                    SyntheticAdmission::AgentResult(subagent) => {
                        match inbox.admit_agent_result_wake(request, &subagent)? {
                            Some(admission) => admission,
                            None => return Ok(None),
                        }
                    }
                    SyntheticAdmission::ShellResult(record) => {
                        match inbox.admit_shell_wake(request, &record)? {
                            Some(admission) => admission,
                            None => return Ok(None),
                        }
                    }
                    SyntheticAdmission::Answer(question) => {
                        match inbox.admit_question_wake(request, &question)? {
                            Some(admission) => admission,
                            None => return Ok(None),
                        }
                    }
                };
                let seq = match &admission {
                    AdmitOutcome::Admitted { seq, .. } => {
                        input_events::publish(inbox, &hub, &session, *seq);
                        *seq
                    }
                    AdmitOutcome::Reconciled { .. } => {
                        inbox.admission_coordinates_in(&session, &input)?.seq
                    }
                };
                Ok::<_, InboxError>(Some((admission, input, seq)))
            })
            .await
            .map_err(|error| SyntheticRefusal::Unavailable(error.to_string()))?
            .map_err(SyntheticRefusal::inbox)?
            .ok_or(SyntheticRefusal::Delivered)
    }
}

/// The admitted input as the synthetic route answers it; `input` is the one
/// driven, which a seat's mail wake may have taken from an earlier notice.
fn response(synthetic: &Synthetic, input: &MessageId, seq: u64, created_ms: i64) -> Value {
    let mut data = json!({"text":synthetic.text});
    if let Some(description) = &synthetic.description {
        data["description"] = json!(description);
    }
    if let Some(metadata) = &synthetic.metadata {
        data["metadata"] = metadata.clone();
    }
    json!({
        "admittedSeq":seq,
        "id":input.as_str(),
        "sessionID":synthetic.session.as_str(),
        "timeCreated":created_ms as f64,
        "type":"synthetic",
        "data":data,
        "delivery":match synthetic.delivery { DeliveryMode::Steer => "steer", DeliveryMode::Queue => "queue" },
    })
}
