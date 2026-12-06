use super::*;
use grapt_client::{Slice, SliceKind};
use ratatui::backend::TestBackend;

fn row(text: &str) -> Slice {
    Slice {
        compaction: None,
        kind: SliceKind::User,
        tool_id: None,
        tool_phase: None,
        ordinal: 0,
        text: text.into(),
        read_detail_start: None,
        tool_summary: None,
        marks: Vec::new(),
        closed: true,
        footer: None,
        truncated_bytes: 0,
    }
}

#[test]
fn immediate_edits_exclude_commands_and_history_navigation() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    for code in [
        KeyCode::Char('中'),
        KeyCode::Backspace,
        KeyCode::Left,
        KeyCode::End,
    ] {
        assert!(crate::edits_composer(KeyEvent::new(
            code,
            KeyModifiers::NONE
        )));
    }
    assert!(crate::edits_composer(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::SHIFT
    )));
    for code in [KeyCode::Enter, KeyCode::Esc, KeyCode::F(2), KeyCode::PageUp] {
        assert!(!crate::edits_composer(KeyEvent::new(
            code,
            KeyModifiers::NONE
        )));
    }
    for (code, modifier) in [
        (KeyCode::Char('p'), KeyModifiers::CONTROL),
        (KeyCode::Home, KeyModifiers::CONTROL),
        (KeyCode::Down, KeyModifiers::ALT),
    ] {
        assert!(!crate::edits_composer(KeyEvent::new(code, modifier)));
    }
}

#[test]
fn editor_growth_and_resize_take_a_complete_frame() -> Result<(), Box<dyn std::error::Error>> {
    let mut terminal = Terminal::new(TestBackend::new(120, 40))?;
    let mut ui = Ui::new(false);
    ui.transcript.update(true, 0, vec![row("conversation")]);
    let mut presenter = Presenter::default();
    terminal.draw(|frame| presenter.render(&mut ui, frame, false))?;
    let single_line = ui.composer_area;
    ui.composer.insert_str("first\nsecond");
    terminal.draw(|frame| presenter.render(&mut ui, frame, true))?;
    assert!(ui.composer_area.height > single_line.height);
    assert_eq!(presenter.composer, ui.composer_area);
    terminal.backend_mut().resize(80, 24);
    terminal.draw(|frame| presenter.render(&mut ui, frame, true))?;
    assert_eq!(
        presenter.canvas.as_ref().map(|b| b.area),
        Some(Rect::new(0, 0, 80, 24))
    );
    Ok(())
}

#[test]
fn usage_updates_stay_in_details_and_open_details_disable_input_shortcut(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut terminal = Terminal::new(TestBackend::new(80, 24))?;
    let mut ui = Ui::new(false);
    let mut presenter = Presenter::default();
    terminal.draw(|f| presenter.render(&mut ui, f, false))?;
    let before = terminal.backend().buffer().clone();
    ui.usage = crate::usage::tests::measured()?;
    terminal.draw(|f| presenter.render(&mut ui, f, false))?;
    assert_eq!(
        terminal.backend().buffer(),
        &before,
        "routine usage must stay in the details view"
    );
    ui.usage_pane = Some(crate::usage::Pane::default());
    terminal.draw(|f| presenter.render(&mut ui, f, true))?;
    let text = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect::<String>();
    assert!(text.contains("Usage · live session"));
    assert!(text.contains("Cache:"));
    let before = terminal.backend().buffer().clone();
    ui.usage = grapt_client::view::status::Snapshot::default();
    terminal.draw(|f| presenter.render(&mut ui, f, true))?;
    assert_ne!(
        terminal.backend().buffer(),
        &before,
        "open usage stayed stale"
    );
    Ok(())
}

#[test]
fn recovery_feedback_invalidates_cached_chrome_without_losing_draft(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut terminal = Terminal::new(TestBackend::new(40, 16))?;
    let mut ui = Ui::new(false);
    ui.status = "Connected".into();
    ui.composer.insert_str("KEPT draft");
    let mut presenter = Presenter::default();
    terminal.draw(|f| presenter.render(&mut ui, f, false))?;
    ui.feedback = Some(grapt_client::projection::feedback::Feedback::Failed {
        message: "Inspect the Session before retrying.".into(),
    });
    assert!(presenter
        .chrome
        .as_ref()
        .is_some_and(|c| !c.matches(&ui, ratatui::layout::Rect::new(0, 0, 40, 16))));
    terminal.draw(|f| presenter.render(&mut ui, f, false))?;
    let text = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect::<String>();
    assert!(text.contains("Execution failed"));
    assert!(text.contains("KEPT draft"));
    ui.feedback = None;
    terminal.draw(|f| presenter.render(&mut ui, f, false))?;
    let text = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect::<String>();
    assert!(!text.contains("Execution failed"));
    assert!(text.contains("KEPT draft"));
    Ok(())
}

#[test]
fn command_result_owns_cached_paints_until_closed() -> Result<(), Box<dyn std::error::Error>> {
    let mut terminal = Terminal::new(TestBackend::new(100, 30))?;
    let mut ui = Ui::new(false);
    ui.composer.insert_str("retained draft");
    let mut presenter = Presenter::default();
    terminal.draw(|frame| presenter.render(&mut ui, frame, false))?;
    ui.command_pane = Some(crate::command_pane::Pane::new(vec![
        "CORE COMMAND RESULT".into()
    ]));
    for input in [true, false] {
        terminal.draw(|frame| presenter.render(&mut ui, frame, input))?;
        let text: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("CORE COMMAND RESULT"));
        assert!(
            presenter.chrome.is_none(),
            "an overlay must not cache a clean conversation frame"
        );
    }
    ui.command_pane = None;
    terminal.draw(|frame| presenter.render(&mut ui, frame, true))?;
    let text: String = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(!text.contains("CORE COMMAND RESULT"));
    assert!(text.contains("retained draft"));
    Ok(())
}

#[test]
fn agent_picker_keys_leave_the_draft_close_on_escape_and_submit_nothing(
) -> Result<(), Box<dyn std::error::Error>> {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let (backend, received, _) = crate::test_support::backend();
    let agents = ["First", "Second"]
        .into_iter()
        .enumerate()
        .map(|(i, name)| {
            Ok(grapt_client::wire::AgentRow {
                id: grapt_client::wire::agent_id(&format!("agt_picker_{i}"))?,
                name: name.into(),
                description: None,
                mode: grapt_api::u3a::AgentInfoDtoMode::Primary,
                hidden: false,
                source: None,
            })
        })
        .collect::<Result<Vec<_>, grapt_client::wire::WireError>>()?;
    let mut ui = Ui::new(false);
    ui.composer.insert_str("KEPT draft");
    ui.agent_picker = Some(crate::agents::Picker::new(agents));
    for code in [KeyCode::Down, KeyCode::Char('x'), KeyCode::Up, KeyCode::Esc] {
        assert!(
            ui.agent_picker.is_some(),
            "the picker closed before {code:?}"
        );
        crate::keys::handle_key(KeyEvent::new(code, KeyModifiers::NONE), &mut ui, &backend)?;
        assert_eq!(crate::keys::draft(&ui), "KEPT draft", "after {code:?}");
    }
    assert!(ui.agent_picker.is_none(), "Escape left the picker open");
    assert!(received.try_recv().is_err(), "the picker submitted work");
    Ok(())
}

#[test]
fn agent_picker_temporarily_disables_completions_and_preserves_the_editor(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut ui = Ui::new(false);
    ui.composer.insert_str("/rew");
    ui.agent_picker = Some(crate::agents::Picker::new(Vec::new()));
    let mut presenter = Presenter::default();
    let mut terminal = Terminal::new(TestBackend::new(100, 30))?;
    terminal.draw(|frame| presenter.render(&mut ui, frame, false))?;
    assert!(!ui.mentions_enabled());
    assert!(!ui.slash.visible());
    assert_eq!(crate::keys::draft(&ui), "/rew");
    ui.agent_picker = None;
    terminal.draw(|frame| presenter.render(&mut ui, frame, false))?;
    assert!(ui.mentions_enabled());
    assert!(ui.slash.visible());
    assert_eq!(
        ui.slash.key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Tab,
            crossterm::event::KeyModifiers::NONE
        )),
        Some("ind ".into())
    );
    assert_eq!(crate::keys::draft(&ui), "/rew");
    Ok(())
}

#[test]
fn bypass_indicator_survives_pane_close_status_and_input_paints(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut terminal = Terminal::new(TestBackend::new(40, 16))?;
    let mut ui = Ui::new(false);
    ui.policy = Some("Bypass permissions on | Preset: bypass | effective: bypass".into());
    ui.bypass_permissions = true;
    ui.command_pane = Some(crate::command_pane::Pane::new(vec!["PERMISSIONS".into()]));
    let mut presenter = Presenter::default();
    terminal.draw(|frame| presenter.render(&mut ui, frame, false))?;
    ui.command_pane = None;
    for status in ["Connected", "Service reconnecting", "Connected"] {
        ui.status = status.into();
        ui.composer.insert_str("x");
        terminal.draw(|frame| presenter.render(&mut ui, frame, true))?;
        let screen = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(screen.contains("Bypass permissions on"), "{status}");
    }
    ui.policy = Some("Preset: bypass | effective: inspect".into());
    ui.bypass_permissions = false;
    terminal.draw(|frame| presenter.render(&mut ui, frame, true))?;
    let screen = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(!screen.contains("effective: inspect"));
    assert!(!screen.contains("Bypass permissions on"));
    ui.policy = Some("Preset unavailable: disconnected".into());
    terminal.draw(|frame| presenter.render(&mut ui, frame, true))?;
    let screen = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(screen.contains("Preset unavailable"));
    assert!(!screen.contains("effective: inspect"));
    Ok(())
}

#[test]
fn mail_offline_survives_pane_close_typing_and_clears_only_on_readback(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut terminal = Terminal::new(TestBackend::new(40, 16))?;
    let mut ui = Ui::new(false);
    ui.status = "Connected".into();
    let mut presenter = Presenter::default();
    terminal.draw(|frame| presenter.render(&mut ui, frame, false))?;
    // This is an input paint on a previously healthy retained canvas.
    ui.mail_attention = Some(grapt_api::u3a::MailAttentionInfo::Unavailable);
    ui.mail_recovery
        .advance(ui.mail_attention, std::time::Duration::ZERO);
    ui.mail_recovery
        .advance(ui.mail_attention, std::time::Duration::from_secs(30));
    ui.composer.insert_str("a draft");
    terminal.draw(|frame| presenter.render(&mut ui, frame, true))?;
    let screen = |terminal: &Terminal<TestBackend>| {
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
    };
    assert!(screen(&terminal).contains("offline"));
    ui.mail_attention = Some(grapt_api::u3a::MailAttentionInfo::Retrying);
    terminal.draw(|frame| presenter.render(&mut ui, frame, true))?;
    ui.mail_attention = Some(grapt_api::u3a::MailAttentionInfo::RebindRequired);
    terminal.draw(|frame| presenter.render(&mut ui, frame, true))?;
    assert!(screen(&terminal).contains("offline"));
    assert!(!screen(&terminal).contains("retrying"));
    ui.command_pane = Some(crate::command_pane::Pane::new(vec!["STATUS".into()]));
    terminal.draw(|frame| presenter.render(&mut ui, frame, false))?;
    ui.command_pane = None;
    ui.composer.insert_str(" still here");
    terminal.draw(|frame| presenter.render(&mut ui, frame, true))?;
    assert!(screen(&terminal).contains("offline"));
    assert_eq!(crate::keys::draft(&ui), "a draft still here");
    assert_eq!(
        ui.status, "Connected",
        "mail availability is independent of the service connection"
    );
    ui.mail_attention = None;
    terminal.draw(|frame| presenter.render(&mut ui, frame, true))?;
    assert!(!screen(&terminal).contains("offline"));
    Ok(())
}

#[test]
fn paused_mail_minute_invalidates_retained_chrome_without_other_input() {
    let mut ui = Ui::new(false);
    ui.mail_attention = Some(grapt_api::u3a::MailAttentionInfo::Stopped);
    ui.mail_recovery
        .advance(ui.mail_attention, std::time::Duration::ZERO);
    let area = Rect::new(0, 0, 80, 24);
    let chrome = Chrome::capture(&ui, area);
    assert!(chrome.matches(&ui, area));
    ui.mail_recovery
        .advance(ui.mail_attention, std::time::Duration::from_secs(60));
    assert!(!chrome.matches(&ui, area));
}

#[test]
fn the_overlay_painted_is_the_one_keys_reach_and_closing_it_leaves_no_ghost(
) -> Result<(), Box<dyn std::error::Error>> {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let (backend, _received, _) = crate::test_support::backend();
    let session = grapt_client::wire::session_id("ses_overlay")?;
    let grants = || {
        let (policy, notice) = (String::new(), String::new());
        let rows = Err("GRANTS".into());
        let snapshot = crate::grants::Snapshot {
            session: session.clone(),
            rows,
            policy,
            notice,
        };
        Some(crate::grants::Pane::new(snapshot))
    };
    let command = || Some(crate::command_pane::Pane::new(vec!["COMMAND PANE".into()]));
    let mut terminal = ratatui::Terminal::new(TestBackend::new(60, 18))?;
    let (mut ui, mut presenter) = (Ui::new(false), Presenter::default());
    let mut paint = |ui: &mut Ui| -> Result<String, Box<dyn std::error::Error>> {
        let frame = terminal.draw(|frame| presenter.render(ui, frame, false))?;
        Ok(frame
            .buffer
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect())
    };
    // The panes opened, then what is painted on top before each Esc.
    let rows: [(_, _, _, &[&str]); 3] = [
        (grants(), None, command(), &["GRANTS", "COMMAND"]),
        (
            None,
            Some(Default::default()),
            command(),
            &["live session", "COMMAND"],
        ),
        (grants(), None, None, &["GRANTS"]),
    ];
    for (grants, usage, command, shown) in rows {
        (ui.grants_pane, ui.usage_pane, ui.command_pane) = (grants, usage, command);
        for &top in shown {
            let painted = paint(&mut ui)?;
            assert!(painted.contains(top), "{top} is not on top");
            assert!(
                top == "COMMAND" || !painted.contains("COMMAND PANE"),
                "under {top}"
            );
            let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
            crate::keys::handle_key(esc, &mut ui, &backend)?;
        }
        assert!(ui.overlay().is_none());
        assert!(
            !paint(&mut ui)?.contains(shown[0]),
            "a closed pane stayed painted"
        );
    }
    let chord = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
    crate::keys::handle_at(chord, &mut ui, &backend, std::time::Duration::ZERO)?;
    let wait = ui
        .chords
        .wait(std::time::Duration::from_millis(400), &ui.bindings);
    assert_eq!(
        wait,
        Some(std::time::Duration::from_millis(600)),
        "an idle loop wakes to expire it"
    );
    Ok(())
}
