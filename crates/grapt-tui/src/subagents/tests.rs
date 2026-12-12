use super::*;
use crate::{backend::Command, ui_ops::subagents::key};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use grapt_client::{wire::session_id, SessionSummary};
use ratatui::{backend::TestBackend, Terminal};

fn agents(children: usize, status: &str) -> Result<Vec<Agent>, Box<dyn std::error::Error>> {
    let parent = session_id("ses_main")?;
    let member = |id: &str, title: &str, parent: Option<SessionWireId>, created, current| {
        Ok::<_, Box<dyn std::error::Error>>(Agent {
            display_name: None,
            context: Default::default(),
            row: SessionSummary {
                id: session_id(id)?,
                title: title.into(),
                parent,
                detail: grapt_client::wire::SessionDetail {
                    agent: Some("Prime".into()),
                    model: Some("anthropic/claude#high".into()),
                    context_tokens: Some(4200),
                    created_ms: Some(created),
                    ..Default::default()
                },
            },
            status: status.into(),
            current,
        })
    };
    // Reported newest-first; the switcher must still list spawn order.
    let mut rows = Vec::new();
    for index in (0..children).rev() {
        rows.push(member(
            &format!("ses_c{index}"),
            &format!("helper{index} Task for helper {index}"),
            Some(parent.clone()),
            index as u64,
            false,
        )?);
    }
    rows.push(member("ses_main", "Lead conversation", None, 0, true)?);
    Ok(rows)
}

fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
    let buf = terminal.backend().buffer();
    (0..buf.area.height)
        .map(|y| {
            (0..buf.area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn family_keeps_active_and_unseen_failures_but_hides_strip_once_all_finish(
) -> Result<(), Box<dyn std::error::Error>> {
    let rows = agents(9, "idle")?;
    let ids: Vec<_> = family(&rows).iter().map(|a| a.row.id.clone()).collect();
    assert_eq!(
        ids[..3],
        [
            session_id("ses_main")?,
            session_id("ses_c0")?,
            session_id("ses_c1")?,
        ]
    );
    let mut switcher = Switcher::default();
    let now = tokio::time::Instant::now();
    switcher.observe(&rows, now);
    assert_eq!(
        switcher.height(&rows, &[], 40),
        2,
        "Agent Strip is always 2 rows (rule + strip)"
    );
    assert_eq!(switcher.members(&rows).len(), 10);

    let mut changed = agents(9, "completed")?;
    for (agent, status) in changed.iter_mut().zip([
        "running",
        "unreported",
        "waiting for permission",
        "waiting for question",
        "failed",
        "interrupted",
        "succeeded",
        "completed",
        "completed",
    ]) {
        agent.status = status.into();
    }
    switcher.observe(&changed, now);
    assert_eq!(switcher.members(&changed).len(), 6);
    assert!(switcher.tick(now + Duration::from_secs(1)));

    for agent in &mut changed {
        agent.current = agent.status == "failed";
    }
    switcher.observe(&changed, now);
    assert_eq!(
        switcher.members(&changed).len(),
        5,
        "viewing the failure acknowledges it"
    );
    for agent in &mut changed {
        agent.current = agent.row.parent.is_none();
    }
    let mut away = changed.clone();
    for agent in &mut away {
        agent.current = false;
    }
    let mut other = agents(0, "idle")?.pop().ok_or("other parent")?;
    other.row.id = session_id("ses_other_parent")?;
    away.push(other);
    switcher.observe(&away, now);
    switcher.observe(&changed, now);
    assert_eq!(
        switcher.members(&changed).len(),
        5,
        "returning to the family must not resurrect an acknowledged failure"
    );
    changed[4].row.detail.updated_ms = Some(1);
    changed[4].current = false;
    switcher.observe(&changed, now);
    assert_eq!(
        switcher.members(&changed).len(),
        6,
        "a newer failure needs another view"
    );
    for agent in &mut changed {
        agent.status = "completed".into();
    }
    switcher.observe(&changed, now);
    assert_eq!(
        switcher.height(&changed, &[], 40),
        0,
        "Agent Strip hides on lead once all helpers finish"
    );
    assert!(!switcher.ticking());
    Ok(())
}

#[test]
fn sheet7_agent_strip_sits_above_prompt_and_alt_down_opens_scrollable_popup(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut ui = crate::ui::Ui::new(false);
    ui.agents = agents(9, "running")?;
    ui.agents[8].status = "completed".into(); // helper0 done
    ui.switcher.observe(&ui.agents, tokio::time::Instant::now());
    let mut terminal = Terminal::new(TestBackend::new(100, 30))?;
    terminal.draw(|frame| ui.draw(frame))?;
    let screen = buffer_text(&terminal);
    assert!(screen.contains("› Prime"), "strip shows real lead name");
    assert!(
        screen.contains("helper0 ✓"),
        "strip shows completed helper with green check"
    );
    assert!(screen.contains("alt+↓ all agents"));
    assert!(
        !screen.contains("← main"),
        "legacy bottom panel label removed"
    );

    // Strip sits directly above the composer, not below it.
    let strip_y = ui.switcher.all_agents_hit.y;
    assert!(strip_y > 0 && strip_y < ui.composer_area.y);

    // Clicking `alt+↓ all agents` opens the All Agents pop-up above the prompt.
    assert!(ui
        .switcher
        .click(&ui.agents, ui.switcher.all_agents_hit.x, strip_y));
    assert_eq!(ui.switcher.focus, Some(0));
    terminal.draw(|frame| ui.draw(frame))?;
    let popup_screen = buffer_text(&terminal);
    assert!(popup_screen.contains("Agents"));
    assert!(popup_screen.contains("you are here"));
    assert!(popup_screen.contains("x stop helper"));
    let area = ui.switcher.area;
    assert!(area.bottom() <= ui.composer_area.y);

    // Clicking row 1 selects helper0 and closes the pop-up.
    assert!(ui.switcher.click(&ui.agents, area.x + 3, area.y + 1));
    let first = session_id("ses_c0")?;
    assert!(matches!(ui.switcher.action.take(), Some(Action::View(id)) if id == first));
    assert_eq!(ui.switcher.focus, None);

    // Reopen, scroll down to the end, and click last helper.
    ui.switcher.focus = Some(0);
    terminal.draw(|frame| ui.draw(frame))?;
    let area = ui.switcher.area;
    for _ in 0..5 {
        assert!(ui.switcher.scroll(area.x, area.y, -3));
    }
    terminal.draw(|frame| ui.draw(frame))?;
    assert!(ui
        .switcher
        .click(&ui.agents, area.x, area.y + area.height - 1));
    let last = session_id("ses_c8")?;
    assert!(matches!(ui.switcher.action.take(), Some(Action::View(id)) if id == last));
    Ok(())
}

#[test]
fn inside_helper_shows_header_breadcrumb_placeholder_and_escape_returns_to_lead(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut ui = crate::ui::Ui::new(false);
    ui.directory = Some("/code/stateengine".into());
    ui.agents = agents(2, "running")?;
    for agent in &mut ui.agents {
        agent.current = agent.row.id == session_id("ses_c0")?;
    }
    ui.switcher.observe(&ui.agents, tokio::time::Instant::now());
    let mut terminal = Terminal::new(TestBackend::new(100, 24))?;
    terminal.draw(|frame| ui.draw(frame))?;
    let screen = buffer_text(&terminal);
    assert!(screen.contains("Viewing helper0, a helper of Prime"));
    assert!(screen.contains("esc back to Prime"));
    assert!(screen.contains("Message helper0 (Prime sees this too)"));
    assert!(screen.contains("stateengine · Prime › helper0"));

    // Clicking the pinned header returns to lead.
    assert!(ui.switcher.click(&ui.agents, 2, ui.switcher.back.y));
    assert!(matches!(
        ui.switcher.action.take(),
        Some(Action::View(id)) if id == session_id("ses_main")?
    ));

    // Esc outside pop-up while inside a helper returns to lead.
    let (backend, received, _) = crate::test_support::backend();
    assert!(key(crate::test_support::esc(), &mut ui, &backend));
    assert!(matches!(
        received.try_recv()?,
        Command::Select(request) if request.id == session_id("ses_main")?
    ));
    assert!(received.try_recv().is_err());

    Ok(())
}

#[test]
fn alt_arrows_switch_siblings_and_x_in_popup_stops_running_helper(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut ui = crate::ui::Ui::new(false);
    ui.agents = agents(2, "running")?;
    for agent in &mut ui.agents {
        agent.current = agent.row.id == session_id("ses_c0")?;
    }
    let (backend, received, _) = crate::test_support::backend();

    assert!(key(
        KeyEvent::new(KeyCode::Right, KeyModifiers::ALT),
        &mut ui,
        &backend
    ));
    assert!(matches!(
        received.try_recv()?,
        Command::Select(request) if request.id == session_id("ses_c1")?
    ));

    assert!(key(
        KeyEvent::new(KeyCode::Down, KeyModifiers::ALT),
        &mut ui,
        &backend
    ));
    assert_eq!(ui.switcher.focus, Some(2));
    assert!(key(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
        &mut ui,
        &backend
    ));
    assert!(matches!(
        received.try_recv()?,
        Command::InterruptSession(id) if id == session_id("ses_c1")?
    ));

    // Esc inside pop-up closes it without changing viewed session.
    assert!(key(crate::test_support::esc(), &mut ui, &backend));
    assert_eq!(ui.switcher.focus, None);
    assert!(received.try_recv().is_err());
    Ok(())
}

/// The foreground and boldness of `needle`'s first cell on the first of
/// `rows` that shows it.
fn cell_style(
    terminal: &Terminal<TestBackend>,
    needle: &str,
    rows: std::ops::Range<u16>,
) -> Option<(ratatui::style::Color, bool)> {
    let buf = terminal.backend().buffer();
    rows.into_iter().find_map(|y| {
        let row: Vec<&str> = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
        let text: String = row.concat();
        let byte = text.find(needle)?;
        let mut width = 0;
        let x = row.iter().position(|cell| {
            width += cell.len();
            width > byte
        })?;
        let cell = &buf[(x as u16, y)];
        Some((
            cell.fg,
            cell.modifier.contains(ratatui::style::Modifier::BOLD),
        ))
    })
}

#[test]
fn slate_marks_names_and_mentions_while_the_viewed_agent_stays_bold_text(
) -> Result<(), Box<dyn std::error::Error>> {
    for light in [false, true] {
        let mut ui = crate::ui::Ui::new(light);
        let p = ui.palette;
        ui.directory = Some("/code/stateengine".into());
        ui.agents = agents(2, "running")?;
        for agent in &mut ui.agents {
            agent.current = agent.row.id == session_id("ses_c0")?;
        }
        ui.switcher.observe(&ui.agents, tokio::time::Instant::now());
        ui.composer.insert_str("read @src now");
        let mut terminal = Terminal::new(TestBackend::new(100, 24))?;
        terminal.draw(|frame| ui.draw(frame))?;
        let bold_text = Some((p.text, true));
        let slate = Some((p.slate(), false));

        // Footer: project and lead are slate; the viewed helper is bold text.
        let footer = ui.composer_area.bottom()..24;
        assert_eq!(
            cell_style(&terminal, "stateengine · ", footer.clone()),
            slate
        );
        assert_eq!(cell_style(&terminal, "Prime › ", footer.clone()), slate);
        assert_eq!(cell_style(&terminal, "helper0", footer.clone()), bold_text);

        // Strip: the viewed helper is bold text; every other name is slate.
        let strip = ui.switcher.all_agents_hit.y..ui.switcher.all_agents_hit.y + 1;
        assert_eq!(
            cell_style(&terminal, "› helper0", strip.clone()).map(|s| s.0),
            Some(p.accent)
        );
        assert_eq!(cell_style(&terminal, "helper0", strip.clone()), bold_text);
        assert_eq!(cell_style(&terminal, "helper1", strip.clone()), slate);

        // Composer: a typed `@query` is slate.
        assert_eq!(
            cell_style(
                &terminal,
                "@src",
                ui.composer_area.y..ui.composer_area.bottom()
            ),
            slate
        );

        // Pop-up: the selected lead row keeps its marker and turns bold slate;
        // the viewed helper stays bold text and other helpers are slate.
        ui.switcher.focus = Some(0);
        terminal.draw(|frame| ui.draw(frame))?;
        let top = ui.switcher.area.y..ui.switcher.area.bottom();
        assert_eq!(
            cell_style(&terminal, "› ", top.clone()).map(|s| s.0),
            Some(p.accent)
        );
        assert_eq!(
            cell_style(&terminal, "Prime", top.clone()),
            Some((p.slate(), true))
        );
        assert_eq!(cell_style(&terminal, "helper0", top.clone()), bold_text);
        assert_eq!(cell_style(&terminal, "helper1", top.clone()), slate);
    }
    Ok(())
}

fn seat(
    id: &str,
    name: &str,
    provider: &str,
    activity: crate::backend::stateengine::SeatActivity,
) -> Seat {
    Seat {
        id: id.into(),
        name: name.into(),
        role: None,
        provider: provider.into(),
        model: Some(format!("{provider}-model")),
        activity,
    }
}

fn seated(ui: &mut crate::ui::Ui) {
    use crate::backend::stateengine::{ProjectRow, SeatActivity, StateEngineSnapshot};
    ui.stateengine = StateEngineSnapshot {
        available: true,
        projects: Vec::new(),
        active_project: Some(ProjectRow {
            id: "prj_app".into(),
            name: "app".into(),
            root: None,
            agents_running: Some(2),
            owner_unread: None,
            errors: 0,
        }),
        seats: vec![
            seat("ag_r", "reviewer", "claude", SeatActivity::Working),
            seat("ag_b", "builder", "codex", SeatActivity::Idle),
            seat("ag_old", "retired", "codex", SeatActivity::Stopped),
            // The seat this interface runs as is already the local lead row.
            seat("ag_p", "Prime", "grapt", SeatActivity::Working),
            // Another Grapt seat is shown, whatever its name.
            seat("ag_d", "default", "grapt", SeatActivity::Idle),
        ],
        own_seat: Some("ag_p".into()),
        seat_view: None,
        sent: Vec::new(),
    };
}

#[test]
fn stateengine_seats_join_the_strip_and_popup_and_stop_off_thread(
) -> Result<(), Box<dyn std::error::Error>> {
    // Only the lead locally: seats alone bring up the strip.
    let mut ui = crate::ui::Ui::new(false);
    ui.agents = agents(0, "running")?;
    seated(&mut ui);
    let mut terminal = Terminal::new(TestBackend::new(110, 30))?;
    terminal.draw(|frame| ui.draw(frame))?;
    let strip = buffer_text(&terminal);
    assert!(
        strip.contains("reviewer ●") && strip.contains("builder ✓"),
        "{strip}"
    );
    assert!(
        !strip.contains("retired"),
        "stopped seats stay off the strip"
    );

    let (backend, received, _) = crate::test_support::backend();
    let alt_down = KeyEvent::new(KeyCode::Down, KeyModifiers::ALT);
    assert!(key(alt_down, &mut ui, &backend));
    terminal.draw(|frame| ui.draw(frame))?;
    let popup = buffer_text(&terminal);
    for text in [
        "claude · claude-model",
        "working",
        "codex · codex-model",
        "idle",
        "retired",
        "stopped",
    ] {
        assert!(popup.contains(text), "{text} missing from {popup}");
    }
    let shown: Vec<_> = crate::subagents::seats::shown(&ui.stateengine)
        .into_iter()
        .map(|seat| seat.id)
        .collect();
    assert_eq!(
        shown,
        ["ag_r", "ag_b", "ag_old", "ag_d"],
        "only the own seat is hidden"
    );
    assert!(popup.contains("grapt · grapt-model"), "{popup}");

    // Lead is row 0; the reviewer seat is row 1. Stopping takes two presses.
    ui.switcher.focus_row(1, 1);
    let x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
    assert!(key(x, &mut ui, &backend));
    assert!(received.try_recv().is_err(), "one press only arms the stop");
    assert!(ui.status.contains("Stop reviewer?"), "{}", ui.status);
    terminal.draw(|frame| ui.draw(frame))?;
    assert!(buffer_text(&terminal).contains("Stop reviewer? x again to confirm"));
    assert!(key(x, &mut ui, &backend));
    assert!(matches!(
        received.try_recv()?,
        Command::StateEngine(crate::backend::stateengine::StateEngineRequest::StopSeat { project_id, agent_id })
            if project_id == "prj_app" && agent_id == "ag_r"
    ));
    // A stopped seat is not stopped again; Enter explains seat views.
    ui.switcher.focus_row(1, 3);
    assert!(key(x, &mut ui, &backend));
    assert!(received.try_recv().is_err());
    assert!(ui.status.contains("not running"));
    assert!(key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut ui,
        &backend
    ));
    // Enter opens the seat's own conversation (PR #128 replaces the old note).
    assert!(matches!(
        received.try_recv()?,
        Command::StateEngine(crate::backend::stateengine::StateEngineRequest::ViewSeat { agent_id, .. })
            if agent_id == "ag_old"
    ));
    assert_eq!(
        ui.seat_view.as_ref().map(|view| view.agent_id.as_str()),
        Some("ag_old")
    );
    Ok(())
}

#[test]
fn a_refresh_never_moves_a_pending_stop_onto_another_seat() -> Result<(), Box<dyn std::error::Error>>
{
    use crate::backend::stateengine::{SeatActivity, StateEngineRequest};
    let mut ui = crate::ui::Ui::new(false);
    ui.agents = agents(0, "running")?;
    seated(&mut ui);
    let three = || {
        ["a", "b", "c"]
            .map(|n| {
                seat(
                    &format!("ag_{n}"),
                    &format!("seat-{n}"),
                    "codex",
                    SeatActivity::Working,
                )
            })
            .to_vec()
    };
    ui.stateengine.seats = three();
    let (backend, received, _) = crate::test_support::backend();
    let x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
    let esc = crate::test_support::esc();

    // Focus B, arm it; a refresh drops A above it; the confirm stops B, not C.
    ui.switcher.focus_row(1, 2);
    assert!(key(x, &mut ui, &backend));
    ui.stateengine.seats.remove(0);
    assert!(key(x, &mut ui, &backend));
    assert!(matches!(
        received.try_recv()?,
        Command::StateEngine(StateEngineRequest::StopSeat { agent_id, .. }) if agent_id == "ag_b"
    ));

    // Without arming first, the same refresh still keeps the focus on B.
    ui.stateengine.seats = three();
    // The frame drawn after a refresh shows the new list before any key.
    let shown = crate::subagents::seats::shown(&ui.stateengine);
    ui.switcher.sync_seats(1, &shown);
    ui.switcher.focus_row(1, 2);
    ui.stateengine.seats.remove(0);
    assert!(key(x, &mut ui, &backend));
    assert!(received.try_recv().is_err());
    assert!(ui.status.contains("Stop seat-b?"), "{}", ui.status);

    // The armed seat leaving cancels its stop: the next press only re-arms.
    ui.stateengine.seats.retain(|seat| seat.id != "ag_b");
    assert!(key(x, &mut ui, &backend));
    assert!(received.try_recv().is_err());
    assert!(!ui.status.contains("seat-b"), "{}", ui.status);

    // Esc cancels an armed stop and keeps the pop-up open.
    assert!(key(esc, &mut ui, &backend));
    assert!(ui.switcher.focus.is_some() && ui.switcher.armed().is_none());
    assert!(key(x, &mut ui, &backend));
    assert!(received.try_recv().is_err());
    Ok(())
}

/// Open the reviewer seat from `Alt+↓` and give it a read history.
fn view_reviewer(
    ui: &mut crate::ui::Ui,
    backend: &crate::backend::Backend,
    received: &crate::Commands,
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::backend::stateengine::{
        Role, SeatActivity, SeatEntry, SeatTranscript, StateEngineRequest, ToolOutcome,
    };
    ui.directory = Some("/code/stateengine".into());
    ui.agents = agents(0, "running")?;
    seated(ui);
    assert!(key(
        KeyEvent::new(KeyCode::Down, KeyModifiers::ALT),
        ui,
        backend
    ));
    ui.switcher.focus_row(1, 1);
    assert!(key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        ui,
        backend
    ));
    assert!(matches!(
        received.try_recv()?,
        Command::StateEngine(StateEngineRequest::ViewSeat { project_id, agent_id })
            if project_id == "prj_app" && agent_id == "ag_r"
    ));
    assert!(ui.switcher.focus.is_none());
    ui.stateengine.seat_view = Some(SeatTranscript {
        project_id: "prj_app".into(),
        agent_id: "ag_r".into(),
        seat: Some(seat("ag_r", "reviewer", "claude", SeatActivity::Working)),
        entries: vec![
            SeatEntry::Message {
                from: "owner".into(),
                owner: true,
                text: "Please review".into(),
            },
            SeatEntry::Tool {
                name: "Bash".into(),
                outcome: ToolOutcome::Succeeded,
            },
            SeatEntry::Turn {
                role: Role::Assistant,
                text: "## Findings\n\nAll **good**".into(),
            },
        ],
        error: None,
    });
    Ok(())
}

#[test]
fn a_seat_opens_natively_with_banner_breadcrumb_and_placeholder(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut ui = crate::ui::Ui::new(false);
    let (backend, received, _) = crate::test_support::backend();
    view_reviewer(&mut ui, &backend, &received)?;
    let mut terminal = Terminal::new(TestBackend::new(110, 30))?;
    terminal.draw(|frame| ui.draw(frame))?;
    let screen = buffer_text(&terminal);
    for text in [
        "Viewing reviewer (claude)",
        "esc back to Prime",
        "▎ Please review",
        "● Bash",
        "Findings",
        "All good",
        "Message reviewer (claude)",
        "stateengine · Prime › reviewer",
        "› reviewer",
    ] {
        assert!(screen.contains(text), "{text} missing from {screen}");
    }
    let p = ui.palette;
    let footer = ui.composer_area.bottom()..30;
    assert_eq!(
        cell_style(&terminal, "Prime › ", footer.clone()),
        Some((p.slate(), false))
    );
    assert_eq!(
        cell_style(&terminal, "reviewer", footer),
        Some((p.text, true))
    );
    Ok(())
}

#[test]
fn a_viewed_seat_takes_the_prompt_and_esc_returns_to_the_lead(
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::backend::stateengine::StateEngineRequest;
    let mut ui = crate::ui::Ui::new(false);
    let (backend, received, _) = crate::test_support::backend();
    view_reviewer(&mut ui, &backend, &received)?;
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);

    // A draft with a folded paste goes to the seat, expanded; nothing local.
    let pasted = "line\n".repeat(40);
    let chip = ui.pastes.try_fold(&pasted).ok_or("paste did not fold")?;
    ui.composer.insert_str(format!("see {chip}"));
    crate::keys::handle_key(enter, &mut ui, &backend)?;
    let commands: Vec<_> = received.try_iter().collect();
    let expected = format!("see {pasted}");
    assert!(
        matches!(
            commands.as_slice(),
            [Command::StateEngine(StateEngineRequest::SendSeatMessage { agent_id, text, .. })]
                if agent_id == "ag_r" && *text == expected
        ),
        "{commands:?}"
    );
    assert!(crate::ui::draft(&ui).is_empty(), "the sent draft clears");

    // Esc on an empty prompt returns to the lead and its own prompt.
    crate::keys::handle_key(crate::test_support::esc(), &mut ui, &backend)?;
    assert!(matches!(
        received.try_recv()?,
        Command::StateEngine(StateEngineRequest::CloseSeatView)
    ));
    assert!(ui.seat_view.is_none());
    let mut terminal = Terminal::new(TestBackend::new(110, 30))?;
    terminal.draw(|frame| ui.draw(frame))?;
    let back = buffer_text(&terminal);
    assert!(
        !back.contains("Viewing reviewer") && !back.contains("Message reviewer"),
        "{back}"
    );
    ui.composer.insert_str("hello");
    crate::keys::handle_key(enter, &mut ui, &backend)?;
    assert!(
        !received
            .try_iter()
            .any(|command| matches!(command, Command::StateEngine(_))),
        "local prompts no longer go to the seat"
    );
    Ok(())
}

/// Type `text` and press Enter; the `send_id` of the seat message it sent.
fn send_to_seat(
    text: &str,
    ui: &mut crate::ui::Ui,
    backend: &crate::backend::Backend,
    received: &crate::Commands,
) -> Result<Option<u64>, Box<dyn std::error::Error>> {
    use crate::backend::stateengine::StateEngineRequest;
    ui.composer.insert_str(text);
    crate::keys::handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        ui,
        backend,
    )?;
    Ok(received.try_iter().find_map(|command| match command {
        Command::StateEngine(StateEngineRequest::SendSeatMessage { send_id, .. }) => Some(send_id),
        _ => None,
    }))
}

/// Deliver a bridge snapshot carrying `outcomes`, as a backend update does.
fn settled(ui: &mut crate::ui::Ui, outcomes: Vec<(u64, Result<(), String>)>, newest: &str) {
    use crate::backend::stateengine::{Role, SeatEntry, SendOutcome};
    let mut snapshot = ui.stateengine.clone();
    snapshot.sent = outcomes
        .into_iter()
        .map(|(send_id, result)| SendOutcome { send_id, result })
        .collect();
    if let Some(view) = snapshot.seat_view.as_mut() {
        view.entries.push(SeatEntry::Turn {
            role: Role::Assistant,
            text: newest.into(),
        });
    }
    ui.stateengine_update(snapshot);
}

#[test]
fn a_refused_seat_message_is_reported_and_restored_after_leaving_the_seat(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut ui = crate::ui::Ui::new(false);
    let (backend, received, _) = crate::test_support::backend();
    view_reviewer(&mut ui, &backend, &received)?;
    let first = send_to_seat("please rebase", &mut ui, &backend, &received)?.ok_or("not sent")?;
    let second = send_to_seat("and retest", &mut ui, &backend, &received)?.ok_or("not sent")?;
    assert_ne!(first, second, "each message has its own id");
    assert!(crate::ui::draft(&ui).is_empty());

    // Sent: the transcript says so until newer history arrives.
    settled(&mut ui, vec![(first, Ok(()))], "Rebasing");
    assert_eq!(ui.command_notice.as_deref(), Some("Sent to reviewer"));
    let mut terminal = Terminal::new(TestBackend::new(110, 30))?;
    terminal.draw(|frame| ui.draw(frame))?;
    assert!(buffer_text(&terminal).contains("Sent to reviewer"));
    settled(&mut ui, vec![(first, Ok(()))], "Rebased");
    terminal.draw(|frame| ui.draw(frame))?;
    assert!(
        !buffer_text(&terminal).contains("Sent to reviewer"),
        "a stale notice retires"
    );

    // Refused after Esc: still reported, and the words come back.
    crate::keys::handle_key(crate::test_support::esc(), &mut ui, &backend)?;
    assert!(ui.seat_view.is_none());
    settled(
        &mut ui,
        vec![(first, Ok(())), (second, Err("host gone".into()))],
        "",
    );
    assert_eq!(
        ui.command_notice.as_deref(),
        Some("Message to reviewer not sent: host gone (draft restored)")
    );
    assert_eq!(crate::ui::draft(&ui), "and retest");
    // The same outcome in a later snapshot is not applied twice.
    ui.composer.edit(|area| {
        area.select_all();
        area.cut();
    });
    ui.command_notice = None;
    settled(&mut ui, vec![(second, Err("host gone".into()))], "");
    assert!(crate::ui::draft(&ui).is_empty());
    assert!(ui.command_notice.is_none());
    Ok(())
}

#[test]
fn a_refusal_never_overwrites_a_new_draft_and_a_full_outbox_keeps_the_draft(
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::backend::stateengine::SEND_QUEUE;
    let mut ui = crate::ui::Ui::new(false);
    let (backend, received, _) = crate::test_support::backend();
    view_reviewer(&mut ui, &backend, &received)?;
    let mut ids = Vec::new();
    for n in 0..SEND_QUEUE {
        ids.push(send_to_seat(&format!("m{n}"), &mut ui, &backend, &received)?.ok_or("not sent")?);
    }
    assert_eq!(
        send_to_seat("one more", &mut ui, &backend, &received)?,
        None
    );
    assert_eq!(crate::ui::draft(&ui), "one more", "the draft stays");
    assert!(
        ui.status.contains("still sending; draft kept"),
        "{}",
        ui.status
    );

    settled(&mut ui, vec![(ids[0], Err("timed out".into()))], "");
    assert_eq!(crate::ui::draft(&ui), "one more");
    assert_eq!(
        ui.command_notice.as_deref(),
        Some("Message to reviewer not sent: timed out (the prompt holds new text, so it was not restored)")
    );
    // A settled message frees its place.
    ui.composer.edit(|area| {
        area.select_all();
        area.cut();
    });
    assert!(send_to_seat("one more", &mut ui, &backend, &received)?.is_some());
    Ok(())
}

#[test]
fn slash_commands_wait_for_the_lead_and_a_session_switch_closes_the_seat(
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::backend::stateengine::StateEngineRequest;
    let mut ui = crate::ui::Ui::new(false);
    let (backend, received, _) = crate::test_support::backend();
    view_reviewer(&mut ui, &backend, &received)?;
    for text in ["/new", "/clear", "  /nonsense words"] {
        assert_eq!(send_to_seat(text, &mut ui, &backend, &received)?, None);
        assert_eq!(crate::ui::draft(&ui), text, "the draft stays");
        assert!(
            ui.status
                .starts_with("Press Esc to return to Prime before running /"),
            "{}",
            ui.status
        );
        assert!(received.try_recv().is_err(), "nothing ran for {text}");
        assert!(ui.seat_view.is_some());
        ui.composer.edit(|area| {
            area.select_all();
            area.cut();
        });
    }

    // The local session changing under the view closes it.
    ui.session_update(Some(grapt_client::wire::session_id("ses_other")?), false);
    crate::subagents::seat_view::follow_session(&mut ui, &backend);
    assert!(ui.seat_view.is_none());
    assert!(ui.switcher.viewing_seat.is_none());
    assert!(matches!(
        received.try_recv()?,
        Command::StateEngine(StateEngineRequest::CloseSeatView)
    ));
    Ok(())
}

#[test]
fn a_short_window_collapses_the_strip_first_and_keeps_the_prompt_and_agent(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut ui = crate::ui::Ui::new(false);
    ui.agents = agents(2, "running")?;
    ui.switcher.observe(&ui.agents, tokio::time::Instant::now());
    ui.directory = Some("/code/app".into());
    if let Some(lead) = ui.agents.iter_mut().find(|agent| agent.current) {
        lead.display_name = Some("Prime".into());
    }
    // A long draft grows the prompt in a tall window and scrolls in a short one.
    let draft: Vec<String> = (1..=10).map(|n| format!("draft line {n}")).collect();
    ui.composer.insert_str(draft.join("\n"));
    let draw = |ui: &mut crate::ui::Ui, height: u16| {
        let mut terminal = Terminal::new(TestBackend::new(100, height))?;
        terminal.draw(|frame| ui.draw(frame))?;
        Ok::<_, Box<dyn std::error::Error>>(buffer_text(&terminal))
    };
    let tall = draw(&mut ui, 30)?;
    assert!(tall.contains("alt+↓ all agents"), "{tall}");
    let tall_prompt = ui.composer_area.height;

    for height in [crate::composer::SHORT_HEIGHT - 1, 12, 10] {
        let short = draw(&mut ui, height)?;
        assert!(
            !short.contains("alt+↓ all agents"),
            "the strip collapses first: {short}"
        );
        assert!(ui.composer_area.height < tall_prompt);
        assert!(ui.composer_area.height >= 3, "the prompt stays: {short}");
        // The line being typed and the agent being addressed stay visible.
        assert!(short.contains("draft line 10"), "{short}");
        assert!(short.contains("Prime"), "{short}");
    }
    Ok(())
}
