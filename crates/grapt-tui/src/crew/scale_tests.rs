//! The hub at 256 local helpers plus seats.
use super::roster::{Key, State};
use super::tests::{local, press, screen, Result, World};
use super::{Outcome, Pane, View, FIT};
use crate::backend::stateengine::SeatActivity;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{backend::TestBackend, Terminal};

const HELPERS: u64 = 256;

/// 256 helpers, a few sharing one name, in every state, beside four seats.
fn crowd() -> Result<World> {
    let mut world = World::new()?;
    for n in 0..HELPERS {
        let status = match n % 8 {
            0 => "waiting for permission",
            1 => "failed",
            2 => "waiting for provider slot",
            3 => "completed",
            4 => "interrupted",
            _ => "running",
        };
        let name = if n % 64 == 5 {
            "twin".to_owned()
        } else {
            format!("h{n}")
        };
        world.helper(
            &format!("ses_h{n:03}"),
            &format!("{name} Task {n}"),
            status,
            n,
        )?;
        if n % 8 == 0 {
            world.ask(&format!("ses_h{n:03}"), &format!("per_h{n:03}"), "write")?;
        }
    }
    world.seat("ag_r", "reviewer", Some("review"), SeatActivity::Working);
    world.seat("ag_a", "planner", None, SeatActivity::Attention);
    world.seat("ag_i", "sleeper", None, SeatActivity::Idle);
    world.seat("ag_s", "retired", None, SeatActivity::Stopped);
    Ok(world)
}

#[test]
fn prime_summarises_256_helpers_instead_of_naming_them() -> Result {
    let world = crowd()?;
    let mut pane = Pane::at(View::Prime);
    pane.refresh(world.roster());
    assert!(pane.roster.members.len() > FIT);
    let shown = screen(&mut pane, 100, 30)?;
    assert!(shown.contains("of 260 done"), "{shown}");
    assert!(shown.contains("Needs attention"), "{shown}");
    assert!(!shown.contains("h255"), "no per-helper list at scale");
    Ok(())
}

#[test]
fn all_pages_256_helpers_drawing_only_what_fits() -> Result {
    let world = crowd()?;
    let mut pane = Pane::at(View::All);
    pane.refresh(world.roster());
    let total = pane.roster.members.len();
    let rows = |shown: &str| shown.lines().filter(|l| l.contains("Task ")).count();
    let shown = screen(&mut pane, 100, 30)?;
    assert!(rows(&shown) <= 30 && pane.list.page < 30, "{shown}");
    assert!(shown.contains(&format!("/ {total}")), "{shown}");

    // PageDown reaches the end in pages; the chosen row is always drawn.
    let mut pages = 0;
    while pane.chosen() != Some(total - 1) {
        pane.key(press(KeyCode::PageDown));
        screen(&mut pane, 100, 30)?;
        let at = pane.chosen().ok_or("a chosen helper")?;
        assert!(
            (pane.list.top..pane.list.top + pane.list.page).contains(&at),
            "the chosen row {at} is drawn"
        );
        pages += 1;
        assert!(pages <= total, "paging must make progress");
    }
    assert!(pages > 5 && pages < total / 2, "{pages} pages");
    pane.key(press(KeyCode::Home));
    assert_eq!(pane.chosen(), Some(0));
    Ok(())
}

#[test]
fn duplicate_names_stay_distinct_helpers() -> Result {
    let world = crowd()?;
    let mut pane = Pane::at(View::All);
    pane.refresh(world.roster());
    pane.list.query = "twin".into();
    let twins: Vec<Key> = pane.listed().iter().map(|m| m.key.clone()).collect();
    assert_eq!(twins.len(), 4);
    pane.key(press(KeyCode::End));
    pane.key(press(KeyCode::Enter));
    assert_eq!(pane.detail.as_ref(), twins.last());
    Ok(())
}

#[test]
fn next_issue_cycles_every_decision_and_failure_at_scale() -> Result {
    let world = crowd()?;
    let mut pane = Pane::at(View::Attention);
    pane.refresh(world.roster());
    let issues: Vec<Key> = pane.roster.issues().iter().map(|m| m.key.clone()).collect();
    // 32 approvals, 32 failures and one seat needing attention.
    assert_eq!(issues.len(), 65);
    pane.key(press(KeyCode::Enter));
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..issues.len() {
        seen.insert(pane.detail.clone().ok_or("an issue")?);
        pane.key(press(KeyCode::Char('n')));
    }
    assert_eq!(seen.len(), issues.len(), "Next issue reaches every one");
    assert_eq!(pane.detail.as_ref(), issues.first());
    Ok(())
}

#[test]
fn a_burst_of_256_completions_counts_once() -> Result {
    let mut world = crowd()?;
    let mut pane = Pane::at(View::Prime);
    pane.refresh(world.roster());
    let before = pane
        .roster
        .members
        .iter()
        .filter(|m| m.state == State::Done)
        .count();
    for agent in world.agents.iter_mut().skip(1) {
        agent.status = "completed".into();
    }
    world.asks.clear();
    pane.refresh(world.roster());
    pane.refresh(world.roster());
    assert_eq!(pane.burst.completed, HELPERS as usize - before);
    let shown = screen(&mut pane, 100, 30)?;
    assert!(shown.contains("256 of 260 done"), "{shown}");
    Ok(())
}

#[test]
fn a_selected_helper_that_disappears_never_hands_its_action_to_another() -> Result {
    let mut world = crowd()?;
    let mut pane = Pane::at(View::All);
    pane.refresh(world.roster());
    pane.key(press(KeyCode::Down));
    let target = pane.list.selected.clone().ok_or("a selection")?;
    pane.key(press(KeyCode::Char('x')));
    assert!(pane.confirm.is_some());
    let Key::Local(id) = &target else {
        return Err("a local helper".into());
    };
    world.agents.retain(|agent| &agent.row.id != id);
    world.asks.retain(|ask| &ask.session_id != id);
    pane.refresh(world.roster());
    assert_eq!(pane.key(press(KeyCode::Char('y'))), Outcome::Kept);
    assert!(pane.confirm.is_none());
    assert_ne!(pane.list.selected, Some(target));
    Ok(())
}

#[test]
fn every_view_survives_tiny_and_narrow_windows() -> Result {
    let world = crowd()?;
    let sizes = [
        (0, 0),
        (1, 1),
        (8, 3),
        (20, 6),
        (40, 10),
        (12, 40),
        (200, 5),
    ];
    for view in [View::Prime, View::Teams, View::All, View::Attention] {
        for detail in [
            None,
            Some(local("ses_h000")?),
            Some(Key::Seat("gone".into())),
        ] {
            let mut pane = Pane::at(view);
            pane.refresh(world.roster());
            pane.detail = detail.clone();
            pane.key(press(KeyCode::Char('x')));
            for (width, height) in sizes {
                screen(&mut pane, width, height)?;
            }
        }
    }
    // Through the whole interface, resizing with the hub open.
    let mut ui = world.ui();
    let (backend, _received, _) = crate::test_support::backend();
    crate::keys::handle_key(
        KeyEvent::new(KeyCode::Down, KeyModifiers::ALT),
        &mut ui,
        &backend,
    )?;
    for (width, height) in sizes {
        let mut terminal = Terminal::new(TestBackend::new(width, height))?;
        terminal.draw(|frame| ui.draw(frame))?;
    }
    Ok(())
}

#[test]
fn a_short_window_still_shows_a_pending_stop() -> Result {
    let world = crowd()?;
    let mut pane = Pane::at(View::All);
    pane.refresh(world.roster());
    pane.list.selected = Some(Key::Seat("ag_r".into()));
    pane.key(press(KeyCode::Char('x')));
    let shown = screen(&mut pane, 60, 4)?;
    assert!(shown.contains("Stop reviewer"), "{shown}");
    Ok(())
}
