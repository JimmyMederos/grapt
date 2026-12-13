//! The Agents hub: Prime, Teams, All, Needs attention and one helper's
//! detail, over this Session's local helpers and the project's StateEngine
//! seats. Selection, decisions and confirmations name a helper by its
//! identity, never by its row, so a roster that moves underneath never sends
//! an action to a different helper.
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use grapt_client::wire::{PermissionReplyChoice, PermissionWireId, SessionWireId};
use roster::{Decision, Key, Member, Roster, State};
use std::collections::BTreeMap;

mod draw;
pub mod roster;

/// Prime lists helpers by name while there are at most this many.
pub const FIT: usize = 8;

/// The views the hub moves between; a helper's detail sits over any of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    Prime,
    Teams,
    All,
    Attention,
}

impl View {
    const TABS: [Self; 3] = [Self::Prime, Self::Teams, Self::All];
}

/// The status filter of All.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Filter {
    #[default]
    Everyone,
    Running,
    Attention,
    Queued,
    Failed,
    Finished,
}

impl Filter {
    const ORDER: [Self; 6] = [
        Self::Everyone,
        Self::Running,
        Self::Attention,
        Self::Queued,
        Self::Failed,
        Self::Finished,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Everyone => "All",
            Self::Running => "Running",
            Self::Attention => "Needs attention",
            Self::Queued => "Queued",
            Self::Failed => "Failed",
            Self::Finished => "Done/Stopped",
        }
    }

    pub fn keeps(self, state: State) -> bool {
        match self {
            Self::Everyone => true,
            Self::Running => state == State::Run,
            Self::Attention => state.issue(),
            Self::Queued => state == State::Queue,
            Self::Failed => state == State::Fail,
            Self::Finished => matches!(state, State::Done | State::Stop | State::Idle),
        }
    }

    fn step(self, forward: bool) -> Self {
        let at = Self::ORDER.iter().position(|f| *f == self).unwrap_or(0);
        let len = Self::ORDER.len();
        Self::ORDER[if forward {
            (at + 1) % len
        } else {
            (at + len - 1) % len
        }]
    }
}

/// What All shows, kept while a detail is open so returning restores it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ListState {
    pub query: String,
    pub searching: bool,
    pub filter: Filter,
    /// A team filter: `Some(None)` is the ungrouped.
    pub team: Option<Option<String>>,
    /// The chosen helper, by identity.
    pub selected: Option<Key>,
    /// Where the chosen helper sat, to stay near it if it leaves the list.
    at: usize,
    pub top: usize,
    /// Rows the last draw showed, for paging.
    pub page: usize,
}

/// What a key asks of the interface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Kept,
    Close,
    Act(Act),
}

/// An action on exactly one helper. Each is checked again against the live
/// roster when performed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
    /// Leave the hub for its conversation.
    Open(Key),
    Reply {
        session: SessionWireId,
        request: PermissionWireId,
        choice: PermissionReplyChoice,
    },
    Stop(Key),
}

/// An action waiting for its confirming key, with the exact words it showed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Confirm {
    pub act: Act,
    pub key: Key,
    pub prompt: String,
}

/// State changes seen since the hub opened, coalesced into counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Burst {
    pub completed: usize,
    pub failed: usize,
    pub started: usize,
}

#[derive(Debug, Default)]
pub struct Pane {
    pub view: Option<View>,
    /// The helper whose detail is open, over `view`.
    pub detail: Option<Key>,
    /// Where the hub came from, for Esc.
    back: Vec<View>,
    pub list: ListState,
    pub teams: Option<Option<String>>,
    pub attention: Option<Key>,
    pub prime: Option<Key>,
    pub confirm: Option<Confirm>,
    pub notice: Option<String>,
    seen: Option<BTreeMap<Key, State>>,
    pub burst: Burst,
    pub roster: Roster,
}

impl Pane {
    pub fn at(view: View) -> Self {
        Self {
            view: Some(view),
            ..Self::default()
        }
    }

    pub fn view(&self) -> View {
        self.view.unwrap_or(View::Prime)
    }

    /// Take the live roster: coalesce what changed since the last one, and
    /// drop a confirmation whose helper left or whose decision moved on.
    pub fn refresh(&mut self, roster: Roster) {
        let now: BTreeMap<Key, State> = roster
            .members
            .iter()
            .map(|member| (member.key.clone(), member.state))
            .collect();
        if let Some(seen) = &self.seen {
            for (key, state) in &now {
                let before = seen.get(key).copied();
                if before == Some(*state) {
                    continue;
                }
                match state {
                    State::Done => self.burst.completed += 1,
                    State::Fail => self.burst.failed += 1,
                    State::Run if before.is_none_or(|was| was == State::Queue) => {
                        self.burst.started += 1
                    }
                    _ => {}
                }
            }
        }
        self.seen = Some(now);
        self.roster = roster;
        if let Some(confirm) = &self.confirm {
            if !self.still(confirm) {
                let name = self
                    .roster
                    .find(&confirm.key)
                    .map_or_else(|| "That helper".to_owned(), |m| m.name.clone());
                self.notice = Some(format!(
                    "{name} changed before you confirmed; nothing was sent."
                ));
                self.confirm = None;
            }
        }
    }

    /// Whether a confirmation's action still fits its helper as it is now.
    fn still(&self, confirm: &Confirm) -> bool {
        let Some(member) = self.roster.find(&confirm.key) else {
            return false;
        };
        match &confirm.act {
            Act::Reply { request, .. } => matches!(
                &member.decision,
                Some(Decision::Approval { request: now, live: true, .. }) if now == request
            ),
            Act::Stop(_) => stoppable(member),
            Act::Open(_) => true,
        }
    }

    /// The members All lists, in order.
    pub fn listed(&self) -> Vec<&Member> {
        let words: Vec<String> = self
            .list
            .query
            .to_lowercase()
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        self.roster
            .members
            .iter()
            .filter(|member| self.list.filter.keeps(member.state))
            .filter(|member| {
                self.list
                    .team
                    .as_ref()
                    .is_none_or(|team| member.team.as_ref() == team.as_ref())
            })
            .filter(|member| {
                let text = format!(
                    "{} {} {} {} {}",
                    member.name,
                    member.team.as_deref().unwrap_or("ungrouped"),
                    member.task,
                    member.host,
                    member.state.label()
                )
                .to_lowercase();
                words.iter().all(|word| text.contains(word))
            })
            .collect()
    }

    /// Where the chosen helper is listed, re-found by identity. A chosen
    /// helper that left the list gives way to its neighbour.
    pub fn chosen(&mut self) -> Option<usize> {
        let (found, len) = {
            let listed = self.listed();
            let found = self
                .list
                .selected
                .as_ref()
                .and_then(|key| listed.iter().position(|m| &m.key == key));
            (
                found.map(|at| (at, None)).or_else(|| {
                    (!listed.is_empty()).then(|| {
                        let at = self.list.at.min(listed.len() - 1);
                        (at, Some(listed[at].key.clone()))
                    })
                }),
                listed.len(),
            )
        };
        let (at, moved) = found?;
        if let Some(key) = moved {
            self.list.selected = Some(key);
        }
        self.list.at = at;
        (len > 0).then_some(at)
    }

    fn choose(&mut self, at: usize) {
        let key = self.listed().get(at).map(|m| m.key.clone());
        if let Some(key) = key {
            self.list.selected = Some(key);
            self.list.at = at;
        }
    }

    fn go(&mut self, view: View) {
        if self.view() != view {
            self.back.push(self.view());
        }
        self.view = Some(view);
        self.detail = None;
        self.confirm = None;
    }

    fn open(&mut self, key: Key) {
        self.detail = Some(key);
        self.confirm = None;
        self.notice = None;
    }

    pub fn key(&mut self, key: KeyEvent) -> Outcome {
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if self.confirm.is_some() {
            return self.confirm_key(key.code);
        }
        if self.view() == View::All && self.list.searching && self.detail.is_none() {
            return self.search_key(key.code, plain);
        }
        match key.code {
            KeyCode::Esc => return self.escape(),
            KeyCode::Char('!') if plain => {
                self.attention = None;
                self.go(View::Attention);
            }
            KeyCode::Char('/') if plain => {
                self.go(View::All);
                self.list.searching = true;
            }
            KeyCode::Char('p') if plain => {
                self.back.clear();
                self.view = Some(View::Prime);
                self.detail = None;
            }
            _ if self.detail.is_some() => return self.detail_key(key.code, plain),
            KeyCode::Left | KeyCode::Right if self.view() != View::Attention => {
                let at = View::TABS
                    .iter()
                    .position(|v| *v == self.view())
                    .unwrap_or(0);
                let next = if key.code == KeyCode::Right {
                    (at + 1) % View::TABS.len()
                } else {
                    (at + View::TABS.len() - 1) % View::TABS.len()
                };
                self.back.clear();
                self.view = Some(View::TABS[next]);
            }
            code => self.view_key(code, plain),
        }
        Outcome::Kept
    }

    fn escape(&mut self) -> Outcome {
        if self.detail.take().is_some() {
            return Outcome::Kept;
        }
        if self.view() == View::All
            && (self.list.filter != Filter::Everyone
                || self.list.team.is_some()
                || !self.list.query.is_empty())
        {
            self.list.filter = Filter::Everyone;
            self.list.team = None;
            self.list.query.clear();
            return Outcome::Kept;
        }
        match self.back.pop() {
            Some(view) => self.view = Some(view),
            None if self.view() == View::Prime => return Outcome::Close,
            None => self.view = Some(View::Prime),
        }
        Outcome::Kept
    }

    fn search_key(&mut self, code: KeyCode, plain: bool) -> Outcome {
        match code {
            KeyCode::Esc if !self.list.query.is_empty() => self.list.query.clear(),
            KeyCode::Esc | KeyCode::Enter | KeyCode::Down | KeyCode::Up => {
                self.list.searching = false;
            }
            KeyCode::Backspace => {
                self.list.query.pop();
            }
            KeyCode::Char(ch) if plain && self.list.query.chars().count() < 64 => {
                self.list.query.push(ch)
            }
            _ => {}
        }
        Outcome::Kept
    }

    fn view_key(&mut self, code: KeyCode, plain: bool) {
        match self.view() {
            View::All => self.all_key(code, plain),
            View::Teams => self.teams_key(code),
            View::Attention => {
                let issues: Vec<Key> = self.roster.issues().iter().map(|m| m.key.clone()).collect();
                self.attention = pick(&issues, self.attention.as_ref(), code);
                if code == KeyCode::Enter {
                    if let Some(key) = self.attention.clone().or_else(|| issues.first().cloned()) {
                        self.open(key);
                    }
                }
            }
            View::Prime => {
                let rows: Vec<Key> = if self.roster.members.len() <= FIT {
                    self.roster.members.iter().map(|m| m.key.clone()).collect()
                } else {
                    self.roster.issues().iter().map(|m| m.key.clone()).collect()
                };
                self.prime = pick(&rows, self.prime.as_ref(), code);
                if code == KeyCode::Enter {
                    if let Some(key) = self.prime.clone().or_else(|| rows.first().cloned()) {
                        self.open(key);
                    }
                }
            }
        }
    }

    fn all_key(&mut self, code: KeyCode, plain: bool) {
        let len = self.listed().len();
        let at = self.chosen().unwrap_or(0);
        let page = self.list.page.max(1);
        let last = len.saturating_sub(1);
        match code {
            KeyCode::Up => self.choose(at.saturating_sub(1)),
            KeyCode::Down => self.choose((at + 1).min(last)),
            KeyCode::PageUp => self.choose(at.saturating_sub(page)),
            KeyCode::PageDown => self.choose((at + page).min(last)),
            KeyCode::Home => self.choose(0),
            KeyCode::End => self.choose(last),
            KeyCode::Tab | KeyCode::BackTab => {
                self.list.filter = self.list.filter.step(code == KeyCode::Tab);
            }
            KeyCode::Enter => {
                if let Some(key) = self.list.selected.clone().filter(|_| len > 0) {
                    self.open(key);
                }
            }
            KeyCode::Char('x') if plain => {
                if let Some(key) = self.list.selected.clone() {
                    self.arm_stop(&key);
                }
            }
            _ => {}
        }
    }

    fn teams_key(&mut self, code: KeyCode) {
        let names: Vec<Option<String>> = self
            .roster
            .teams()
            .iter()
            .map(|team| team.name.map(str::to_owned))
            .collect();
        let at = self
            .teams
            .as_ref()
            .and_then(|team| names.iter().position(|name| name == team))
            .unwrap_or(0);
        let last = names.len().saturating_sub(1);
        let next = match code {
            KeyCode::Up => at.saturating_sub(1),
            KeyCode::Down => (at + 1).min(last),
            _ => at,
        };
        self.teams = names.get(next).cloned();
        if code == KeyCode::Enter {
            if let Some(team) = names.get(at).cloned() {
                self.list.team = Some(team);
                self.list.filter = Filter::Everyone;
                self.list.selected = None;
                self.list.at = 0;
                self.go(View::All);
            }
        }
    }

    fn detail_key(&mut self, code: KeyCode, plain: bool) -> Outcome {
        let Some(key) = self.detail.clone() else {
            return Outcome::Kept;
        };
        match code {
            KeyCode::Enter => {
                return match self.roster.find(&key) {
                    Some(_) => Outcome::Act(Act::Open(key)),
                    None => {
                        self.notice = Some(gone());
                        Outcome::Kept
                    }
                }
            }
            KeyCode::Char('n') if plain => self.next_issue(&key),
            KeyCode::Char('x') if plain => self.arm_stop(&key),
            KeyCode::Char(choice @ ('a' | 'd')) if plain => self.arm_reply(&key, choice == 'a'),
            _ => {}
        }
        Outcome::Kept
    }

    /// The issue after `from` in the whole queue, wrapping; from a helper
    /// that is no issue, the first.
    fn next_issue(&mut self, from: &Key) {
        let issues: Vec<Key> = self.roster.issues().iter().map(|m| m.key.clone()).collect();
        let Some(first) = issues.first() else {
            self.notice = Some("No open decisions or failures.".into());
            return;
        };
        let next = issues
            .iter()
            .position(|key| key == from)
            .and_then(|at| issues.get((at + 1) % issues.len()))
            .unwrap_or(first)
            .clone();
        self.attention = Some(next.clone());
        if let Some(at) = self.listed().iter().position(|m| m.key == next) {
            self.list.selected = Some(next.clone());
            self.list.at = at;
        }
        self.open(next);
    }

    fn arm_stop(&mut self, key: &Key) {
        let Some(member) = self.roster.find(key) else {
            self.notice = Some(gone());
            return;
        };
        if !stoppable(member) {
            self.notice = Some(format!("{} is not running.", member.name));
            return;
        }
        self.confirm = Some(Confirm {
            act: Act::Stop(key.clone()),
            key: key.clone(),
            prompt: format!(
                "Stop {} on {}? y stop · esc keep it",
                member.name, member.host
            ),
        });
    }

    fn arm_reply(&mut self, key: &Key, allow: bool) {
        let Some(member) = self.roster.find(key) else {
            self.notice = Some(gone());
            return;
        };
        let (
            Key::Local(session),
            Some(Decision::Approval {
                request,
                title,
                live,
                ..
            }),
        ) = (key, &member.decision)
        else {
            self.notice = Some(if member.local() {
                format!("{} has no approval waiting.", member.name)
            } else {
                format!(
                    "{} answers approvals in its own harness; open it to respond.",
                    member.name
                )
            });
            return;
        };
        if !live {
            self.notice = Some(format!("{}'s request is no longer pending.", member.name));
            return;
        }
        let (choice, verb) = if allow {
            (PermissionReplyChoice::Once, "Allow once")
        } else {
            (PermissionReplyChoice::Reject, "Deny")
        };
        self.confirm = Some(Confirm {
            act: Act::Reply {
                session: session.clone(),
                request: request.clone(),
                choice,
            },
            key: key.clone(),
            prompt: format!(
                "{verb} for {} on {}: {title}? y confirm · esc cancel",
                member.name, member.host
            ),
        });
    }

    fn confirm_key(&mut self, code: KeyCode) -> Outcome {
        match code {
            KeyCode::Char('y') | KeyCode::Enter => match self.confirm.take() {
                Some(confirm) if self.still(&confirm) => Outcome::Act(confirm.act),
                Some(_) => {
                    self.notice = Some("That helper changed; nothing was sent.".into());
                    Outcome::Kept
                }
                None => Outcome::Kept,
            },
            _ => {
                self.confirm = None;
                self.notice = Some("Cancelled; nothing was sent.".into());
                Outcome::Kept
            }
        }
    }
}

/// A local helper stops while it holds work; a seat while it holds a live
/// session, idle included.
pub fn stoppable(member: &Member) -> bool {
    member.state.live() || !member.local() && member.state == State::Idle
}

fn gone() -> String {
    "This helper is no longer listed: it stopped reporting or was removed. Nothing will be sent."
        .into()
}

/// Who the composer sends to now: a viewed seat or helper, else the lead.
/// A viewed seat is named by the view itself, whatever the title says.
pub fn recipient(session: &crate::ui::Session, workspace: &crate::ui::Workspace) -> String {
    if let Some(seat) = workspace.viewed_seat() {
        return seat.to_owned();
    }
    let active = session.active_agent_name();
    if let Some((helper, _)) = crate::subagents::viewing_helper(&session.agents, active.as_deref())
    {
        return helper;
    }
    crate::subagents::lead_name(&session.agents, active.as_deref())
}

/// Move a selection by identity through `rows` with ↑↓.
fn pick(rows: &[Key], selected: Option<&Key>, code: KeyCode) -> Option<Key> {
    let at = selected.and_then(|key| rows.iter().position(|row| row == key));
    let next = match (code, at) {
        (KeyCode::Up, Some(at)) => at.saturating_sub(1),
        (KeyCode::Down, Some(at)) => (at + 1).min(rows.len().saturating_sub(1)),
        (_, Some(at)) => at,
        (_, None) => 0,
    };
    rows.get(next).cloned()
}

#[cfg(test)]
mod scale_tests;
#[cfg(test)]
mod tests;
