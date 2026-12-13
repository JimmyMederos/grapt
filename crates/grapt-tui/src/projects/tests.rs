use super::*;
use ratatui::{backend::TestBackend, Terminal};

fn row(id: &str, root: Option<&str>, running: Option<u64>, unread: u64) -> ProjectRow {
    ProjectRow {
        id: id.into(),
        name: id.into(),
        root: root.map(str::to_owned),
        agents_running: running,
        owner_unread: Some(unread),
        errors: 0,
    }
}

fn snapshot() -> StateEngineSnapshot {
    let app = row("app", Some("/work/app"), Some(2), 1);
    StateEngineSnapshot {
        available: true,
        projects: vec![
            app.clone(),
            row("docs", Some("/work/docs"), None, 0),
            row("lost", None, Some(0), 0),
        ],
        active_project: Some(app),
        seats: Vec::new(),
        own_seat: None,
        seat_view: None,
        sent: Vec::new(),
    }
}

fn screen(
    picker: &mut Picker,
    snapshot: &StateEngineSnapshot,
) -> Result<String, Box<dyn std::error::Error>> {
    let mut terminal = Terminal::new(TestBackend::new(80, 12))?;
    terminal.draw(|frame| picker.draw(frame, frame.area(), snapshot, Palette::new(false)))?;
    Ok(crate::test_support::screen(&terminal))
}

#[test]
fn projects_show_roots_running_unread_and_unknown_status() -> Result<(), Box<dyn std::error::Error>>
{
    let screen = screen(&mut Picker::default(), &snapshot())?;
    for text in [
        "Projects",
        "/work/app",
        "current",
        "2 running",
        "unread",
        "status unknown",
        "location unknown",
    ] {
        assert!(screen.contains(text), "{text} missing from {screen}");
    }
    Ok(())
}

#[test]
fn empty_states_name_the_real_cause() -> Result<(), Box<dyn std::error::Error>> {
    let down = screen(&mut Picker::default(), &StateEngineSnapshot::default())?;
    assert!(down.contains("StateEngine is not running"));
    let none = StateEngineSnapshot {
        available: true,
        ..StateEngineSnapshot::default()
    };
    assert!(screen(&mut Picker::default(), &none)?
        .contains("No StateEngine projects registered; run se init"));
    let mut picker = Picker::default();
    picker.insert("zzz");
    assert!(screen(&mut picker, &snapshot())?.contains("No matching projects"));
    Ok(())
}

#[test]
fn choosing_opens_other_projects_and_explains_the_rest() {
    let snapshot = snapshot();
    let mut picker = Picker::default();
    assert_eq!(
        picker.choose(&snapshot),
        Some(Choice::Current("app".into()))
    );
    picker.key(KeyCode::Down, &snapshot);
    assert_eq!(
        picker.choose(&snapshot),
        Some(Choice::Open {
            name: "docs".into(),
            root: "/work/docs".into()
        })
    );
    picker.key(KeyCode::End, &snapshot);
    assert_eq!(
        picker.choose(&snapshot),
        Some(Choice::Unrooted("lost".into()))
    );
    picker.insert("doc");
    assert!(picker.filtering());
    assert_eq!(
        picker.choose(&snapshot),
        Some(Choice::Open {
            name: "docs".into(),
            root: "/work/docs".into()
        })
    );
}

#[test]
fn slash_projects_refreshes_and_enter_opens_through_worktree_open(
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::backend::{stateengine::StateEngineRequest, Command};
    let action = crate::action_spec::slash("/projects").ok_or("no /projects")?;
    let mut ui = crate::ui::Ui::new(false);
    let (backend, received, _) = crate::test_support::backend();
    crate::actions::run(action, &mut ui, &backend)?;
    assert!(matches!(
        received.try_recv()?,
        Command::StateEngine(StateEngineRequest::Refresh)
    ));
    assert!(matches!(
        ui.modal,
        Some(crate::ui::ActiveModal::Projects(_))
    ));
    ui.workspace.edit().stateengine = snapshot();
    crate::ui_ops::projects::open(
        &mut ui,
        &backend,
        Some(Choice::Open {
            name: "docs".into(),
            root: "/work/my docs".into(),
        }),
    );
    assert!(
        matches!(received.try_recv()?, Command::Submit(text) if text == r#"/worktree open "/work/my docs""#)
    );
    assert!(ui.modal.is_none());
    crate::ui_ops::projects::open(&mut ui, &backend, Some(Choice::Current("app".into())));
    assert!(received.try_recv().is_err());
    assert!(ui.status.contains("already in app"));
    Ok(())
}
