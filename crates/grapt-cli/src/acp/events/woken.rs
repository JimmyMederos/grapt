//! Showing the turns a Session was woken for to the client that has it open.
//!
//! The service starts a turn of its own when a helper or a background command
//! ends after the prompt that started it was answered: on a wake, or on the
//! result's record when a run was due anyway. No prompt follows such a turn,
//! so whichever stream holds the Session's window does: its text and tools are
//! shown as a prompt's are, its approvals are asked of the client, and a
//! cancel stops it. A turn another client prompted is left to that client.
//!
//! What was read in order is trusted. Once events may have been lost, the
//! service says which background result opened the running turn ([`placing`]):
//! until it has answered, no approval is put to the client.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Weak};
use std::time::Duration;

use grapt_client::wire::PermissionWireId;
use grapt_types::inbox::{is_result_record, is_wake_input};
use grapt_types::SessionId;
use serde_json::Value;
use tokio::task::JoinSet;

use super::live::Live;
use super::permissions::{asking_call, Ask};
use super::records::notice_update;
use super::{field, permission_id};
use crate::acp::delivery::Delivery;
use crate::acp::prompt_rows::PromptRows;
use crate::acp::session_state::AttachedSession;
use crate::acp::window::{Follow, Seen};
use crate::acp::{AcpService, RpcFault};
use crate::AdvisoryEvent;

mod notices;
mod placing;
mod work;
use notices::{End, Notices};
use placing::Bounds;
use work::Work;

/// How often, and how many times, a turn that runs while its Session is still
/// being attached looks for the attachment.
const ATTACH_POLL: Duration = Duration::from_millis(50);
const ATTACH_POLLS: u32 = 600;

/// What a client is told of a turn it joined midway and then lost sight of.
const PARTIAL_NOTICE: &str =
    "Part of this background turn was not shown; reload the session to see it.";

/// What the run about to start, or running unfollowed, read first.
enum First {
    /// Nothing this window saw.
    Nothing,
    /// A background result, then these inputs and no user's: the run is its
    /// own.
    Result(Vec<String>),
    /// Mail or a user's input.
    Input,
}

/// A turn being shown that no prompt of this client's is waiting for.
struct Woken {
    state: AttachedSession,
    /// The input a stop of the turn names: the background result that opened
    /// it, or the prompt it goes on from.
    input: String,
    /// Whether a background result opened it.
    woken: bool,
    /// The inputs it is known to have read, in order.
    inputs: Vec<String>,
    live: Live,
    asked: BTreeSet<PermissionWireId>,
    /// Permission requests put to the client, dropped with the turn.
    asks: JoinSet<()>,
    /// Whether it is shown from its start, so what a gap left owed is known.
    whole: bool,
    /// Whether its MCP notice is still to be shown.
    notice: bool,
    /// Whether it was placed by the service, not by its own events: those yet
    /// to be read may be an earlier run's.
    placed: bool,
    /// Whether a prompt of this client's has run since.
    outrun: bool,
    /// The terminal its events told of, and whether that is surely its own.
    heard: Option<(End, bool)>,
    /// The update that tells of the failure in `heard`, for a client that is
    /// told of the turn's end as well.
    failure: Option<Value>,
    /// Whether it goes on in a wake that it was not seen to read, whose turn
    /// is then shown from history: that ends it.
    goes_on: bool,
}

struct Follower {
    service: Weak<AcpService>,
    session: SessionId,
    turn: Option<Woken>,
    /// The newest prompt of this client's, or wake, already accounted for.
    last: Option<String>,
    /// Whether the newest user input is this client's, so that a run no other
    /// input opened goes on from it.
    own: bool,
    first: First,
    /// Whether the run in progress is known not to be followed.
    passed: bool,
    /// Whether a wake is being looked at, and may be about to be followed.
    opening: bool,
    /// Whether what ran before is accounted for: a later turn found finished
    /// is then a missed one, and not one shown before this window opened.
    known: bool,
    /// Whether events were lost since the last one seen: nothing is shown or
    /// asked before the service has said what runs.
    missed: bool,
    /// Whether a run may have started before the stream in use did.
    unseen: bool,
    /// Whether that stream has told only the status it opened with.
    fresh: bool,
    /// A missed turn being shown, and what the client has of it.
    recovering: Option<(String, Delivery)>,
    /// The inputs whose turns were shown from history up to their end: events
    /// of theirs still to be read show nothing new.
    shown: BTreeSet<String>,
    /// Whether the current trouble was reported.
    reported: bool,
    /// What the client asked to be told beside updates.
    notices: Notices,
    work: Work,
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
                last: None,
                own: false,
                first: First::Nothing,
                passed: false,
                opening: false,
                known: false,
                missed: false,
                unseen: true,
                fresh: true,
                recovering: None,
                shown: BTreeSet::new(),
                reported: false,
                notices: Notices::default(),
                work: Work::default(),
            })
        }));
    }
}

impl Woken {
    fn read(&self, input: &str) -> bool {
        self.inputs.iter().any(|read| read == input)
    }

    /// Put the approval `data` describes to the client, without holding up
    /// the events that settle or cancel it. The caller has established that
    /// this turn asks it.
    async fn ask(
        &mut self,
        service: &AcpService,
        request: PermissionWireId,
        data: BTreeMap<String, Value>,
    ) -> Result<(), RpcFault> {
        let tool = self.live.tools.get(asking_call(&data, &request)).cloned();
        let gate = service.prompt_gates.get(&self.state.id).await;
        let (peer, client) = (service.peer()?.clone(), service.client_slot());
        let session = self.state.id.clone();
        // Nothing is awaited from here on: what is noted as asked is asked.
        if !self.asked.insert(request.clone()) {
            return Ok(());
        }
        let cancelled = gate.register().cancel_signal();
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
        self.show_notice(service).await;
        if event.kind() != "form.created" {
            return self.live.show(service, &self.state, event).await;
        }
        // Its turn is all this client may stop.
        if !service.settle_form(&self.state, event.data()).await {
            service
                .send_interrupt(&self.state.id, self.input.clone())
                .await?;
        }
        Ok(())
    }

    /// Best effort, as for a prompt: the notice stays in history.
    async fn show_notice(&mut self, service: &AcpService) {
        if self.notice {
            let rows = service.newest_rows(&self.state).await;
            let delivery = &mut self.live.delivery;
            let _shown = service
                .show_notices(&self.state, &rows, &self.input, delivery)
                .await;
            self.notice = false;
        }
    }

    /// Send what a gap left owed, up to `bounds`; the inputs whose rows that
    /// took in.
    async fn send_owed(
        &mut self,
        service: &AcpService,
        bounds: Option<&Bounds<'_>>,
    ) -> Result<Vec<String>, RpcFault> {
        let mut shown = Vec::new();
        let delivery = &mut self.live.delivery;
        if !delivery.had_gap() {
            return Ok(shown);
        }
        if !self.whole {
            let notice = notice_update(&self.input, PARTIAL_NOTICE);
            service.update(&self.state, notice).await?;
            return Ok(shown);
        }
        // History ends an input's rows where a later wake's begin.
        for (n, input) in self.inputs.iter().enumerate() {
            if n > 0 && !is_wake_input(input) {
                continue;
            }
            if let PromptRows::Rows(mut rows, _) =
                service.prompt_rows(&self.state.id, input).await?
            {
                if let Some(bounds) = bounds {
                    bounds.cut(&mut rows, input, &self.inputs);
                }
                service.send_owed(&self.state, &rows, delivery).await?;
                shown.push(input.clone());
                shown.extend(placing::inputs(&rows));
            }
        }
        Ok(shown)
    }

    /// How the turn ended, for a client that asked. With events `missed`, its
    /// own rows of history say so better than a terminal that may be another
    /// run's; otherwise a turn with none went on in a user's.
    async fn end(
        &self,
        service: &AcpService,
        bounds: Option<&Bounds<'_>>,
        missed: bool,
    ) -> Option<End> {
        if !(self.woken && service.tells_background()) || self.goes_on {
            return None;
        }
        let heard = match &self.heard {
            Some((end, true)) => return Some(end.clone()),
            None if !(missed || self.placed) => return Some(End::Answered),
            Some((end, false)) => Some(end.clone()),
            None => None,
        };
        let wake = self.inputs.iter().rev().find(|input| is_wake_input(input));
        let input = wake.unwrap_or(&self.input);
        Some(match service.prompt_rows(&self.state.id, input).await {
            Ok(PromptRows::Rows(mut rows, later)) => {
                if let Some(bounds) = bounds {
                    bounds.cut(&mut rows, input, &self.inputs);
                }
                let shown = End::shown(&rows).or(heard);
                shown.unwrap_or_else(|| placing::unanswered(later))
            }
            Ok(PromptRows::Queued(..)) => heard.unwrap_or(End::Stopped),
            Err(fault) => heard.unwrap_or_else(|| {
                let unread = format!("how the turn ended could not be read: {}", fault.message);
                End::Failed(Some(unread))
            }),
        })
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

    /// What `fault` kept from being shown is owed when the turn ends, and one
    /// report covers it.
    fn failed(&mut self, service: &AcpService, fault: &RpcFault) {
        if let Some(turn) = &mut self.turn {
            turn.live.delivery.gap();
        }
        if !std::mem::replace(&mut self.reported, true) {
            self.report(service, fault);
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

    /// Follow the turn `input` opened, or goes on in. A cancel stops it from
    /// here on, before anything of it is shown.
    async fn open(
        &mut self,
        service: &AcpService,
        state: AttachedSession,
        input: String,
        woken: bool,
        whole: bool,
    ) {
        let gate = service.prompt_gates.get(&self.session).await;
        gate.follow(Some(input.clone()));
        // Seen from its start, what follows it is a later turn or its own.
        self.known |= whole;
        self.opening = false;
        self.reported = false;
        self.shown.clear();
        self.turn = Some(Woken {
            state,
            inputs: vec![input.clone()],
            input,
            woken,
            live: Live::default(),
            asked: BTreeSet::new(),
            asks: JoinSet::new(),
            whole,
            notice: whole,
            placed: false,
            outrun: false,
            heard: None,
            failure: None,
            goes_on: false,
        });
        if let Some(turn) = &mut self.turn {
            turn.show_notice(service).await;
        }
    }

    /// The followed turn is over, or another input's. `bounds` say where its
    /// rows end, if what came next is not known from the events.
    async fn close(&mut self, service: &AcpService, bounds: Option<&Bounds<'_>>) {
        let Some(turn) = &mut self.turn else {
            return;
        };
        turn.asks.abort_all();
        let sent = turn.send_owed(service, bounds).await;
        let end = turn.end(service, bounds, self.missed).await;
        service.prompt_gates.get(&self.session).await.follow(None);
        let turn = self.turn.take();
        if let Some(turn) = turn {
            let (session, notices) = (&self.session, &mut self.notices);
            notices.turn_ended(session, &turn.input, end, turn.failure);
            // A prompt that ran since is the last one accounted for, not this.
            if !turn.outrun {
                let mut newest = turn.inputs.into_iter().rev();
                let record = newest.clone().next().filter(|_| turn.whole);
                let wake = newest.find(|input| is_wake_input(input));
                self.known |= wake.is_some();
                self.last = wake.or(self.last.take()).or(record);
            }
        }
        self.reported = false;
        match sent {
            Ok(shown) => self.shown.extend(shown),
            Err(fault) => self.report(service, &fault),
        }
        self.tell(service).await;
    }

    /// Whether `input`, just promoted, is a user's. Until history says, whose
    /// turn runs is uncertain, and stays so if it does not.
    async fn is_users(
        &mut self,
        service: &AcpService,
        state: &AttachedSession,
        input: &str,
    ) -> Result<bool, RpcFault> {
        self.missed = true;
        let user = service.promoted_user(state, input).await?;
        self.missed = false;
        Ok(user)
    }

    /// The run in progress answers a user's input that is no prompt followed
    /// here: whoever sent it follows it.
    fn pass(&mut self) {
        self.own = false;
        self.known = true;
        self.first = First::Input;
        self.passed = true;
        self.opening = false;
    }

    /// Follow an input reaching history: a wake opens a turn, a user's input
    /// takes the one it joins, and any other continues it.
    async fn promoted(&mut self, service: &AcpService, input: &str) -> Result<(), RpcFault> {
        if let Some(turn) = &mut self.turn {
            if turn.read(input) {
                // The turn was placed before its own events were read: all
                // that is read now is its own.
                turn.placed = false;
                if turn.input == input && !turn.whole {
                    (turn.whole, turn.notice) = (true, true);
                }
                return Ok(());
            }
        } else if self.last.as_deref() == Some(input) || self.shown.contains(input) {
            // Shown from history before its events were read.
            self.first = First::Input;
            self.passed = true;
            return Ok(());
        } else if !is_wake_input(input) || matches!(self.first, First::Result(_)) {
            return self.read(service, input).await;
        }
        self.opening = self.turn.is_none();
        let Some(state) = self.attached(service).await else {
            return Ok(());
        };
        let user = self.is_users(service, &state, input).await?;
        let Some(turn) = &mut self.turn else {
            if user {
                self.pass();
            } else {
                self.first = First::Input;
                self.open(service, state, input.to_owned(), true, true)
                    .await;
            }
            return Ok(());
        };
        match (user, turn.placed) {
            // An earlier run's, perhaps.
            (true, true) => return self.locate(service).await,
            (false, true) => {}
            (true, false) => {
                self.close(service, None).await;
                self.pass();
            }
            (false, false) => {
                if is_wake_input(input) && !turn.woken {
                    // A turn that a background result opened keeps its opener;
                    // one that only went on from a prompt has one from here.
                    let gate = service.prompt_gates.get(&self.session).await;
                    gate.follow(Some(input.to_owned()));
                    turn.input = input.to_owned();
                    turn.woken = true;
                }
                turn.inputs.push(input.to_owned());
            }
        }
        Ok(())
    }

    /// An input that is no wake was read while no turn is followed.
    async fn read(&mut self, service: &AcpService, input: &str) -> Result<(), RpcFault> {
        match (&self.first, is_result_record(input)) {
            (First::Nothing, true) => self.first = First::Result(vec![input.to_owned()]),
            (First::Nothing, false) => self.first = First::Input,
            // Any other joins the turn a result opened, a wake too; a user's
            // input takes it.
            (First::Result(_), _) => {
                let Some(state) = self.attached(service).await else {
                    return Ok(());
                };
                if self.is_users(service, &state, input).await? {
                    self.pass();
                } else if let First::Result(read) = &mut self.first {
                    read.push(input.to_owned());
                }
            }
            (First::Input, _) => {}
        }
        Ok(())
    }

    /// A run starts. One that read a background result first is its own.
    async fn started(&mut self, service: &AcpService) -> Result<(), RpcFault> {
        let First::Result(read) = &self.first else {
            return Ok(());
        };
        let inputs = read.clone();
        let Some(record) = inputs.first().cloned() else {
            return Ok(());
        };
        let Some(state) = self.attached(service).await else {
            return Ok(());
        };
        if self.is_users(service, &state, &record).await? {
            self.pass();
        } else {
            self.first = First::Input;
            self.open(service, state, record, true, true).await;
            if let Some(turn) = &mut self.turn {
                turn.inputs = inputs;
            }
        }
        Ok(())
    }

    async fn ended(&mut self, service: &AcpService, event: &AdvisoryEvent) -> Result<(), RpcFault> {
        self.first = First::Nothing;
        self.passed = false;
        self.opening = false;
        let Some(turn) = &mut self.turn else {
            return Ok(());
        };
        turn.heard = End::told(event).map(|end| (end, !turn.placed));
        let mut failure = (event.kind() == "session.execution.failed").then(|| {
            let reason = event
                .data()
                .get("error")
                .and_then(|error| error.get("message"));
            let reason = reason.and_then(Value::as_str).unwrap_or("unknown error");
            let text = format!("Execution failed: {reason}");
            (turn.state.clone(), notice_update(&turn.input, &text))
        });
        // The notice that the turn is over takes its failure along, whatever
        // cuts this off. No other client is sent anything new or in another
        // order.
        turn.failure = None;
        if service.tells_background() {
            turn.failure = failure.take().map(|(_, update)| update);
        }
        // What a gap left owed ends where the next turn begins, and that may
        // be in history already.
        if turn.placed || turn.live.delivery.had_gap() {
            self.locate(service).await?;
        } else {
            self.close(service, None).await;
        }
        match failure.filter(|_| self.turn.is_none()) {
            Some((state, notice)) => service.update(&state, notice).await,
            None => Ok(()),
        }
    }

    /// An approval of the followed turn, asked of the client. One that names
    /// an input the turn was not seen to read is asked only if history shows
    /// that it did, and the service still says the turn is a background
    /// result's.
    async fn asked(&mut self, service: &AcpService, event: &AdvisoryEvent) -> Result<(), RpcFault> {
        let request = permission_id(event.data())?;
        let Some(input) = asking_input(event.data()) else {
            return Ok(());
        };
        let Some(turn) = &self.turn else {
            return Ok(());
        };
        if turn.asked.contains(&request) {
            return Ok(());
        }
        if turn.placed || !turn.read(input) {
            self.missed = true;
            let asks = self.asks_for(service, input).await?;
            if !self.still_followed(service).await? {
                return self.locate(service).await;
            }
            self.missed = false;
            if !asks {
                // An earlier turn's, or nobody's here.
                return Ok(());
            }
        }
        match &mut self.turn {
            Some(turn) => turn.ask(service, request, event.data().clone()).await,
            None => Ok(()),
        }
    }

    async fn follow(
        &mut self,
        service: &AcpService,
        event: &AdvisoryEvent,
    ) -> Result<(), RpcFault> {
        let kind = event.kind();
        self.fresh &= kind == "session.status";
        let runs = matches!(
            kind,
            "session.input.promoted" | "session.step.started" | "permission.asked"
        ) || (self.fresh && is_busy(event));
        if runs && std::mem::take(&mut self.unseen) {
            self.missed |= self.known;
        }
        let placed = self.missed;
        if placed {
            self.catch_up(service).await?;
        }
        match kind {
            "session.input.promoted" => {
                return self
                    .promoted(service, field(event.data(), "inputID")?)
                    .await
            }
            "session.execution.succeeded"
            | "session.execution.interrupted"
            | "session.execution.failed" => return self.ended(service, event).await,
            "session.execution.started" if self.turn.is_none() => self.started(service).await?,
            // An ask that does not say which input it is for is no turn's here.
            "permission.asked" if self.turn.is_none() && asking_input(event.data()).is_none() => {}
            _ if runs && self.turn.is_none() && !placed => self.join(service).await?,
            _ => {}
        }
        if kind == "permission.asked" {
            return self.asked(service, event).await;
        }
        match &mut self.turn {
            Some(turn) => turn.show(service, event).await,
            None => Ok(()),
        }
    }
}

/// The input whose turn asks an approval for one of its tool calls.
fn asking_input(data: &BTreeMap<String, Value>) -> Option<&str> {
    let source = data.get("source")?;
    source.get("callID").and_then(Value::as_str)?;
    source.get("messageID").and_then(Value::as_str)
}

fn is_busy(event: &AdvisoryEvent) -> bool {
    let status = event.data().get("status");
    status.and_then(|status| status.get("type")) == Some(&Value::from("busy"))
}

impl Follow for Follower {
    fn see<'a>(&'a mut self, event: &'a AdvisoryEvent) -> Seen<'a> {
        Box::pin(async move {
            self.work(event).await;
            if event.kind() == "server.connected" {
                self.fresh = true;
                return self.reconcile(true).await;
            }
            if event.session_id() != Some(&self.session) {
                return;
            }
            let Some(service) = self.service.upgrade() else {
                return;
            };
            if let Err(fault) = self.follow(&service, event).await {
                self.failed(&service, &fault);
            }
            self.tell(&service).await;
        })
    }

    fn work<'a>(&'a mut self, event: &'a AdvisoryEvent) -> Seen<'a> {
        Box::pin(async move {
            if let Some(service) = self.service.upgrade() {
                self.tell_work(&service, Some(event)).await;
            }
        })
    }

    fn reconcile(&mut self, idle: bool) -> Seen<'_> {
        Box::pin(async move {
            self.missed |= idle && self.unseen && self.known;
            let Some(service) = self.service.upgrade() else {
                return;
            };
            self.tell_work(&service, None).await;
            if !self.missed {
                return;
            }
            if let Err(fault) = self.catch_up(&service).await {
                self.failed(&service, &fault);
            }
            // Of work that ended, history may have told just now.
            self.tell(&service).await;
        })
    }

    fn recount(&mut self) -> Seen<'_> {
        Box::pin(async move {
            self.work.gap();
            if let Some(service) = self.service.upgrade() {
                self.tell_work(&service, None).await;
            }
        })
    }

    fn following(&self) -> bool {
        self.turn.is_some() || self.opening || matches!(self.first, First::Result(_))
    }

    fn owes(&self) -> bool {
        self.missed || self.notices.waiting() || self.work.owes()
    }

    fn missed(&mut self) {
        self.missed |= self.known || self.following();
        self.unseen = true;
        self.fresh = true;
        self.work.gap();
    }

    fn window_closed(&mut self) {
        self.unseen = true;
        self.fresh = true;
        self.work.gap();
    }

    fn settle<'a>(&'a mut self, input: &'a str, rows: &'a [Value]) -> Seen<'a> {
        Box::pin(async move {
            if let Some(service) = self.service.upgrade() {
                if let Err(fault) = self.yield_to(&service, input, rows).await {
                    self.failed(&service, &fault);
                }
                self.tell(&service).await;
            }
        })
    }

    fn prompted(&mut self, input: &str) {
        if let Some(turn) = &mut self.turn {
            turn.outrun = true;
        }
        self.last = Some(input.to_owned());
        self.first = First::Nothing;
        self.recovering = None;
        self.shown.clear();
        self.own = true;
        self.known = true;
        self.passed = false;
        self.missed = false;
        self.unseen = false;
    }
}
