//! Who the Agents hub lists: this Session's local helpers and the project's
//! StateEngine seats, each under a stable identity, with the state, decision
//! and grouping each actually reports. Nothing here is guessed: an unknown
//! team is "Ungrouped", an unreported count stays `None`.
use crate::backend::stateengine::{Seat, SeatActivity, StateEngineSnapshot};
use crate::ids::Agent;
use crate::subagents::{self, seats};
use crate::transcript::markdown::literal;
use grapt_client::wire::{PermissionWireId, SessionWireId};
use grapt_client::PermissionAsk;
use std::time::Duration;

/// A helper's identity, never its row or display name: two helpers may share
/// a name, and rows move as states change.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Key {
    Local(SessionWireId),
    Seat(String),
}

/// What a helper is doing, in the order the hub lists them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum State {
    /// Waiting on the user: an approval or a question.
    Ask,
    /// A StateEngine seat that needs attention in its own harness.
    Attention,
    Fail,
    Run,
    /// Waiting for a provider slot: no decision is needed.
    Queue,
    Idle,
    Done,
    Stop,
}

impl State {
    pub const ALL: [Self; 8] = [
        Self::Ask,
        Self::Attention,
        Self::Fail,
        Self::Run,
        Self::Queue,
        Self::Idle,
        Self::Done,
        Self::Stop,
    ];

    pub fn glyph(self) -> &'static str {
        match self {
            Self::Ask | Self::Attention => "!",
            Self::Fail => "×",
            Self::Run => "●",
            Self::Queue | Self::Idle => "○",
            Self::Done => "✓",
            Self::Stop => "–",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ask => "needs you",
            Self::Attention => "needs attention",
            Self::Fail => "failed",
            Self::Run => "running",
            Self::Queue => "queued",
            Self::Idle => "idle",
            Self::Done => "done",
            Self::Stop => "stopped",
        }
    }

    /// Something only the user can settle.
    pub fn issue(self) -> bool {
        matches!(self, Self::Ask | Self::Attention | Self::Fail)
    }

    /// Still holding work that a stop would end.
    pub fn live(self) -> bool {
        matches!(self, Self::Ask | Self::Run | Self::Queue)
    }
}

/// What the user is asked to settle, if anything.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// A permission ask, named exactly by its request. Only a live ask can
    /// be answered here.
    Approval {
        request: PermissionWireId,
        title: String,
        subtitle: String,
        live: bool,
    },
    /// A question the helper's own conversation shows.
    Question,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Member {
    pub key: Key,
    pub name: String,
    pub task: String,
    /// Real grouping: a local helper's agent definition, a seat's role.
    pub team: Option<String>,
    /// Where it runs, as far as it is known.
    pub host: String,
    pub state: State,
    /// The status as reported, for the detail view.
    pub status: String,
    pub decision: Option<Decision>,
    /// Who started it, for local helpers.
    pub parent: Option<String>,
    pub model: Option<String>,
    /// Input tokens it reported; `None` when unreported.
    pub input: Option<u64>,
    /// Output tokens it reported; `None` when unreported.
    pub output: Option<u64>,
    pub elapsed: Option<Duration>,
    /// When it last changed, for ordering results; `None` when unreported.
    pub updated_ms: Option<u64>,
    created_ms: Option<u64>,
}

impl Member {
    pub fn local(&self) -> bool {
        matches!(self.key, Key::Local(_))
    }

    /// What it waits on or last did, in one line.
    pub fn pending(&self) -> String {
        match (&self.decision, self.state) {
            (Some(Decision::Approval { title, .. }), _) => format!("Approve: {title}"),
            (Some(Decision::Question), _) => "Answer its question".into(),
            (None, State::Queue) => "Waiting for a provider slot".into(),
            (None, State::Attention) => "Needs attention in its own harness".into(),
            (None, State::Fail) => format!("Ended {}", self.status),
            (None, _) if !self.task.is_empty() => self.task.clone(),
            (None, state) => state.label().to_owned(),
        }
    }
}

/// How many members are in each state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts([usize; 8]);

impl Counts {
    pub fn of<'a>(members: impl IntoIterator<Item = &'a Member>) -> Self {
        let mut counts = Self::default();
        for member in members {
            counts.0[member.state as usize] += 1;
        }
        counts
    }

    pub fn get(&self, state: State) -> usize {
        self.0[state as usize]
    }

    pub fn total(&self) -> usize {
        self.0.iter().sum()
    }
}

/// One group of related helpers; `name` is `None` for the ungrouped.
pub struct Team<'a> {
    pub name: Option<&'a str>,
    pub members: Vec<&'a Member>,
}

impl Team<'_> {
    pub fn title(&self) -> &str {
        self.name.unwrap_or("Ungrouped")
    }

    /// Input reported across the team, and whether every member reported.
    pub fn input(&self) -> (u64, bool) {
        let sum = self.members.iter().filter_map(|m| m.input).sum();
        (sum, self.members.iter().all(|m| m.input.is_some()))
    }
}

/// The hub's helpers, issues first, each state in a stable order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Roster {
    /// The lead every local helper reports to.
    pub lead: String,
    pub members: Vec<Member>,
}

impl Roster {
    pub fn of(ui: &crate::ui::Ui) -> Self {
        Self::of_parts(&ui.session, &ui.workspace, &ui.permissions, &ui.switcher)
    }

    /// The roster from the parts it reads, so it can be built while the
    /// open modal is borrowed.
    pub fn of_parts(
        session: &crate::ui::Session,
        workspace: &crate::ui::Workspace,
        permissions: &crate::ui::Permissions,
        switcher: &crate::subagents::Switcher,
    ) -> Self {
        let lead = session.active_agent_name();
        Self::build(Sources {
            agents: &session.agents,
            stateengine: &workspace.stateengine,
            asks: &permissions.asks,
            lead_fallback: lead.as_deref(),
            elapsed: &|id| switcher.elapsed(id),
        })
    }

    pub fn build(sources: Sources<'_>) -> Self {
        let family = subagents::family(sources.agents);
        let lead = subagents::lead_name(sources.agents, sources.lead_fallback);
        let mut members: Vec<Member> = family
            .iter()
            .skip(1)
            .map(|agent| local(agent, &lead, sources.asks, sources.elapsed))
            .collect();
        let project = sources
            .stateengine
            .active_project
            .as_ref()
            .map(|project| literal(&project.name));
        members.extend(
            seats::shown(sources.stateengine)
                .iter()
                .map(|seat| seat_member(seat, project.as_deref())),
        );
        members.sort_by(|a, b| {
            (a.state, a.created_ms.is_none(), a.created_ms, &a.key).cmp(&(
                b.state,
                b.created_ms.is_none(),
                b.created_ms,
                &b.key,
            ))
        });
        Self { lead, members }
    }

    pub fn find(&self, key: &Key) -> Option<&Member> {
        self.members.iter().find(|member| &member.key == key)
    }

    /// Approvals and questions first, then seats needing attention, then failures.
    pub fn issues(&self) -> Vec<&Member> {
        self.members.iter().filter(|m| m.state.issue()).collect()
    }

    /// Helpers grouped by their real team, named teams first, then the ungrouped.
    pub fn teams(&self) -> Vec<Team<'_>> {
        let mut named: std::collections::BTreeMap<&str, Vec<&Member>> = Default::default();
        let mut ungrouped = Vec::new();
        for member in &self.members {
            match member.team.as_deref() {
                Some(team) => named.entry(team).or_default().push(member),
                None => ungrouped.push(member),
            }
        }
        let mut teams: Vec<Team<'_>> = named
            .into_iter()
            .map(|(name, members)| Team {
                name: Some(name),
                members,
            })
            .collect();
        if !ungrouped.is_empty() {
            teams.push(Team {
                name: None,
                members: ungrouped,
            });
        }
        teams
    }
}

/// What a roster is read from.
pub struct Sources<'a> {
    pub agents: &'a [Agent],
    pub stateengine: &'a StateEngineSnapshot,
    pub asks: &'a [PermissionAsk],
    pub lead_fallback: Option<&'a str>,
    pub elapsed: &'a dyn Fn(&SessionWireId) -> Option<Duration>,
}

fn local(
    agent: &Agent,
    lead: &str,
    asks: &[PermissionAsk],
    elapsed: &dyn Fn(&SessionWireId) -> Option<Duration>,
) -> Member {
    let ask = asks
        .iter()
        .filter(|ask| ask.session_id == agent.row.id)
        .max_by_key(|ask| ask.live);
    let status = agent.status.as_str();
    let (state, decision) = if let Some(ask) = ask {
        (
            State::Ask,
            Some(Decision::Approval {
                request: ask.request_id.clone(),
                title: literal(&ask.title).replace('\n', " "),
                subtitle: literal(&ask.subtitle).replace('\n', " "),
                live: ask.live,
            }),
        )
    } else if status == "waiting for question" {
        (State::Ask, Some(Decision::Question))
    } else if subagents::waiting(status) {
        (State::Queue, None)
    } else if status == "failed" {
        (State::Fail, None)
    } else if status == "interrupted" {
        (State::Stop, None)
    } else if subagents::done(status) {
        (State::Done, None)
    } else if subagents::running(status) {
        // An ask the client no longer holds is no decision to show.
        (State::Run, None)
    } else {
        (State::Idle, None)
    };
    Member {
        key: Key::Local(agent.row.id.clone()),
        name: subagents::helper_name(agent),
        task: subagents::helper_task(agent),
        team: agent
            .row
            .detail
            .agent
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty() && !name.eq_ignore_ascii_case("default"))
            .map(|name| literal(name).replace('\n', " ")),
        host: "this service".into(),
        state,
        status: status.to_owned(),
        decision,
        parent: Some(lead.to_owned()),
        model: agent.row.detail.model.clone(),
        input: agent.row.detail.context_tokens,
        output: None,
        elapsed: elapsed(&agent.row.id),
        updated_ms: agent.row.detail.updated_ms,
        created_ms: agent.row.detail.created_ms,
    }
}

fn seat_member(seat: &Seat, project: Option<&str>) -> Member {
    let state = match seat.activity {
        SeatActivity::Working | SeatActivity::Starting | SeatActivity::Unknown => State::Run,
        SeatActivity::Attention => State::Attention,
        SeatActivity::Idle => State::Idle,
        SeatActivity::Stopping | SeatActivity::Stopped => State::Stop,
    };
    let role = seat
        .role
        .as_deref()
        .map(|role| literal(role).replace('\n', " "));
    Member {
        key: Key::Seat(seat.id.clone()),
        name: literal(&seat.name).replace('\n', " "),
        task: role.clone().unwrap_or_default(),
        team: role.map(|role| match project {
            Some(project) => format!("{project} · {role}"),
            None => role,
        }),
        host: format!("StateEngine seat · {}", literal(&seat.provider)),
        state,
        status: seat.activity.label().to_owned(),
        decision: None,
        parent: None,
        model: seat.model.clone(),
        input: None,
        output: None,
        elapsed: None,
        updated_ms: None,
        created_ms: None,
    }
}
