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
use serde_json::Value;

use super::{asking_input, First, Follower};
use crate::acp::delivery::Delivery;
use crate::acp::events::records::{
    mcp_notice, newest_history, opens_turn, remote, MAX_SETTLE_PAGES,
};
use crate::acp::prompt_rows::PromptRows;
use crate::acp::session_state::AttachedSession;
use crate::acp::window::Follow as _;
use crate::acp::{AcpService, RpcFault};

/// What opened turns after the last one accounted for.
#[derive(Default)]
struct Since {
    /// Its wakes, newest first.
    wakes: Vec<String>,
    /// Whether a user's input came as well: the wakes are those after it.
    user: bool,
}

impl Since {
    /// Take `rows`, newest first; whether nothing older matters. With no
    /// `last` to look for, only the newest opener does.
    fn read(&mut self, rows: &[Value], last: Option<&str>) -> bool {
        for row in rows.iter().filter(|row| opens_turn(row)) {
            let id = row.get("id").and_then(Value::as_str);
            if id.is_some() && id == last {
                return true;
            }
            if row.get("type").and_then(Value::as_str) == Some("user") {
                self.user = true;
                return true;
            }
            self.wakes.extend(id.map(str::to_owned));
            if last.is_none() {
                return true;
            }
        }
        false
    }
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
                Ok(!since.user && since.wakes.is_empty())
            }
        }
    }

    /// Ask the client what the followed turn already waits for. False when
    /// that turn is no longer the one that runs.
    async fn ask_pending(&mut self, service: &AcpService) -> Result<bool, RpcFault> {
        let Some(turn) = &self.turn else {
            return Ok(true);
        };
        let pending: Vec<_> = service
            .pending_requests(&turn.state)
            .await?
            .into_iter()
            .filter(|(id, data)| !turn.asked.contains(id) && asking_input(data).is_some())
            .collect();
        if pending.is_empty() {
            return Ok(true);
        }
        if !self.still_followed(service).await? {
            return Ok(false);
        }
        for (request, data) in pending {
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
            let nothing = !since.user && since.wakes.is_empty();
            if let Some(last) = self.last.clone().filter(|_| self.own && nothing) {
                self.open(service, state, last, false, false).await;
                self.missed = !self.ask_pending(service).await?;
                return Ok(());
            }
            self.last = since.wakes.into_iter().next().or(self.last.take());
            self.own = false;
            self.known = true;
        }
        self.passed = true;
        self.missed = false;
        Ok(())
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
        // History first: a wake in it that no longer runs has ended.
        let since = service.turns_since(&state, self.last.as_deref()).await?;
        let running = self.running(service).await?;
        let by = opener(running.as_ref()).map(str::to_owned);
        let goes_on = match (&self.turn, &by) {
            (Some(turn), Some(by)) => turn.woken && turn.read(by),
            (Some(turn), None) => {
                !turn.woken && running.is_some() && !since.user && since.wakes.is_empty()
            }
            (None, _) => false,
        };
        if !goes_on {
            self.close(service).await;
        }
        // Wakes newer than the one that opened the turn joined it.
        let wakes = since.wakes;
        let opened = by
            .as_ref()
            .and_then(|by| wakes.iter().position(|wake| wake == by));
        let (joined, ended) = wakes.split_at(opened.unwrap_or(0));
        let ended = ended.iter().skip(usize::from(opened.is_some()));
        self.recover(service, &state, ended).await?;
        if let (None, Some(by)) = (&self.turn, by) {
            // Its start is owed only if it was not there before this window.
            let whole = self.known || seen;
            self.open(service, state, by, true, whole).await;
            if let Some(turn) = &mut self.turn {
                turn.placed = true;
                if whole {
                    turn.live.delivery.gap();
                }
            }
        }
        if let Some(turn) = &mut self.turn {
            for wake in joined.iter().rev() {
                if !turn.read(wake) {
                    turn.inputs.push(wake.clone());
                }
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
        self.close(service).await;
        if !(self.missed || self.unseen) {
            return Ok(());
        }
        let own = |row: &Value| row.get("id").and_then(Value::as_str) == Some(input);
        let Some(position) = rows.iter().position(own) else {
            return Ok(());
        };
        let mut since = Since::default();
        since.read(&rows[position..][1..], self.last.as_deref());
        match self.attached(service).await {
            Some(state) if !since.wakes.is_empty() => {
                self.recover(service, &state, since.wakes.iter()).await
            }
            Some(_) | None => Ok(()),
        }
    }

    /// Show the turns that `wakes`, newest first, opened and that ended while
    /// nothing was seen. Without a turn before them to place them by, they may
    /// have been shown before this window opened.
    async fn recover<'a>(
        &mut self,
        service: &AcpService,
        state: &AttachedSession,
        wakes: impl DoubleEndedIterator<Item = &'a String>,
    ) -> Result<(), RpcFault> {
        // Those shown as they ran end with the last one accounted for.
        let mut owed: Vec<_> = wakes.rev().collect();
        if let Some(shown) = owed
            .iter()
            .position(|wake| Some(*wake) == self.last.as_ref())
        {
            owed.drain(..=shown);
        }
        for wake in owed {
            if self.known {
                self.show_ended(service, state, wake).await?;
            }
            self.last = Some(wake.clone());
        }
        Ok(())
    }

    async fn show_ended(
        &mut self,
        service: &AcpService,
        state: &AttachedSession,
        wake: &str,
    ) -> Result<(), RpcFault> {
        // Kept until all is sent, so that nothing already sent is repeated
        // when a prompt cuts this off.
        if self.recovering.as_ref().is_none_or(|(of, _)| of != wake) {
            self.recovering = Some((wake.to_owned(), Delivery::default()));
        }
        let PromptRows::Rows(rows, _) = service.prompt_rows(state, wake).await? else {
            return Ok(());
        };
        let Some((_, delivery)) = &mut self.recovering else {
            return Ok(());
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
        if let Err(fault) = sent {
            self.report(service, &fault);
        }
        Ok(())
    }
}
