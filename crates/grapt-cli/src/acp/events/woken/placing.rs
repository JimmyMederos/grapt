//! Placing a Session by durable truth, once its events cannot tell alone.
//!
//! Only the service knows what opened the turn that runs: from history, a
//! result's record looks the same whether it opened a turn or joined one.
//! What waits for approval is read before the service is asked whose turn it
//! is: a user's input that takes the turn is in its answer before that
//! input's own approvals can be pending.
use grapt_client::api::route;
use grapt_client::api::SessionActivity;
use grapt_client::wire::Spelled as _;
use grapt_types::inbox::{is_result_record, is_wake_input};
use serde_json::Value;

use super::notices::{End, Finished};
use super::{asking_input, work, First, Follower};
use crate::acp::delivery::Delivery;
use crate::acp::events::records::{
    mcp_notice, newest_history, opens_turn, remote, MAX_SETTLE_PAGES,
};
use crate::acp::prompt_rows::PromptRows;
use crate::acp::session_state::AttachedSession;
use crate::acp::window::Follow as _;
use crate::acp::{AcpService, RpcFault};

/// History's rows after the last turn accounted for, newest first.
#[derive(Default)]
pub(super) struct Since {
    /// The newest row there was, whether or not it is one of these.
    newest: Option<String>,
    /// Each row's id, and whether it is a synthetic input.
    rows: Vec<(String, bool)>,
    /// Whether a user's input came as well: the rows are those after it.
    user: bool,
    /// Whether the row they were to be read back to was found.
    met: bool,
    /// The background work they say has ended, newest first.
    finished: Vec<Finished>,
}

impl Since {
    /// Take `rows`, newest first; whether nothing older matters. With no
    /// `last` to look for, only the newest wake does.
    fn read(&mut self, rows: &[Value], last: Option<&str>) -> bool {
        for row in rows {
            let Some(id) = row.get("id").and_then(Value::as_str) else {
                continue;
            };
            self.newest.get_or_insert_with(|| id.to_owned());
            if Some(id) == last {
                self.met = true;
                return true;
            }
            let kind = row.get("type").and_then(Value::as_str);
            if kind == Some("user") {
                self.user = true;
                return true;
            }
            self.rows.push((id.to_owned(), kind == Some("synthetic")));
            self.finished.extend(work::recorded(row));
            if last.is_none() && opens_turn(row) {
                return true;
            }
        }
        false
    }

    fn holds(&self, id: &str) -> bool {
        self.rows.iter().any(|(row, _)| row == id)
    }

    /// Its synthetic inputs, newest first.
    fn inputs(&self) -> impl DoubleEndedIterator<Item = &String> + Clone {
        let inputs = self.rows.iter().filter(|(_, input)| *input);
        inputs.map(|(id, _)| id)
    }

    fn wakes(&self) -> impl DoubleEndedIterator<Item = &String> + Clone {
        self.inputs().filter(|input| is_wake_input(input))
    }

    /// What opened the turn that `wake` is in: the first of the results'
    /// records right before it, if any. `last`, the row all of these follow,
    /// may be that one.
    fn opener<'a>(&'a self, wake: &'a str, last: Option<&'a str>) -> &'a str {
        let mut opener = wake;
        let from = self.rows.iter().skip_while(|(row, _)| row != wake);
        for (row, input) in from.skip(1) {
            if !(*input && is_result_record(row)) {
                return opener;
            }
            opener = row;
        }
        last.filter(|last| self.met && is_result_record(last))
            .unwrap_or(opener)
    }

    /// Whether nothing in it opened a turn, as far as it can tell.
    fn opened_none(&self) -> bool {
        !self.user && self.wakes().next().is_none()
    }

    /// Its synthetic inputs newer than `input`, if that is one of its own.
    fn newer(&self, input: &str) -> Option<Vec<String>> {
        let position = self.inputs().position(|newer| newer == input)?;
        Some(self.inputs().take(position).cloned().collect())
    }
}

/// Where an ended turn's rows stop when no user's input or wake follows them.
/// A result's record that opened the next turn looks like one that joined.
pub(super) struct Bounds<'a> {
    /// The result that opened the turn that runs now, if another one.
    next: Option<&'a str>,
    /// What history held before the service said what runs. A record newer
    /// than that may be a turn's that has started since.
    since: &'a Since,
}

impl Bounds<'_> {
    /// Leave of `rows`, those after `input` and newest first, the ones before
    /// the next turn; `inputs` are what the ended turn is known to have read.
    pub(super) fn cut(&self, rows: &mut Vec<Value>, input: &str, inputs: &[String]) {
        let id = |row: &Value| row.get("id").and_then(Value::as_str).map(str::to_owned);
        // How many of them came since. Without the newest row of then, which
        // was a later turn's or a user's, they are all older than it.
        let newest = self.since.newest.as_deref();
        let came = match rows.iter().position(|row| id(row).as_deref() == newest) {
            Some(position) => position,
            None if newest.is_none_or(|newest| newest == input) => rows.len(),
            None => 0,
        };
        let next = rows.iter().enumerate().rposition(|(position, row)| {
            id(row).is_some_and(|id| {
                Some(id.as_str()) == self.next
                    || (position < came && is_result_record(&id) && !inputs.contains(&id))
            })
        });
        if let Some(next) = next {
            rows.drain(..=next);
        }
    }
}

/// The end of a turn whose rows show none: `later` is the next input that
/// opened one, and a user's took the turn over.
pub(super) fn unanswered(later: Option<Option<String>>) -> End {
    match later {
        Some(input) if !input.as_deref().is_some_and(is_wake_input) => End::Answered,
        Some(_) | None => End::Stopped,
    }
}

/// The synthetic inputs among `rows`.
pub(super) fn inputs(rows: &[Value]) -> impl Iterator<Item = String> + '_ {
    let synthetic = |row: &&Value| row.get("type").and_then(Value::as_str) == Some("synthetic");
    let id = |row: &Value| row.get("id").and_then(Value::as_str).map(str::to_owned);
    rows.iter().filter(synthetic).filter_map(id)
}

impl AcpService {
    async fn turns_since(
        &self,
        state: &AttachedSession,
        last: Option<&str>,
    ) -> Result<Since, RpcFault> {
        let mut since = Since::default();
        let mut request = newest_history(state)?;
        for _page in 0..MAX_SETTLE_PAGES {
            let response = self.client().get_value(&request).await.map_err(remote)?;
            let page = response
                .get("data")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcFault::internal("message history response is malformed"))?;
            if since.read(page, last) {
                break;
            }
            let next = response.pointer("/cursor/next").and_then(Value::as_str);
            let Some(cursor) = next.filter(|_| !page.is_empty()) else {
                break;
            };
            request = route::history(&state.id)
                .map_err(remote)?
                .with_query("cursor", cursor);
        }
        Ok(since)
    }
}

/// The background result that opened the turn `running` tells of.
fn opener(running: Option<&SessionActivity>) -> Option<&str> {
    running?.woken_by.as_ref().map(|input| input.spelled())
}

impl Follower {
    async fn running(&self, service: &AcpService) -> Result<Option<SessionActivity>, RpcFault> {
        let running = service.client().running_turn(&self.session).await;
        running.map_err(remote)
    }

    /// Whether the followed turn still runs and no user's input has taken it.
    pub(super) async fn still_followed(&self, service: &AcpService) -> Result<bool, RpcFault> {
        let Some(turn) = &self.turn else {
            return Ok(false);
        };
        let running = self.running(service).await?;
        match opener(running.as_ref()) {
            Some(by) => Ok(turn.woken && turn.read(by)),
            None if turn.woken || running.is_none() => Ok(false),
            None => {
                let since = service.turns_since(&turn.state, Some(&turn.input)).await?;
                Ok(since.opened_none())
            }
        }
    }

    /// Whether an approval for `input` is one the followed turn asks. One it
    /// was not seen to read must lie in history after the turn's opener, with
    /// no user's input in between: an earlier turn's never does.
    pub(super) async fn asks_for(
        &self,
        service: &AcpService,
        input: &str,
    ) -> Result<bool, RpcFault> {
        let Some(turn) = &self.turn else {
            return Ok(false);
        };
        if turn.read(input) {
            return Ok(true);
        }
        let opener = turn.inputs.first().map(String::as_str);
        let since = service.turns_since(&turn.state, opener).await?;
        Ok(since.met && since.holds(input))
    }

    /// Ask the client what the followed turn already waits for. False when
    /// that turn is no longer the one that runs.
    async fn ask_pending(&mut self, service: &AcpService) -> Result<bool, RpcFault> {
        let Some(turn) = &self.turn else {
            return Ok(true);
        };
        let mut owed = Vec::new();
        for (request, data) in service.pending_requests(&turn.state).await? {
            if turn.asked.contains(&request) {
                continue;
            }
            if let Some(input) = asking_input(&data) {
                if self.asks_for(service, input).await? {
                    owed.push((request, data));
                }
            }
        }
        if owed.is_empty() {
            return Ok(true);
        }
        if !self.still_followed(service).await? {
            return Ok(false);
        }
        for (request, data) in owed {
            if let Some(turn) = &mut self.turn {
                turn.ask(service, request, data).await?;
            }
        }
        Ok(true)
    }

    /// A run shows itself without an input that opened it: follow it if a
    /// background result did, or if it goes on from this client's own prompt.
    pub(super) async fn join(&mut self, service: &AcpService) -> Result<(), RpcFault> {
        if self.passed {
            return Ok(());
        }
        let Some(state) = self.attached(service).await else {
            return Ok(());
        };
        self.missed = true;
        // Its first input, read in order and no result, says the rest.
        if !matches!(self.first, First::Input) {
            let running = self.running(service).await?;
            if let Some(by) = opener(running.as_ref()).map(str::to_owned) {
                self.open(service, state, by, true, false).await;
                if let Some(turn) = &mut self.turn {
                    turn.placed = true;
                }
                self.missed = !self.ask_pending(service).await?;
                return Ok(());
            }
            if running.is_none() {
                // These are the events of a run that has ended.
                (self.passed, self.missed) = (true, false);
                return Ok(());
            }
        }
        if self.own || !self.known {
            let since = service.turns_since(&state, self.last.as_deref()).await?;
            let goes_on = self.own && since.opened_none();
            if let Some(last) = self.last.clone().filter(|_| goes_on) {
                self.open(service, state, last, false, false).await;
                self.missed = !self.ask_pending(service).await?;
                return Ok(());
            }
            self.last = since.wakes().next().cloned().or(self.last.take());
            self.own = false;
            self.known = true;
        }
        self.passed = true;
        self.missed = false;
        Ok(())
    }

    /// The input after which history is still to be accounted for: what the
    /// followed turn read first, or the last one that was.
    fn accounted(&self) -> Option<&String> {
        let opened = self.turn.as_ref().and_then(|turn| turn.inputs.first());
        opened.or(self.last.as_ref())
    }

    /// Settle which of two says that the followed turn is over. Its close
    /// does, unless the oldest wake that `ended` with its opener is a part of
    /// this turn that it was not seen to read: then showing that wake's turn
    /// does. `opened` is what the followed turn read first.
    fn share(&mut self, ended: Option<(&String, &str)>, opened: Option<&str>) {
        let known = self.known;
        if let Some(turn) = &mut self.turn {
            turn.goes_on = known
                && ended.is_some_and(|(wake, opener)| Some(opener) == opened && !turn.read(wake));
        }
    }

    /// Place the Session after events were lost.
    pub(super) async fn catch_up(&mut self, service: &AcpService) -> Result<(), RpcFault> {
        if let Some(turn) = &mut self.turn {
            turn.live.delivery.gap();
            turn.placed = true;
        }
        self.locate(service).await
    }

    /// Follow what the service says runs, and show what ended unseen. The
    /// Session stays to be placed until all of it is done.
    pub(super) async fn locate(&mut self, service: &AcpService) -> Result<(), RpcFault> {
        self.missed = true;
        let Some(state) = self.attached(service).await else {
            return Ok(());
        };
        let seen = self.following();
        let last = self.accounted().cloned();
        // History first: a wake in it that no longer runs has ended.
        let mut since = service.turns_since(&state, last.as_deref()).await?;
        let running = self.running(service).await?;
        let owed = self.known || self.turn.as_ref().is_some_and(|turn| turn.whole);
        self.recall(service, std::mem::take(&mut since.finished), owed);
        let by = opener(running.as_ref()).map(str::to_owned);
        // What the turn that runs has read since it was opened.
        let read = match &by {
            None => Vec::new(),
            Some(by) if last.as_ref() == Some(by) => since.inputs().cloned().collect(),
            Some(by) => match since.newer(by) {
                Some(newer) => newer,
                None => {
                    let run = service.turns_since(&state, Some(by)).await?;
                    run.inputs().filter(|_| run.met).cloned().collect()
                }
            },
        };
        let goes_on = match (&self.turn, &by) {
            (Some(turn), Some(by)) => {
                turn.woken && (turn.read(by) || read.iter().any(|input| turn.read(input)))
            }
            (Some(turn), None) => !turn.woken && running.is_some() && since.opened_none(),
            (None, _) => false,
        };
        let bounds = Bounds {
            next: by.as_deref().filter(|_| !goes_on),
            since: &since,
        };
        let ended = since
            .wakes()
            .filter(|wake| by.as_ref() != Some(wake) && !read.contains(wake))
            .map(|wake| (wake, since.opener(wake, last.as_deref())));
        if !goes_on {
            self.share(ended.clone().next_back(), last.as_deref());
            self.close(service, Some(&bounds)).await;
        } else if let Some(turn) = &mut self.turn {
            // A terminal read since was an earlier run's.
            (turn.heard, turn.failure) = (None, None);
        }
        self.recover(service, &state, ended, Some(&bounds)).await?;
        if let (None, Some(by)) = (&self.turn, &by) {
            // Its start is owed only if it was not there before this window.
            let whole = self.known || seen;
            self.open(service, state, by.clone(), true, whole).await;
            if let Some(turn) = &mut self.turn {
                turn.placed = true;
                if whole {
                    turn.live.delivery.gap();
                }
            }
        }
        if let (Some(turn), Some(by)) = (&mut self.turn, by) {
            for input in std::iter::once(&by).chain(read.iter().rev()) {
                if !turn.read(input) {
                    turn.inputs.push(input.clone());
                }
            }
            if turn.input != by {
                // It was opened by an earlier result than the one seen first.
                let gate = service.prompt_gates.get(&self.session).await;
                gate.follow(Some(by.clone()));
                turn.input = by;
            }
        }
        self.own &= !since.user;
        self.known = true;
        self.unseen = false;
        self.opening = false;
        self.first = First::Nothing;
        // One that goes on from this client's own prompt is joined as its
        // next step shows itself.
        self.passed = running.is_some() && self.turn.is_none() && !self.own;
        if self.ask_pending(service).await? {
            self.missed = false;
            self.reported = false;
        }
        Ok(())
    }

    /// A prompt of this client's takes the run: show what is still owed of
    /// the turns before it, which `rows`, history's newest, may hold unseen.
    pub(super) async fn yield_to(
        &mut self,
        service: &AcpService,
        input: &str,
        rows: &[Value],
    ) -> Result<(), RpcFault> {
        if let Some(turn) = self.turn.as_mut().filter(|_| self.missed) {
            turn.live.delivery.gap();
        }
        let own = |row: &Value| row.get("id").and_then(Value::as_str) == Some(input);
        let position = rows.iter().position(own);
        let Some(position) = position.filter(|_| self.missed || self.unseen) else {
            self.close(service, None).await;
            return Ok(());
        };
        let mut since = Since::default();
        let last = self.accounted().cloned();
        since.read(&rows[position..][1..], last.as_deref());
        let finished = std::mem::take(&mut since.finished);
        let ended = since
            .wakes()
            .map(|wake| (wake, since.opener(wake, last.as_deref())));
        self.share(ended.clone().next_back(), last.as_deref());
        self.close(service, None).await;
        self.recall(service, finished, self.known);
        match self.attached(service).await {
            Some(state) => self.recover(service, &state, ended, None).await,
            None => Ok(()),
        }
    }

    /// Show the turns of `wakes`, newest first and each with its opener, that
    /// ended while nothing was seen. Without a turn before them to place them
    /// by, they may have been shown before this window opened.
    async fn recover<'a>(
        &mut self,
        service: &AcpService,
        state: &AttachedSession,
        wakes: impl DoubleEndedIterator<Item = (&'a String, &'a str)>,
        bounds: Option<&Bounds<'_>>,
    ) -> Result<(), RpcFault> {
        // Those shown as they ran end with the last one accounted for.
        let mut owed: Vec<_> = wakes.rev().collect();
        if let Some(shown) = owed
            .iter()
            .position(|(wake, _)| Some(*wake) == self.last.as_ref())
        {
            owed.drain(..=shown);
        }
        for (wake, opener) in owed {
            let end = if self.known {
                self.show_ended(service, state, wake, bounds).await?
            } else {
                None
            };
            self.last = Some(wake.clone());
            let end = end.filter(|_| service.tells_background());
            self.notices.turn_ended(&self.session, opener, end, None);
            self.tell(service).await;
        }
        Ok(())
    }

    async fn show_ended(
        &mut self,
        service: &AcpService,
        state: &AttachedSession,
        wake: &str,
        bounds: Option<&Bounds<'_>>,
    ) -> Result<Option<End>, RpcFault> {
        // Kept until all is sent, so that nothing already sent is repeated
        // when a prompt cuts this off.
        if self.recovering.as_ref().is_none_or(|(of, _)| of != wake) {
            self.recovering = Some((wake.to_owned(), Delivery::default()));
        }
        let PromptRows::Rows(mut rows, later) = service.prompt_rows(&state.id, wake).await? else {
            return Ok(None);
        };
        if let Some(bounds) = bounds {
            bounds.cut(&mut rows, wake, &[]);
        }
        let Some((_, delivery)) = &mut self.recovering else {
            return Ok(None);
        };
        delivery.gap();
        for row in rows.iter().rev() {
            if let (Some(id), Some(text)) = (row.get("id").and_then(Value::as_str), mcp_notice(row))
            {
                service.show_notice(state, id, text, delivery).await?;
            }
        }
        let sent = service.send_owed(state, &rows, delivery).await;
        self.recovering = None;
        self.shown.insert(wake.to_owned());
        self.shown.extend(inputs(&rows));
        if let Err(fault) = sent {
            self.report(service, &fault);
        }
        let end = End::shown(&rows).unwrap_or_else(|| unanswered(later));
        Ok(Some(end))
    }
}
