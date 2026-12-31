//! Showing the turns a Session was woken for to the client that has it open.
//!
//! The service starts a turn of its own when a helper or a background command
//! ends after the prompt that started it was answered: on a wake, or on the
//! result's record when a run was due anyway. No prompt follows such a turn,
//! so whichever stream holds the Session's window does: its text and tools are
//! shown as a prompt's are, its approvals are asked of the client, and a
//! cancel stops it. A turn another client prompted is left to that client.
use std::collections::BTreeSet;
use std::sync::{Arc, Weak};
use std::time::Duration;

use grapt_client::api::route;
use grapt_client::wire::PermissionWireId;
use grapt_types::inbox::{is_result_record, is_wake_input};
use grapt_types::SessionId;
use serde_json::Value;
use tokio::task::JoinSet;

use super::live::Live;
use super::permissions::{asking_call, Ask};
use super::records::{newest_history, notice_update, opens_turn, remote, MAX_SETTLE_PAGES};
use super::{field, permission_id};
use crate::acp::prompt_rows::PromptRows;
use crate::acp::session_state::AttachedSession;
use crate::acp::window::{Follow, Seen};
use crate::acp::{AcpService, RpcFault};
use crate::AdvisoryEvent;

/// How often, and how many times, a turn that runs while its Session is still
/// being attached looks for the attachment.
const ATTACH_POLL: Duration = Duration::from_millis(50);
const ATTACH_POLLS: u32 = 600;

/// What a client is told of a turn it joined midway and then lost sight of.
const PARTIAL_NOTICE: &str =
    "Part of this background turn was not shown; reload the session to see it.";

/// Whose run comes next when no input opens it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    /// Read from history when a run shows itself.
    Unknown,
    /// It goes on from this client's prompt or a wake.
    Ours,
    /// It goes on from another client's prompt.
    Others,
}

/// What the run about to start read first, as far as this window saw.
enum First {
    Nothing,
    /// A background result, and no user's input since: the run is its own.
    Result(String),
    Other,
}

/// What history says of the turn a run goes on in.
struct Opener {
    input: String,
    wake: bool,
    /// The newest result read since: what opened the run, if no wake did.
    record: Option<String>,
}

/// A woken turn being shown.
struct Woken {
    state: AttachedSession,
    /// The background result a stop of the turn names.
    input: String,
    live: Live,
    asked: BTreeSet<PermissionWireId>,
    /// Permission requests put to the client, dropped with the turn.
    asks: JoinSet<()>,
    /// Whether it is shown from its start, so what a gap left owed is known.
    whole: bool,
    /// Whether it was last placed from history: a terminal may be an earlier
    /// run's until history says otherwise.
    placed: bool,
}

struct Follower {
    service: Weak<AcpService>,
    session: SessionId,
    turn: Option<Woken>,
    standing: Standing,
    /// The newest prompt of this client's, or wake, already accounted for.
    last: Option<String>,
    /// Read since the last run ended, while no turn is followed.
    first: First,
    /// Whether events were lost since the last one seen.
    missed: bool,
}

impl AcpService {
    /// Show the turns the service wakes attached Sessions for.
    pub(in crate::acp) fn follow_woken_turns(self: &Arc<Self>) {
        let service = Arc::downgrade(self);
        self.windows.follow_with(Arc::new(move |session| {
            Box::new(Follower {
                service: Weak::clone(&service),
                session: session.clone(),
                turn: None,
                standing: Standing::Unknown,
                last: None,
                first: First::Nothing,
                missed: false,
            })
        }));
    }

    /// The newest prompt or wake of `state`.
    async fn newest_opener(&self, state: &AttachedSession) -> Result<Option<Opener>, RpcFault> {
        let mut request = newest_history(state)?;
        let mut record = None;
        for _page in 0..MAX_SETTLE_PAGES {
            let response = self.client().get_value(&request).await.map_err(remote)?;
            let page = response
                .get("data")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcFault::internal("message history response is malformed"))?;
            for row in page {
                let Some(id) = row.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let synthetic = row.get("type").and_then(Value::as_str) == Some("synthetic");
                if opens_turn(row) {
                    return Ok(Some(Opener {
                        input: id.to_owned(),
                        wake: synthetic,
                        record,
                    }));
                }
                if synthetic && record.is_none() && is_result_record(id) {
                    record = Some(id.to_owned());
                }
            }
            let next = response.pointer("/cursor/next").and_then(Value::as_str);
            let Some(cursor) = next.filter(|_| !page.is_empty()) else {
                break;
            };
            request = route::history(&state.id)
                .map_err(remote)?
                .with_query("cursor", cursor);
        }
        Ok(None)
    }
}

impl Woken {
    /// Ask the client for the approval `data` describes, without holding up
    /// the events that settle or cancel it.
    async fn ask(
        &mut self,
        service: &AcpService,
        data: std::collections::BTreeMap<String, Value>,
    ) -> Result<(), RpcFault> {
        let request = permission_id(&data)?;
        if !self.asked.insert(request.clone()) {
            return Ok(());
        }
        let tool = self.live.tools.get(asking_call(&data, &request)).cloned();
        let gate = service.prompt_gates.get(&self.state.id).await;
        let cancelled = gate.register().cancel_signal();
        let (peer, client) = (service.peer()?.clone(), service.client_slot());
        let session = self.state.id.clone();
        self.asks.spawn(async move {
            let ask = Ask {
                peer: &peer,
                client: &client,
                session: &session,
            };
            let put = ask.put(&request, &data, tool.as_ref(), cancelled).await;
            if let Err(fault) = put {
                peer.diagnostic(format!(
                    "ACP permission of a background turn on session {session} was not settled: {}",
                    fault.message
                ));
            }
        });
        Ok(())
    }

    async fn show(&mut self, service: &AcpService, event: &AdvisoryEvent) -> Result<(), RpcFault> {
        while self.asks.try_join_next().is_some() {}
        match event.kind() {
            "permission.asked" => self.ask(service, event.data().clone()).await,
            "form.created" => {
                // Its turn is all this client may stop.
                if !service.settle_form(&self.state, event.data()).await {
                    service
                        .send_interrupt(&self.state.id, self.input.clone())
                        .await?;
                }
                Ok(())
            }
            _ => self.live.show(service, &self.state, event).await,
        }
    }

    /// Send what a gap left owed.
    async fn send_owed(&mut self, service: &AcpService) -> Result<(), RpcFault> {
        let delivery = &mut self.live.delivery;
        if !delivery.had_gap() {
            return Ok(());
        }
        if !self.whole {
            let notice = notice_update(&self.input, PARTIAL_NOTICE);
            return service.update(&self.state, notice).await;
        }
        match service.prompt_rows(&self.state, &self.input).await? {
            PromptRows::Rows(rows, _) => service.send_owed(&self.state, &rows, delivery).await,
            PromptRows::Queued(..) => Ok(()),
        }
    }
}

impl Follower {
    fn report(&self, service: &AcpService, fault: &RpcFault) {
        if let Ok(peer) = service.peer() {
            peer.diagnostic(format!(
                "ACP could not show all of a background turn on session {}: {}",
                self.session, fault.message
            ));
        }
    }

    /// The Session as attached; a turn already running is waited for until
    /// the attach that opened this window is published.
    async fn attached(&self, service: &AcpService) -> Option<AttachedSession> {
        for _ in 0..ATTACH_POLLS {
            if let Some(state) = service.sessions.lock().await.get(&self.session) {
                return Some(state.clone());
            }
            tokio::time::sleep(ATTACH_POLL).await;
        }
        None
    }

    /// Follow the turn `input` opened, or goes on in.
    async fn open(&mut self, service: &AcpService, input: String, whole: bool) {
        let Some(state) = self.attached(service).await else {
            return;
        };
        // Best effort, as for a prompt: the notice stays in history.
        if whole {
            let _shown = service.mcp_notices(&state, &input).await;
        }
        let gate = service.prompt_gates.get(&self.session).await;
        gate.follow(Some(input.clone()));
        self.turn = Some(Woken {
            state,
            input,
            live: Live::default(),
            asked: BTreeSet::new(),
            asks: JoinSet::new(),
            whole,
            placed: false,
        });
    }

    async fn ask_pending(&mut self, service: &AcpService) -> Result<(), RpcFault> {
        let Some(turn) = &mut self.turn else {
            return Ok(());
        };
        for (_, data) in service.pending_requests(&turn.state).await? {
            turn.ask(service, data).await?;
        }
        Ok(())
    }

    /// The followed turn is over, or another input's.
    async fn close(&mut self, service: &AcpService) {
        let Some(turn) = &mut self.turn else {
            return;
        };
        turn.asks.abort_all();
        let sent = turn.send_owed(service).await;
        service.prompt_gates.get(&self.session).await.follow(None);
        let input = self.turn.take().map(|turn| turn.input);
        self.last = input
            .filter(|input| !is_result_record(input))
            .or(self.last.take());
        self.standing = Standing::Ours;
        if let Err(fault) = sent {
            self.report(service, &fault);
        }
    }

    /// A run shows itself without an input that opened it: follow it if it
    /// goes on from a wake or this client's own prompt.
    async fn join(&mut self, service: &AcpService) -> Result<(), RpcFault> {
        if self.standing == Standing::Others {
            return Ok(());
        }
        let Some(state) = self.attached(service).await else {
            return Ok(());
        };
        match service.newest_opener(&state).await? {
            Some(opener) if opener.wake || self.last.as_ref() == Some(&opener.input) => {
                let input = opener.record.unwrap_or(opener.input);
                self.open(service, input, false).await;
                self.ask_pending(service).await
            }
            Some(_) | None => {
                self.standing = Standing::Others;
                Ok(())
            }
        }
    }

    /// Place the Session by durable truth after events were lost.
    async fn catch_up(&mut self, service: &AcpService) -> Result<(), RpcFault> {
        let Some(state) = self.attached(service).await else {
            return Ok(());
        };
        let newest = service.newest_opener(&state).await?;
        let active = service
            .client()
            .session_active(&self.session)
            .await
            .map_err(remote)?;
        if let Some(turn) = &mut self.turn {
            turn.live.delivery.gap();
            turn.placed = true;
            let same = newest.as_ref().is_some_and(|opener| {
                opener.input == turn.input || opener.record.as_ref() == Some(&turn.input)
            });
            if same && active {
                self.missed = false;
                return self.ask_pending(service).await;
            }
            self.close(service).await;
        }
        self.missed = false;
        self.first = if active { First::Other } else { First::Nothing };
        match newest {
            Some(opener) if self.last.as_ref() == Some(&opener.input) => {
                self.standing = Standing::Ours;
            }
            // It opened while nothing was seen. Without an earlier turn to
            // place it by, it may have been shown before this window opened.
            Some(opener)
                if opener.wake && (self.last.is_some() || self.standing == Standing::Others) =>
            {
                self.open(service, opener.input, true).await;
                if let Some(turn) = &mut self.turn {
                    turn.live.delivery.gap();
                    turn.placed = true;
                }
                if !active {
                    self.close(service).await;
                } else {
                    self.ask_pending(service).await?;
                }
            }
            Some(opener) if !opener.wake => self.standing = Standing::Others,
            Some(_) | None => self.standing = Standing::Unknown,
        }
        Ok(())
    }

    /// Follow an input reaching history: a wake opens a turn, a user's input
    /// takes the one it joins, and any other continues it.
    async fn promoted(&mut self, service: &AcpService, input: &str) -> Result<(), RpcFault> {
        if is_wake_input(input) {
            self.first = First::Other;
            self.close(service).await;
            self.open(service, input.to_owned(), true).await;
            return Ok(());
        }
        let Some(turn) = &self.turn else {
            return self.read(service, input).await;
        };
        if service.promoted_user(&turn.state, input).await? {
            self.close(service).await;
            self.standing = Standing::Others;
        }
        Ok(())
    }

    /// An input that is no wake was read while no turn is followed.
    async fn read(&mut self, service: &AcpService, input: &str) -> Result<(), RpcFault> {
        let result = is_result_record(input);
        match &self.first {
            First::Nothing if result => {
                self.first = First::Result(input.to_owned());
                return Ok(());
            }
            First::Result(_) if result => return Ok(()),
            // Mail joins the turn a result opened; a user's input takes it.
            First::Result(_) => {
                let Some(state) = self.attached(service).await else {
                    return Ok(());
                };
                if !service.promoted_user(&state, input).await? {
                    return Ok(());
                }
            }
            First::Nothing | First::Other => {}
        }
        self.first = First::Other;
        if !result && self.standing == Standing::Ours {
            self.standing = Standing::Unknown;
        }
        Ok(())
    }

    async fn ended(&mut self, service: &AcpService, event: &AdvisoryEvent) -> Result<(), RpcFault> {
        if self.turn.as_ref().is_some_and(|turn| turn.placed) {
            return self.catch_up(service).await;
        }
        self.first = First::Nothing;
        let Some(turn) = &self.turn else {
            return Ok(());
        };
        let failure = (event.kind() == "session.execution.failed").then(|| {
            let reason = event
                .data()
                .get("error")
                .and_then(|error| error.get("message"));
            let reason = reason.and_then(Value::as_str).unwrap_or("unknown error");
            let text = format!("Execution failed: {reason}");
            (turn.state.clone(), notice_update(&turn.input, &text))
        });
        self.close(service).await;
        match failure {
            Some((state, notice)) => service.update(&state, notice).await,
            None => Ok(()),
        }
    }

    async fn follow(
        &mut self,
        service: &AcpService,
        event: &AdvisoryEvent,
    ) -> Result<(), RpcFault> {
        if self.missed {
            self.catch_up(service).await?;
        }
        match event.kind() {
            "session.input.promoted" => {
                return self
                    .promoted(service, field(event.data(), "inputID")?)
                    .await
            }
            "session.execution.succeeded"
            | "session.execution.interrupted"
            | "session.execution.failed" => return self.ended(service, event).await,
            "session.execution.started" if self.turn.is_none() => {
                if let First::Result(record) = std::mem::replace(&mut self.first, First::Other) {
                    self.open(service, record, true).await;
                }
            }
            "session.step.started" if self.turn.is_none() => self.join(service).await?,
            // An ask that does not say which input it is for is no turn's here.
            "permission.asked"
                if self.turn.is_none() && names_input(event.data().get("source")) =>
            {
                self.join(service).await?
            }
            _ => {}
        }
        match &mut self.turn {
            Some(turn) => turn.show(service, event).await,
            None => Ok(()),
        }
    }
}

fn names_input(source: Option<&Value>) -> bool {
    source.is_some_and(|source| source.get("messageID").is_some())
}

impl Follow for Follower {
    fn see<'a>(&'a mut self, event: &'a AdvisoryEvent) -> Seen<'a> {
        Box::pin(async move {
            if event.session_id() != Some(&self.session) {
                return;
            }
            let Some(service) = self.service.upgrade() else {
                return;
            };
            if let Err(fault) = self.follow(&service, event).await {
                // What was not shown is owed when the turn ends, and one
                // report covers it.
                let delivery = self.turn.as_mut().map(|turn| &mut turn.live.delivery);
                let known = delivery.is_some_and(|delivery| {
                    let known = delivery.had_gap();
                    delivery.gap();
                    known
                });
                if !known {
                    self.report(&service, &fault);
                }
            }
        })
    }

    fn following(&self) -> bool {
        self.turn.is_some()
    }

    fn missed(&mut self) {
        self.missed =
            self.turn.is_some() || self.last.is_some() || self.standing == Standing::Others;
    }

    fn settle(&mut self) -> Seen<'_> {
        Box::pin(async move {
            if let Some(service) = self.service.upgrade() {
                self.close(&service).await;
            }
        })
    }

    fn prompted(&mut self, input: &str) {
        self.last = Some(input.to_owned());
        self.first = First::Nothing;
        self.standing = Standing::Ours;
        self.missed = false;
    }
}
