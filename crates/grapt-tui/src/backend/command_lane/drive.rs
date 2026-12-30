//! Stepping, settlement, and attachment-revocation fencing for the command lane.
use super::{Fence, InFlight, Job, Lane};
use crate::backend::{commands, reads::Reads, sessions, step::Turn, CommandId, Outcome};
use crate::bridge::Bridge;
use grapt_client::{
    contract::Operation, wire::SessionWireId, Accepted, Client, ClientError, Done, PreparedCall,
    SessionOperation, TransportError, WireResponse,
};

impl Lane {
    pub(super) fn answer(
        &mut self,
        (client, reads): (&mut Client<Bridge>, &mut Reads),
        response: Result<WireResponse, TransportError>,
    ) {
        let Some(InFlight {
            job,
            call,
            fence,
            interruptions,
        }) = self.in_flight.take()
        else {
            return;
        };
        let bridge = client.peer_mut();
        let current = fence
            .attachment
            .as_ref()
            .is_some_and(|attachment| bridge.attachment_current(attachment));
        // A prompt's check read across a loss of live events, or a stream
        // replacement, may predate a question the stream dropped: the prompt
        // stays unsent rather than trust it.
        let interrupted = bridge.stream_interruptions() != interruptions;
        let checking = matches!(&job, Job::Deliver(flow) if flow.checking());
        // A read whose result only the closing UI would show is stopped:
        // its answer is not applied and nothing it would write is written.
        // A Session change's, setting's or MCP request's read is stopped
        // too, so a quit never opens another Session; a write already sent
        // is still applied.
        let stopped = match &job {
            Job::Inspect(..) | Job::Startup(_) => true,
            Job::Change(..) | Job::Setting(..) | Job::Content(..) => !call.writes(),
            _ => false,
        };
        if current && fence.closing && stopped {
            let stopped = unsent(&job, &call, closing_read()).map(Accepted::Done);
            self.drive((client, reads), job, stopped, fence);
        } else if current && interrupted && checking {
            self.drive((client, reads), job, Err(stream_interrupted()), fence);
        } else if current {
            // An answer on the live attachment counts toward its read health,
            // as a synchronous one does; a revoked one speaks for nothing.
            bridge.read_health.call(&call.request, &response);
            let next = client.accept(call, response);
            self.drive((client, reads), job, next, fence);
        } else if survives_revocation(&job, &call, &response) {
            // The cut's own invalidation closes the stream it was sent on.
            // Its answer is the service's receipt, which the client verifies
            // against the reviewed selection before it discards the old
            // conversation and reloads it; no frame of the revoked stream is
            // trusted, so the fence is kept for every later step.
            let next = client.accept(call, response);
            let fence = Fence {
                revoked: true,
                ..fence
            };
            self.drive((client, reads), job, next, fence);
        } else {
            self.revoked((client, reads), (job, call), fence);
        }
    }

    /// Run a command's steps until one is in flight or it has settled. A
    /// command whose attachment was revoked sends nothing more, and one a
    /// quit overtook sends no further write: each such step fails unsent.
    pub(super) fn drive(
        &mut self,
        (client, reads): (&mut Client<Bridge>, &mut Reads),
        mut job: Job,
        mut next: Result<Accepted, ClientError>,
        mut fence: Fence,
    ) {
        loop {
            let done = match next {
                Ok(Accepted::Next(call)) if fence.revoked => unsent(&job, &call, reconnected()),
                Ok(Accepted::Next(call)) if fence.closing && call.writes() => {
                    if let Job::Form(id, flow) = job {
                        return self.form(id, flow.closed());
                    }
                    let closing = ClientError::InvalidInput("Closing; not sent");
                    unsent(&job, &call, closing)
                }
                // A composer command's later reads are stopped too: only
                // the closing UI would show them.
                Ok(Accepted::Next(call))
                    if fence.closing
                        && matches!(
                            job,
                            Job::Inspect(..)
                                | Job::Change(..)
                                | Job::Setting(..)
                                | Job::Content(..)
                                | Job::Startup(_)
                        ) =>
                {
                    unsent(&job, &call, closing_read())
                }
                Ok(Accepted::Next(call)) => match (
                    client.peer_mut().stream_interruptions(),
                    reads.command(client, call.request.clone()),
                ) {
                    (interruptions, Ok(sent_on)) => {
                        fence.attachment.get_or_insert(sent_on);
                        self.in_flight = Some(InFlight {
                            job,
                            call,
                            fence,
                            interruptions,
                        });
                        return;
                    }
                    (_, Err(error)) => Err(error),
                },
                Ok(Accepted::Done(done)) => Ok(done),
                Err(error) => Err(error),
            };
            match self.advance(client, job, done) {
                Some((step, after)) => (job, next) = (step, after),
                None => return,
            }
        }
    }

    /// A step's answer arrived on a revoked attachment. A reply or an open is
    /// asked for again; any other command settles, or goes on, as failed.
    fn revoked(
        &mut self,
        lanes: (&mut Client<Bridge>, &mut Reads),
        (job, call): (Job, PreparedCall),
        fence: Fence,
    ) {
        let fence = Fence {
            revoked: true,
            ..fence
        };
        match job {
            Job::Reply => {
                self.settled.status = Some(
                    "Reply not confirmed: the service reconnected; answer the request again".into(),
                );
            }
            Job::Open { id, .. } => {
                self.select(id);
                self.settled.status =
                    Some("Session not opened: the service reconnected; open it again".into());
            }
            // The prompt, the draft's Session, a Session change, setting or
            // MCP pin may have landed before the reconnect: the client keeps
            // it uncertain, as for any lost answer.
            job @ (Job::Draft(_)
            | Job::Deliver(_)
            | Job::Retry(_)
            | Job::Followup(_)
            | Job::Change(..)
            | Job::Setting(..)
            | Job::Content(..))
                if call.writes() =>
            {
                let lost = TransportError::AfterSend {
                    reason: "the service reconnected before it answered".into(),
                };
                let next = lanes.0.accept(call, Err(lost));
                self.drive(lanes, job, next, fence);
            }
            job => {
                let next = unsent(&job, &call, reconnected()).map(Accepted::Done);
                self.drive(lanes, job, next, fence);
            }
        }
    }

    /// Settle a step's result into the command's holder, or return its next
    /// step.
    pub(super) fn advance(
        &mut self,
        client: &mut Client<Bridge>,
        job: Job,
        done: Result<Done, ClientError>,
    ) -> Option<(Job, Result<Accepted, ClientError>)> {
        match job {
            Job::Reply => {
                if let Err(error) = done {
                    self.settled.status = Some(format!("Reply not confirmed: {error}"));
                }
            }
            Job::Open { id, session } => self.opened(id, session, done),
            Job::Browse(id, movement) => {
                let changed = matches!(done, Ok(Done::Browsed(true)));
                self.settled.moves.push((id, movement, changed));
                self.status(client, &done);
            }
            Job::Agent => {
                match &done {
                    Ok(_) => self.settled.models = Some(client.models().to_vec()),
                    // The picker that sent it waits on a roster to take
                    // keys again, even when setup would offer none.
                    Err(_) => self.settled.roster = Some(client.agents().to_vec()),
                }
                self.status(client, &done);
            }
            Job::Usage => {
                use crate::usage_report::UsageReadError;
                self.settled.usage = Some(match (done, client.usage_days()) {
                    (Ok(_), Some(Ok(days))) => crate::usage_report::UsageHistory::from_wire(days),
                    (Ok(_), Some(Err(error))) => Err(UsageReadError::Refused(error.to_string())),
                    (Err(error), _) => Err(UsageReadError::Refused(error.to_string())),
                    (Ok(_), None) => Err(UsageReadError::NoDays),
                });
            }
            Job::Model(id) => {
                self.status(client, &done);
                self.outcome(id, Outcome::Model(done.is_ok()));
            }
            Job::Search(id, query) => {
                self.settled.status = Some("Connected".into());
                let message = sessions::searched(client, query, done);
                self.outcome(id, Outcome::Session(message));
            }
            Job::Manage(id, manage) => match manage.advance(client, done) {
                Turn::Step(manage, next) => return Some((Job::Manage(id, manage), next)),
                Turn::Settle(message) => {
                    self.unselected |= client.selected().is_none();
                    self.settled.status = Some("Connected".into());
                    self.outcome(id, Outcome::Session(message));
                }
            },
            Job::Form(id, flow) => match flow.advance(client, done) {
                Turn::Step(flow, next) => return Some((Job::Form(id, Box::new(flow)), next)),
                Turn::Settle(reply) => self.form(id, reply),
            },
            Job::Grant(id, withdrawal) => match withdrawal.advance(client, done) {
                Turn::Step(withdrawal, next) => return Some((Job::Grant(id, withdrawal), next)),
                Turn::Settle(done) => self.completion(id, done),
            },
            Job::Inspect(id, inspection) => match inspection.advance(client, done) {
                Turn::Step(inspection, next) => {
                    return Some((Job::Inspect(id, Box::new(inspection)), next))
                }
                Turn::Settle(done) => self.completion(id, done),
            },
            Job::Change(id, changing) => match changing.advance(client, done) {
                Turn::Step(changing, next) => {
                    return Some((Job::Change(id, Box::new(changing)), next))
                }
                Turn::Settle(done) => {
                    if matches!(done.view, Some(commands::View::Models)) {
                        self.settled.models = Some(client.models().to_vec());
                    }
                    self.completion(id, done);
                }
            },
            Job::Setting(id, applying) => match applying.advance(client, done) {
                Turn::Step(applying, next) => {
                    return Some((Job::Setting(id, Box::new(applying)), next))
                }
                Turn::Settle(done) => self.completion(id, done),
            },
            Job::Content(id, preparing) => match preparing.advance(client, done) {
                Turn::Step(preparing, next) => {
                    return Some((Job::Content(id, Box::new(preparing)), next))
                }
                // Its Session is ready: the request goes on the operator
                // connection, apart from the lane.
                Turn::Settle(done) if done.content.is_some() => {
                    self.submitted.operator.push((id, done));
                }
                Turn::Settle(done) => self.completion(id, done),
            },
            Job::Draft(draft) => self.submitted.drafts.push(draft.settle(done)),
            Job::Deliver(flow) => match flow.advance(client, done) {
                Turn::Step(flow, next) => return Some((Job::Deliver(Box::new(flow)), next)),
                Turn::Settle(delivered) => self.submitted.deliveries.push(delivered),
            },
            Job::Retry(retry) => self.submitted.retries.push(retry.settle(done)),
            Job::Followup(followup) => self.submitted.followups.push(followup.settle(done)),
            Job::Startup(attaching) => match attaching.advance(client, done) {
                Turn::Step(attaching, next) => {
                    return Some((Job::Startup(Box::new(attaching)), next))
                }
                Turn::Settle(attached) => self.submitted.startup = Some(attached),
            },
        }
        None
    }

    /// Settle a Session open: one the service does not have is reported
    /// unavailable.
    fn opened(&mut self, id: CommandId, session: SessionWireId, done: Result<Done, ClientError>) {
        self.select(id);
        let not_found = matches!(&done, Err(ClientError::Status { operation, status: 404 })
            if *operation == Operation::Session(SessionOperation::Get).operation_id());
        if not_found {
            let message = crate::sessions::Message::Unavailable { id: session };
            self.settled.outcomes.push((id, Outcome::Session(message)));
        }
        self.settled.status = Some(match done {
            Ok(Done::OpenedWithoutSubagents(why)) => {
                format!("Session opened; its subagent model was not read: {why}")
            }
            Ok(_) => "Connected".into(),
            Err(error) => error.to_string(),
        });
    }

    pub(super) fn select(&mut self, id: CommandId) {
        self.settled.selection = self.settled.selection.max(Some(id));
    }

    /// The status a settled command leaves: a transient failure is the read
    /// health's to report.
    fn status(&mut self, client: &mut Client<Bridge>, done: &Result<Done, ClientError>) {
        self.settled.status = Some(match done {
            Ok(_) => "Connected".into(),
            Err(error) if client.peer_mut().read_health.transient(error) => "Connected".into(),
            Err(error) => error.to_string(),
        });
    }

    pub(super) fn outcome(&mut self, id: CommandId, outcome: Outcome) {
        self.settled.outcomes.push((id, outcome));
    }

    pub(super) fn form(&mut self, id: CommandId, reply: crate::forms::Reply) {
        self.settled.status = Some(crate::backend::forms::status(&reply));
        self.outcome(id, Outcome::Form(reply));
    }

    pub(super) fn completion(&mut self, id: CommandId, done: commands::Completion) {
        self.settled.status = Some(done.notice.clone());
        self.outcome(id, Outcome::Command(Box::new(done)));
    }
}

/// A prompt's checks were read across a stream interruption.
fn stream_interrupted() -> ClientError {
    ClientError::InvalidInput(
        "Live updates were interrupted while the prompt was checked; draft kept, send it again",
    )
}

/// What a step left unsent settles. It never hides an earlier attempt
/// whose effect is unknown, and a Session change whose Session was already
/// made settles with it; anything else fails with `otherwise`.
fn unsent(job: &Job, call: &PreparedCall, otherwise: ClientError) -> Result<Done, ClientError> {
    if let Some(unconfirmed) = call.unsent() {
        return Err(unconfirmed);
    }
    match (job, call.made()) {
        (Job::Change(..) | Job::Setting(..) | Job::Content(..), Some(session)) => {
            Ok(Done::Made(session.clone(), otherwise.to_string()))
        }
        _ => Err(otherwise),
    }
}

/// An inspection a quit overtook.
fn closing_read() -> ClientError {
    ClientError::InvalidInput("Closing; the read was stopped")
}

/// The failure every step of a command on a revoked attachment reports.
fn reconnected() -> ClientError {
    TransportError::Unavailable {
        reason: "the service reconnected before it answered".into(),
    }
    .into()
}

/// Whether a Session change's answer stands though its attachment was
/// revoked while it was in flight: only a conversation cut's success, which
/// revokes the attachment itself and is verified, then followed by a full
/// reload. A refusal or a lost answer there stays unconfirmed.
fn survives_revocation(
    job: &Job,
    call: &PreparedCall,
    response: &Result<WireResponse, TransportError>,
) -> bool {
    matches!(job, Job::Change(..))
        && call.request.operation() == Operation::Session(SessionOperation::Rewind)
        && matches!(response, Ok(wire) if wire.is_success())
}
