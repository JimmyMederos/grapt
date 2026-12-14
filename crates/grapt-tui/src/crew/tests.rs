use super::roster::{Decision, Key, Roster, Sources, State};
use super::{Act, Filter, Outcome, Pane, View};
use crate::backend::stateengine::{ProjectRow, Seat, SeatActivity, StateEngineSnapshot};
use crate::backend::Command;
use crate::ids::Agent;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use grapt_client::wire::{permission_id, session_id, SessionDetail};
use grapt_client::{PermissionAsk, SessionSummary};
use ratatui::{backend::TestBackend, Terminal};

pub(super) type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

/// A lead with helpers, the project's seats, and the client's asks.
pub(super) struct World {
    pub agents: Vec<Agent>,
    pub stateengine: StateEngineSnapshot,
    pub asks: Vec<PermissionAsk>,
}

impl World {
    pub fn new() -> Result<Self> {
        let mut world = Self {
            agents: Vec::new(),
            stateengine: StateEngineSnapshot {
                available: true,
                projects: Vec::new(),
                active_project: Some(ProjectRow {
                    id: "prj_app".into(),
                    name: "app".into(),
                    root: None,
                    agents_running: None,
                    owner_unread: None,
                    errors: 0,
                }),
                seats: Vec::new(),
                own_seat: None,
                seat_view: None,
                sent: Vec::new(),
            },
            asks: Vec::new(),
        };
        world
            .agents
            .push(agent("ses_lead", "Lead work", None, "idle", 0)?);
        if let Some(lead) = world.agents.first_mut() {
            lead.current = true;
        }
        Ok(world)
    }

    /// A helper of the lead; `title` is its name, then its task.
    pub fn helper(&mut self, id: &str, title: &str, status: &str, created: u64) -> Result {
        let lead = session_id("ses_lead")?;
        self.agents
            .push(agent(id, title, Some(lead), status, created)?);
        Ok(())
    }

    pub fn status(&mut self, id: &str, status: &str) -> Result {
        let id = session_id(id)?;
        for agent in &mut self.agents {
            if agent.row.id == id {
                agent.status = status.into();
            }
        }
        Ok(())
    }

    pub fn seat(&mut self, id: &str, name: &str, role: Option<&str>, activity: SeatActivity) {
        self.stateengine.seats.push(Seat {
            id: id.into(),
            name: name.into(),
            role: role.map(str::to_owned),
            provider: "codex".into(),
            model: None,
            activity,
        });
    }

    pub fn ask(&mut self, session: &str, request: &str, title: &str) -> Result {
        self.asks.push(PermissionAsk {
            session_id: session_id(session)?,
            request_id: permission_id(request)?,
            title: title.into(),
            subtitle: "tool shell".into(),
            live: true,
            allow_always: false,
            call: None,
            preview: None,
        });
        Ok(())
    }

    pub fn roster(&self) -> Roster {
        Roster::build(Sources {
            agents: &self.agents,
            stateengine: &self.stateengine,
            asks: &self.asks,
            lead_fallback: None,
            elapsed: &|_| None,
        })
    }

    pub fn ui(&self) -> crate::ui::Ui {
        let mut ui = crate::ui::Ui::new(false);
        ui.session.edit().agents = self.agents.clone();
        ui.workspace.edit().stateengine = self.stateengine.clone();
        ui.permissions.edit().asks = self.asks.clone();
        ui
    }
}

pub(super) fn agent(
    id: &str,
    title: &str,
    parent: Option<grapt_client::wire::SessionWireId>,
    status: &str,
    created: u64,
) -> Result<Agent> {
    Ok(Agent {
        display_name: None,
        context: Default::default(),
        row: SessionSummary {
            id: session_id(id)?,
            title: title.into(),
            parent,
            detail: SessionDetail {
                agent: Some("reviewers".into()),
                context_tokens: Some(1000),
                created_ms: Some(created),
                ..Default::default()
            },
        },
        status: status.into(),
        current: false,
    })
}

pub(super) fn press(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

pub(super) fn local(id: &str) -> Result<Key> {
    Ok(Key::Local(session_id(id)?))
}

/// The pane's chosen helper in All.
fn selected(pane: &mut Pane) -> Option<Key> {
    let at = pane.chosen()?;
    pane.listed().get(at).map(|member| member.key.clone())
}

pub(super) fn screen(pane: &mut Pane, width: u16, height: u16) -> Result<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height))?;
    let palette = crate::ui::Ui::new(false).palette;
    terminal.draw(|frame| pane.draw(frame, frame.area(), "Prime", palette))?;
    Ok(crate::test_support::screen(&terminal))
}

#[test]
fn selection_follows_the_helper_not_its_row_through_reorder_insert_and_remove() -> Result {
    let mut world = World::new()?;
    // Three helpers share one display name.
    for (n, id) in ["ses_a", "ses_b", "ses_c"].iter().enumerate() {
        world.helper(id, "fixer Fix the parser", "running", n as u64 + 1)?;
    }
    let mut pane = Pane::at(View::All);
    pane.refresh(world.roster());
    assert_eq!(pane.key(press(KeyCode::Down)), Outcome::Kept);
    assert_eq!(selected(&mut pane), Some(local("ses_b")?));

    // A finishes and sorts below B, then a new helper sorts above it: B's
    // row changes each time, and the choice stays on B.
    world.status("ses_a", "completed")?;
    pane.refresh(world.roster());
    assert_eq!(selected(&mut pane), Some(local("ses_b")?));
    assert_eq!(pane.chosen(), Some(0));
    world.helper("ses_new", "fixer Fix the parser", "running", 0)?;
    pane.refresh(world.roster());
    assert_eq!(selected(&mut pane), Some(local("ses_b")?));
    assert_eq!(pane.chosen(), Some(1), "B now sits after the newcomer");

    // B's detail opens on B, by identity.
    pane.key(press(KeyCode::Enter));
    assert_eq!(pane.detail, Some(local("ses_b")?));
    pane.key(press(KeyCode::Esc));

    // B leaves: the neighbour in its place is chosen, never a stale B.
    world
        .agents
        .retain(|agent| Some(agent.row.id.clone()) != session_id("ses_b").ok());
    pane.refresh(world.roster());
    assert_eq!(selected(&mut pane), Some(local("ses_c")?));
    Ok(())
}

#[test]
fn an_approval_confirms_its_exact_request_and_a_stale_one_sends_nothing() -> Result {
    let mut world = World::new()?;
    world.helper("ses_a", "fixer One", "waiting for permission", 1)?;
    world.helper("ses_b", "fixer Two", "waiting for permission", 2)?;
    world.ask("ses_a", "per_a", "rm build")?;
    world.ask("ses_b", "per_b", "git push")?;
    let mut pane = Pane::at(View::All);
    pane.refresh(world.roster());
    pane.key(press(KeyCode::Down));
    pane.key(press(KeyCode::Enter));
    assert_eq!(pane.detail, Some(local("ses_b")?));
    pane.key(press(KeyCode::Char('a')));
    let prompt = pane.confirm.as_ref().map(|c| c.prompt.clone());
    assert_eq!(
        prompt.as_deref(),
        Some("Allow once for fixer on this service: git push? y confirm · esc cancel")
    );
    assert_eq!(
        pane.key(press(KeyCode::Char('y'))),
        Outcome::Act(Act::Reply {
            session: session_id("ses_b")?,
            request: permission_id("per_b")?,
            choice: grapt_client::wire::PermissionReplyChoice::Once,
        })
    );

    // The request moves on while the confirmation is open: nothing is sent.
    pane.key(press(KeyCode::Char('d')));
    assert!(pane.confirm.is_some());
    world
        .asks
        .retain(|ask| Some(ask.request_id.clone()) != permission_id("per_b").ok());
    world.ask("ses_b", "per_b2", "git push --force")?;
    pane.refresh(world.roster());
    assert!(pane.confirm.is_none());
    assert_eq!(pane.key(press(KeyCode::Char('y'))), Outcome::Kept);
    assert!(pane
        .notice
        .as_deref()
        .is_some_and(|notice| notice.contains("nothing was sent")));

    // The helper vanishes while confirming: still nothing, and the detail says so.
    pane.key(press(KeyCode::Char('a')));
    world
        .agents
        .retain(|agent| Some(agent.row.id.clone()) != session_id("ses_b").ok());
    world
        .asks
        .retain(|ask| Some(ask.session_id.clone()) != session_id("ses_b").ok());
    pane.refresh(world.roster());
    assert_eq!(pane.key(press(KeyCode::Enter)), Outcome::Kept);
    assert_eq!(
        pane.detail,
        Some(local("ses_b")?),
        "never moved to fixer One"
    );
    assert!(screen(&mut pane, 100, 24)?.contains("This helper is no longer listed."));
    Ok(())
}

#[test]
fn next_issue_visits_the_whole_queue_and_then_wraps() -> Result {
    let mut world = World::new()?;
    world.helper("ses_ask1", "one Ask", "waiting for permission", 1)?;
    world.helper("ses_ask2", "two Ask", "waiting for permission", 2)?;
    world.helper("ses_q", "three Asks", "waiting for question", 3)?;
    world.helper("ses_f1", "four Broke", "failed", 4)?;
    world.helper("ses_f2", "five Broke", "failed", 5)?;
    world.helper("ses_run", "six Busy", "running", 6)?;
    world.helper("ses_slot", "seven Wait", "waiting for provider slot", 7)?;
    world.ask("ses_ask1", "per_1", "write")?;
    world.ask("ses_ask2", "per_2", "write")?;
    world.seat("ag_x", "planner", None, SeatActivity::Attention);
    let mut pane = Pane::at(View::Prime);
    pane.refresh(world.roster());
    let issues: Vec<Key> = pane.roster.issues().iter().map(|m| m.key.clone()).collect();
    assert_eq!(issues.len(), 6, "a provider-slot wait is no issue");

    pane.key(press(KeyCode::Char('!')));
    pane.key(press(KeyCode::Enter));
    let mut seen = vec![pane.detail.clone().ok_or("an issue opened")?];
    for _ in 1..issues.len() {
        pane.key(press(KeyCode::Char('n')));
        seen.push(pane.detail.clone().ok_or("an issue opened")?);
    }
    assert_eq!(seen, issues, "every issue, once, in queue order");
    pane.key(press(KeyCode::Char('n')));
    assert_eq!(pane.detail.as_ref(), issues.first(), "then it wraps");
    Ok(())
}

#[test]
fn controls_follow_what_each_target_supports() -> Result {
    let mut world = World::new()?;
    world.helper("ses_q", "asker Question", "waiting for question", 1)?;
    world.helper("ses_idle", "rester Idle", "idle", 2)?;
    world.seat("ag_attn", "planner", None, SeatActivity::Attention);
    world.seat("ag_idle", "sleeper", None, SeatActivity::Idle);
    world.seat("ag_off", "retired", None, SeatActivity::Stopped);
    let roster = world.roster();
    let stoppable = |key: Key| roster.find(&key).is_some_and(super::stoppable);
    assert!(
        stoppable(local("ses_q")?),
        "a waiting helper still holds work"
    );
    assert!(
        !stoppable(local("ses_idle")?),
        "an idle helper has nothing to stop"
    );
    assert!(
        stoppable(Key::Seat("ag_idle".into())),
        "an idle seat holds a session"
    );
    assert!(!stoppable(Key::Seat("ag_off".into())));

    let mut pane = Pane::at(View::Attention);
    pane.refresh(world.roster());
    pane.detail = Some(Key::Seat("ag_attn".into()));
    pane.key(press(KeyCode::Char('a')));
    assert!(pane.confirm.is_none());
    assert_eq!(
        pane.notice.as_deref(),
        Some("planner answers approvals in its own harness; open it to respond.")
    );
    pane.detail = Some(local("ses_q")?);
    pane.key(press(KeyCode::Char('d')));
    assert!(pane.confirm.is_none());
    assert_eq!(
        pane.notice.as_deref(),
        Some("asker has no approval waiting.")
    );
    pane.detail = Some(local("ses_idle")?);
    pane.key(press(KeyCode::Char('x')));
    assert!(pane.confirm.is_none());
    assert!(!screen(&mut pane, 110, 24)?.contains("x stop"));
    Ok(())
}

#[test]
fn simultaneous_changes_coalesce_once_into_counts() -> Result {
    let mut world = World::new()?;
    for n in 0..12 {
        world.helper(&format!("ses_{n}"), "worker Task", "running", n)?;
    }
    world.helper("ses_slot", "late Task", "waiting for provider slot", 99)?;
    let mut pane = Pane::at(View::Prime);
    pane.refresh(world.roster());
    for n in 0..7 {
        world.status(&format!("ses_{n}"), "completed")?;
    }
    for n in 7..9 {
        world.status(&format!("ses_{n}"), "failed")?;
    }
    world.status("ses_slot", "running")?;
    pane.refresh(world.roster());
    pane.refresh(world.roster());
    assert_eq!(
        (pane.burst.completed, pane.burst.failed, pane.burst.started),
        (7, 2, 1),
        "one burst counts once, however often it is redrawn"
    );
    let shown = screen(&mut pane, 100, 30)?;
    assert!(
        shown.contains("Since opened: 7 completed · 1 started · 2 failed"),
        "{shown}"
    );
    Ok(())
}

#[test]
fn teams_are_real_with_an_ungrouped_bucket_and_honest_input() -> Result {
    let mut world = World::new()?;
    world.helper("ses_a", "alpha Task", "running", 1)?;
    world.helper("ses_b", "beta Task", "waiting for provider slot", 2)?;
    world.seat("ag_r", "reviewer", Some("review"), SeatActivity::Working);
    world.seat("ag_n", "nomad", None, SeatActivity::Working);
    let roster = world.roster();
    let teams = roster.teams();
    let titles: Vec<&str> = teams.iter().map(|team| team.title()).collect();
    assert_eq!(titles, ["app · review", "reviewers", "Ungrouped"]);
    assert_eq!(teams[1].input(), (2000, true));
    assert_eq!(teams[0].input(), (0, false), "seats report no tokens");

    let mut pane = Pane::at(View::Teams);
    pane.refresh(roster.clone());
    let shown = screen(&mut pane, 110, 30)?;
    assert!(shown.contains("Q waits for a provider slot · Ask waits for you"));
    assert!(
        shown.contains("Team input unreported · output unreported"),
        "{shown}"
    );
    // Enter on the ungrouped bucket filters All to exactly it.
    pane.key(press(KeyCode::End));
    pane.key(press(KeyCode::Down));
    pane.key(press(KeyCode::Down));
    pane.key(press(KeyCode::Enter));
    assert_eq!(pane.view(), View::All);
    let names: Vec<&str> = pane.listed().iter().map(|m| m.name.as_str()).collect();
    assert_eq!(names, ["nomad"]);
    Ok(())
}

#[test]
fn search_and_filters_match_name_team_task_and_host() -> Result {
    let mut world = World::new()?;
    world.helper("ses_a", "alpha Parse the input", "running", 1)?;
    world.helper("ses_b", "beta Render", "failed", 2)?;
    world.seat("ag_r", "reviewer", Some("review"), SeatActivity::Working);
    let mut pane = Pane::at(View::All);
    pane.refresh(world.roster());
    for (query, expect) in [
        ("parse", vec!["alpha"]),
        ("stateengine", vec!["reviewer"]),
        ("reviewers", vec!["beta", "alpha"]),
        ("this service beta", vec!["beta"]),
    ] {
        pane.list.query = query.into();
        let names: Vec<&str> = pane.listed().iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, expect, "{query}");
    }
    pane.list.query.clear();
    for (filter, expect) in [
        (Filter::Running, vec!["alpha", "reviewer"]),
        (Filter::Attention, vec!["beta"]),
        (Filter::Failed, vec!["beta"]),
        (Filter::Queued, vec![]),
    ] {
        pane.list.filter = filter;
        let names: Vec<&str> = pane.listed().iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, expect, "{}", filter.label());
    }
    Ok(())
}

#[test]
fn esc_steps_back_one_level_and_p_returns_to_prime() -> Result {
    let mut world = World::new()?;
    world.helper("ses_a", "alpha Task", "failed", 1)?;
    let mut pane = Pane::at(View::Prime);
    pane.refresh(world.roster());
    pane.key(press(KeyCode::Right));
    pane.key(press(KeyCode::Right));
    assert_eq!(pane.view(), View::All);
    pane.key(press(KeyCode::Char('!')));
    pane.key(press(KeyCode::Enter));
    assert!(pane.detail.is_some());
    pane.key(press(KeyCode::Esc));
    assert_eq!(
        (pane.view(), pane.detail.is_none()),
        (View::Attention, true)
    );
    pane.key(press(KeyCode::Esc));
    assert_eq!(pane.view(), View::All);
    pane.key(press(KeyCode::Enter));
    pane.key(press(KeyCode::Char('p')));
    assert_eq!((pane.view(), pane.detail.is_none()), (View::Prime, true));
    assert_eq!(pane.key(press(KeyCode::Esc)), Outcome::Close);
    Ok(())
}

#[test]
fn returning_from_detail_restores_the_list_and_keeps_the_draft() -> Result {
    let mut world = World::new()?;
    for n in 0..40 {
        world.helper(&format!("ses_{n:02}"), &format!("w{n} Build"), "running", n)?;
    }
    let mut ui = world.ui();
    ui.input.composer.insert_str("half a message");
    let (backend, received, _) = crate::test_support::backend();
    let route = |ui: &mut crate::ui::Ui, key| crate::keys::handle_key(key, ui, &backend);
    route(&mut ui, KeyEvent::new(KeyCode::Down, KeyModifiers::ALT))?;
    for ch in "/build".chars() {
        route(&mut ui, press(KeyCode::Char(ch)))?;
    }
    route(&mut ui, press(KeyCode::Enter))?;
    route(&mut ui, press(KeyCode::Tab))?;
    let mut terminal = Terminal::new(TestBackend::new(100, 24))?;
    terminal.draw(|frame| ui.draw(frame))?;
    for _ in 0..30 {
        route(&mut ui, press(KeyCode::Down))?;
    }
    terminal.draw(|frame| ui.draw(frame))?;
    let before = match &ui.modal {
        Some(crate::ui::ActiveModal::Crew(pane)) => pane.list.clone(),
        _ => return Err("the hub is open".into()),
    };
    assert!(before.top > 0, "the list scrolled");
    route(&mut ui, press(KeyCode::Enter))?;
    terminal.draw(|frame| ui.draw(frame))?;
    route(&mut ui, crate::test_support::esc())?;
    terminal.draw(|frame| ui.draw(frame))?;
    match &ui.modal {
        Some(crate::ui::ActiveModal::Crew(pane)) => {
            assert_eq!(pane.detail, None);
            assert_eq!(pane.list, before);
        }
        _ => return Err("Esc from detail stays in the hub".into()),
    }
    assert_eq!(crate::draft(&ui), "half a message");
    assert!(received.try_recv().is_err());
    Ok(())
}

#[test]
fn the_recipient_stays_visible_and_the_hub_never_redirects_input() -> Result {
    let mut world = World::new()?;
    world.helper("ses_a", "alpha Task", "running", 1)?;
    for agent in &mut world.agents {
        agent.current = Some(agent.row.id.clone()) == session_id("ses_a").ok();
    }
    let mut ui = world.ui();
    assert_eq!(
        crate::ui::workspace::recipient(&ui.session, &ui.workspace),
        "alpha"
    );
    let (backend, received, _) = crate::test_support::backend();
    crate::keys::handle_key(
        KeyEvent::new(KeyCode::Down, KeyModifiers::ALT),
        &mut ui,
        &backend,
    )?;
    let mut terminal = Terminal::new(TestBackend::new(100, 24))?;
    terminal.draw(|frame| ui.draw(frame))?;
    assert!(crate::test_support::screen(&terminal).contains("Messages go to alpha"));
    // Typing in the hub is never a message.
    crate::keys::handle_key(press(KeyCode::Char('q')), &mut ui, &backend)?;
    crate::keys::handle_key(press(KeyCode::Enter), &mut ui, &backend)?;
    assert!(!received
        .try_iter()
        .any(|command| matches!(command, Command::Submit(_))));
    Ok(())
}

#[test]
fn a_viewed_seat_is_the_recipient_whatever_the_title_says() -> Result {
    let mut world = World::new()?;
    world.helper("ses_a", "alpha Task", "running", 1)?;
    world.seat("ag_rev", "reviewer", None, SeatActivity::Idle);
    for agent in &mut world.agents {
        agent.current = Some(agent.row.id.clone()) == session_id("ses_a").ok();
    }
    let mut ui = world.ui();
    let (backend, _received, _) = crate::test_support::backend();
    let seat = world.stateengine.seats.first().cloned().ok_or("no seat")?;
    crate::ui_ops::seat_view::open(&mut ui, &backend, &seat);
    assert!(!ui.session.title.ends_with(" · seat"));
    assert_eq!(
        crate::ui::workspace::recipient(&ui.session, &ui.workspace),
        "reviewer"
    );
    crate::keys::handle_key(
        KeyEvent::new(KeyCode::Down, KeyModifiers::ALT),
        &mut ui,
        &backend,
    )?;
    let mut terminal = Terminal::new(TestBackend::new(100, 24))?;
    terminal.draw(|frame| ui.draw(frame))?;
    assert!(crate::test_support::screen(&terminal).contains("Messages go to reviewer"));
    Ok(())
}

#[test]
fn a_question_and_a_failure_say_what_settles_them() -> Result {
    let mut world = World::new()?;
    world.helper("ses_q", "asker Question", "waiting for question", 1)?;
    world.helper("ses_f", "broke Task", "failed", 2)?;
    let roster = world.roster();
    let state = |key: Key| roster.find(&key).map(|m| (m.state, m.decision.clone()));
    assert_eq!(
        state(local("ses_q")?),
        Some((State::Ask, Some(Decision::Question)))
    );
    assert_eq!(state(local("ses_f")?), Some((State::Fail, None)));
    let mut pane = Pane::at(View::Attention);
    pane.refresh(roster.clone());
    pane.detail = Some(local("ses_f")?);
    let shown = screen(&mut pane, 110, 24)?;
    assert!(shown.contains("Ended failed"), "{shown}");
    assert!(shown.contains("output unreported"), "{shown}");
    Ok(())
}
