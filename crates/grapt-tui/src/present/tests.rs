use super::*;
use grapt_client::{SharedSlice, SliceKind};
use ratatui::backend::TestBackend;

fn row(text: &str) -> SharedSlice {
    crate::test_support::slice(SliceKind::User, 0, text, true)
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
    let single_line = ui.layout.composer_area;
    ui.input.composer.insert_str("first\nsecond");
    terminal.draw(|frame| presenter.render(&mut ui, frame, true))?;
    assert!(ui.layout.composer_area.height > single_line.height);
    assert_eq!(presenter.composer, ui.layout.composer_area);
    terminal.backend_mut().resize(80, 24);
    terminal.draw(|frame| presenter.render(&mut ui, frame, true))?;
    assert_eq!(
        presenter.canvas.as_ref().map(|b| b.area),
        Some(Rect::new(0, 0, 80, 24))
    );
    Ok(())
}

#[test]
fn a_light_frame_leaves_no_terminal_colour_and_dark_keeps_it(
) -> Result<(), Box<dyn std::error::Error>> {
    let reset = |terminal: &Terminal<TestBackend>| {
        let buffer = terminal.backend().buffer();
        buffer
            .content
            .iter()
            .filter(|cell| {
                cell.bg == ratatui::style::Color::Reset || cell.fg == ratatui::style::Color::Reset
            })
            .count()
    };
    let mut terminal = Terminal::new(TestBackend::new(80, 24))?;
    let mut ui = Ui::new(true);
    let mut presenter = Presenter::default();
    terminal.draw(|f| presenter.render(&mut ui, f, false))?;
    assert_eq!(reset(&terminal), 0, "light canvas");
    ui.input.composer.insert_str("typed");
    terminal.draw(|f| presenter.render(&mut ui, f, true))?;
    assert_eq!(reset(&terminal), 0, "light composer repaint");
    ui.modal = Some(crate::ui::ActiveModal::Usage(crate::usage::Pane::default()));
    terminal.draw(|f| presenter.render(&mut ui, f, false))?;
    assert!(crate::test_support::screen(&terminal).contains("Config"));
    assert_eq!(reset(&terminal), 0, "light F4 hub");
    let mut dark = Ui::new(false);
    terminal.draw(|f| Presenter::default().render(&mut dark, f, false))?;
    assert_eq!(
        terminal.backend().buffer()[(0, 0)].bg,
        ratatui::style::Color::Reset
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
    ui.usage.edit().snapshot = crate::usage::tests::measured()?;
    terminal.draw(|f| presenter.render(&mut ui, f, false))?;
    assert_eq!(
        terminal.backend().buffer(),
        &before,
        "routine usage must stay in the details view"
    );
    let mut pane = crate::usage::Pane::default();
    // The live usage rows follow the session rows: End reaches them.
    let _ = pane.key(crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::End,
        crossterm::event::KeyModifiers::NONE,
    ));
    ui.modal = Some(crate::ui::ActiveModal::Usage(pane));
    terminal.draw(|f| presenter.render(&mut ui, f, true))?;
    let text = crate::test_support::screen(&terminal);
    // F4 opens on its Status tab, whose details carry the live usage rows.
    assert!(text.contains("Status") && text.contains("Config"), "{text}");
    assert!(text.contains("Cache:"));
    let before = terminal.backend().buffer().clone();
    ui.usage.edit().snapshot = grapt_client::view::status::Snapshot::default();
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
    ui.input.composer.insert_str("KEPT draft");
    let mut presenter = Presenter::default();
    terminal.draw(|f| presenter.render(&mut ui, f, false))?;
    ui.session.edit().feedback = Some(grapt_client::projection::feedback::Feedback::Failed {
        message: "Inspect the Session before retrying.".into(),
    });
    assert!(presenter
        .chrome
        .as_ref()
        .is_some_and(|c| *c != Chrome::capture(&ui, ratatui::layout::Rect::new(0, 0, 40, 16))));
    terminal.draw(|f| presenter.render(&mut ui, f, false))?;
    let text = crate::test_support::screen(&terminal);
    assert!(text.contains("Execution failed"));
    assert!(text.contains("KEPT draft"));
    ui.session.edit().feedback = None;
    terminal.draw(|f| presenter.render(&mut ui, f, false))?;
    let text = crate::test_support::screen(&terminal);
    assert!(!text.contains("Execution failed"));
    assert!(text.contains("KEPT draft"));
    Ok(())
}

#[test]
fn command_result_owns_cached_paints_until_closed() -> Result<(), Box<dyn std::error::Error>> {
    let mut terminal = Terminal::new(TestBackend::new(100, 30))?;
    let mut ui = Ui::new(false);
    ui.input.composer.insert_str("retained draft");
    let mut presenter = Presenter::default();
    terminal.draw(|frame| presenter.render(&mut ui, frame, false))?;
    ui.modal = Some(crate::test_support::command(vec![
        "CORE COMMAND RESULT".into()
    ]));
    for input in [true, false] {
        terminal.draw(|frame| presenter.render(&mut ui, frame, input))?;
        let text = crate::test_support::screen(&terminal);
        assert!(text.contains("CORE COMMAND RESULT"));
        assert!(
            presenter.chrome.is_none(),
            "an overlay must not cache a clean conversation frame"
        );
    }
    ui.modal = None;
    terminal.draw(|frame| presenter.render(&mut ui, frame, true))?;
    let text = crate::test_support::screen(&terminal);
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
                mode: grapt_api::wire::AgentInfoDtoMode::Primary,
                hidden: false,
                source: None,
            })
        })
        .collect::<Result<Vec<_>, grapt_client::wire::WireError>>()?;
    let mut ui = Ui::new(false);
    ui.input.composer.insert_str("KEPT draft");
    ui.modal = Some(crate::test_support::agents(agents));
    for code in [KeyCode::Down, KeyCode::Char('x'), KeyCode::Up, KeyCode::Esc] {
        assert!(
            matches!(ui.modal, Some(crate::ui::ActiveModal::Agents(_))),
            "the picker closed before {code:?}"
        );
        crate::keys::handle_key(KeyEvent::new(code, KeyModifiers::NONE), &mut ui, &backend)?;
        assert_eq!(crate::keys::draft(&ui), "KEPT draft", "after {code:?}");
    }
    assert!(ui.modal.is_none(), "Escape left the picker open");
    assert!(received.try_recv().is_err(), "the picker submitted work");
    Ok(())
}

#[test]
fn agent_picker_temporarily_disables_completions_and_preserves_the_editor(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut ui = Ui::new(false);
    ui.input.composer.insert_str("/rew");
    ui.modal = Some(crate::test_support::agents(Vec::new()));
    let mut presenter = Presenter::default();
    let mut terminal = Terminal::new(TestBackend::new(100, 30))?;
    terminal.draw(|frame| presenter.render(&mut ui, frame, false))?;
    assert!(!ui.mentions_enabled());
    assert!(!ui.input.slash.visible());
    assert_eq!(crate::keys::draft(&ui), "/rew");
    ui.modal = None;
    terminal.draw(|frame| presenter.render(&mut ui, frame, false))?;
    assert!(ui.mentions_enabled());
    assert!(ui.input.slash.visible());
    assert_eq!(
        ui.input.slash.key(crossterm::event::KeyEvent::new(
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
    ui.permissions.edit().policy =
        Some("Bypass permissions on | Preset: bypass | effective: bypass".into());
    ui.permissions.edit().bypass_permissions = true;
    ui.modal = Some(crate::test_support::command(vec!["PERMISSIONS".into()]));
    let mut presenter = Presenter::default();
    terminal.draw(|frame| presenter.render(&mut ui, frame, false))?;
    ui.modal = None;
    for status in ["Connected", "Service reconnecting", "Connected"] {
        ui.status = status.into();
        ui.input.composer.insert_str("x");
        terminal.draw(|frame| presenter.render(&mut ui, frame, true))?;
        let screen = crate::test_support::screen(&terminal);
        assert!(screen.contains("Bypass permissions on"), "{status}");
    }
    ui.permissions.edit().policy = Some("Preset: bypass | effective: inspect".into());
    ui.permissions.edit().bypass_permissions = false;
    terminal.draw(|frame| presenter.render(&mut ui, frame, true))?;
    let screen = crate::test_support::screen(&terminal);
    assert!(!screen.contains("effective: inspect"));
    assert!(!screen.contains("Bypass permissions on"));
    ui.permissions.edit().policy = Some("Preset unavailable: disconnected".into());
    terminal.draw(|frame| presenter.render(&mut ui, frame, true))?;
    let screen = crate::test_support::screen(&terminal);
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
    ui.workspace.edit().mail_attention = Some(grapt_api::wire::MailAttentionInfo::Unavailable);
    ui.workspace
        .update(|workspace| workspace.advance_mail(std::time::Duration::ZERO));
    ui.workspace
        .update(|workspace| workspace.advance_mail(std::time::Duration::from_secs(30)));
    ui.input.composer.insert_str("a draft");
    terminal.draw(|frame| presenter.render(&mut ui, frame, true))?;
    let screen = |terminal: &Terminal<TestBackend>| crate::test_support::screen(terminal);
    assert!(screen(&terminal).contains("offline"));
    ui.workspace.edit().mail_attention = Some(grapt_api::wire::MailAttentionInfo::Retrying);
    terminal.draw(|frame| presenter.render(&mut ui, frame, true))?;
    ui.workspace.edit().mail_attention = Some(grapt_api::wire::MailAttentionInfo::RebindRequired);
    terminal.draw(|frame| presenter.render(&mut ui, frame, true))?;
    assert!(screen(&terminal).contains("offline"));
    assert!(!screen(&terminal).contains("retrying"));
    ui.modal = Some(crate::test_support::command(vec!["STATUS".into()]));
    terminal.draw(|frame| presenter.render(&mut ui, frame, false))?;
    ui.modal = None;
    ui.input.composer.insert_str(" still here");
    terminal.draw(|frame| presenter.render(&mut ui, frame, true))?;
    assert!(screen(&terminal).contains("offline"));
    assert_eq!(crate::keys::draft(&ui), "a draft still here");
    assert_eq!(
        ui.status, "Connected",
        "mail availability is independent of the service connection"
    );
    ui.workspace.edit().mail_attention = None;
    terminal.draw(|frame| presenter.render(&mut ui, frame, true))?;
    assert!(!screen(&terminal).contains("offline"));
    Ok(())
}

#[test]
fn paused_mail_minute_invalidates_retained_chrome_without_other_input() {
    let mut ui = Ui::new(false);
    ui.workspace.edit().mail_attention = Some(grapt_api::wire::MailAttentionInfo::Stopped);
    ui.workspace
        .update(|workspace| workspace.advance_mail(std::time::Duration::ZERO));
    let area = Rect::new(0, 0, 80, 24);
    let chrome = Chrome::capture(&ui, area).into_owned();
    assert!(chrome == Chrome::capture(&ui, area));
    ui.workspace
        .update(|workspace| workspace.advance_mail(std::time::Duration::from_secs(60)));
    assert!(chrome != Chrome::capture(&ui, area));
}

#[test]
fn branch_seats_outbox_and_live_compaction_invalidate_retained_chrome(
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::backend::stateengine::{ProjectRow, Seat, SeatActivity};
    let (backend, _received, _) = crate::test_support::backend();
    let area = Rect::new(0, 0, 80, 24);
    let mut ui = Ui::new(false);
    let mut snapshot = ui.workspace.stateengine.clone();
    snapshot.available = true;
    snapshot.active_project = Some(ProjectRow {
        id: "prj_app".into(),
        name: "app".into(),
        root: None,
        agents_running: None,
        owner_unread: None,
        errors: 0,
    });
    let seat = Seat {
        id: "ag_rev".into(),
        name: "reviewer".into(),
        role: None,
        provider: "codex".into(),
        model: None,
        activity: SeatActivity::Idle,
    };
    snapshot.seats.push(seat.clone());
    let chrome = Chrome::capture(&ui, area).into_owned();
    ui.workspace.set(
        |workspace| &mut workspace.git_branch,
        Some("feature".into()),
    );
    assert!(chrome != Chrome::capture(&ui, area), "a branch change");

    let chrome = Chrome::capture(&ui, area).into_owned();
    assert!(ui.stateengine_update(snapshot));
    assert!(
        chrome != Chrome::capture(&ui, area),
        "a StateEngine snapshot"
    );

    let chrome = Chrome::capture(&ui, area).into_owned();
    crate::ui_ops::seat_view::open(&mut ui, &backend, &seat);
    assert!(ui.workspace.seat_view.is_some());
    assert!(chrome != Chrome::capture(&ui, area), "opening a seat view");

    let chrome = Chrome::capture(&ui, area).into_owned();
    let status = ui.status.clone();
    crate::ui_ops::seat_view::submit(&mut ui, &backend, "hello");
    ui.status = status;
    assert!(
        chrome != Chrome::capture(&ui, area),
        "a message queued to a seat"
    );

    let chrome = Chrome::capture(&ui, area).into_owned();
    assert!(crate::ui_ops::seat_view::close(&mut ui, &backend));
    assert!(chrome != Chrome::capture(&ui, area), "closing a seat view");

    let chrome = Chrome::capture(&ui, area).into_owned();
    assert!(ui.transcript.observe_compacting(true));
    assert!(chrome != Chrome::capture(&ui, area), "a live compaction");
    let chrome = Chrome::capture(&ui, area).into_owned();
    assert!(ui.transcript.observe_compacting(false));
    assert!(
        chrome != Chrome::capture(&ui, area),
        "a finished compaction"
    );
    Ok(())
}

#[test]
fn an_update_pass_that_changes_nothing_keeps_the_retained_chrome() {
    let area = Rect::new(0, 0, 80, 24);
    let mut ui = Ui::new(false);
    let chrome = Chrome::capture(&ui, area).into_owned();
    assert!(!ui.publish_command_result(None));
    assert!(!ui.settle_deferred_receipt());
    assert!(!ui.stateengine_update(ui.workspace.stateengine.clone()));
    assert!(chrome == Chrome::capture(&ui, area));
}

#[test]
fn the_modal_painted_is_the_one_keys_reach_and_closing_it_leaves_no_ghost(
) -> Result<(), Box<dyn std::error::Error>> {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let (backend, _received, _) = crate::test_support::backend();
    let session = grapt_client::wire::session_id("ses_overlay")?;
    let grants = || {
        let (policy, notice) = (String::new(), String::new());
        let refusal = grapt_client::ClientError::InvalidInput("GRANTS");
        let rows = Err(std::sync::Arc::new(refusal.into()));
        let snapshot = crate::grants::Snapshot {
            session: session.clone(),
            rows,
            policy,
            notice,
        };
        crate::ui::ActiveModal::Grants(crate::grants::Pane::new(snapshot))
    };
    let usage = || crate::ui::ActiveModal::Usage(crate::usage::Pane::default());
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
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    // One modal paints alone; Esc closes it and leaves no ghost of it.
    let rows: [(crate::ui::ActiveModal, &str); 3] = [
        (grants(), "GRANTS"),
        (usage(), "Stats   Config"),
        (
            crate::test_support::command(vec!["COMMAND PANE".into()]),
            "COMMAND PANE",
        ),
    ];
    for (modal, shown) in rows {
        ui.modal = Some(modal);
        let painted = paint(&mut ui)?;
        assert!(painted.contains(shown), "{shown} is not painted");
        crate::keys::handle_key(esc, &mut ui, &backend)?;
        assert!(ui.modal.is_none());
        assert!(
            !paint(&mut ui)?.contains(shown),
            "a closed modal stayed painted"
        );
    }
    // A modal opened over another replaces it: the slot holds one.
    ui.modal = Some(grants());
    assert!(paint(&mut ui)?.contains("GRANTS"));
    crate::keys::handle_key(
        KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
        &mut ui,
        &backend,
    )?;
    assert!(matches!(ui.modal, Some(crate::ui::ActiveModal::Palette(_))));
    let painted = paint(&mut ui)?;
    assert!(
        painted.contains("Palette") && !painted.contains("GRANTS"),
        "the replacement did not take the screen"
    );
    crate::keys::handle_key(esc, &mut ui, &backend)?;
    assert!(ui.modal.is_none());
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

#[test]
fn a_focused_question_paints_answers_live() -> Result<(), Box<dyn std::error::Error>> {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let mut terminal = Terminal::new(TestBackend::new(80, 24))?;
    let mut ui = Ui::new(false);
    let session = grapt_client::wire::session_id("ses_live_answer")?;
    ui.forms.update(
        Some(session.clone()),
        None,
        vec![crate::test_support::question("frm_live_answer", &session)?],
    );
    assert!(ui.forms.focused);
    let mut presenter = Presenter::default();
    terminal.draw(|frame| presenter.render(&mut ui, frame, true))?;
    for ch in "yes".chars() {
        ui.forms
            .key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    terminal.draw(|frame| presenter.render(&mut ui, frame, true))?;
    let screen = crate::test_support::screen(&terminal);
    assert!(
        screen.contains("yes"),
        "the typed answer stayed stale: {screen}"
    );
    Ok(())
}

/// Questions come and go while nothing else changes. Neither fast path may keep
/// a canvas that hides one, miscounts them or shows one that is gone.
#[test]
fn waiting_questions_repaint_a_retained_canvas_and_stay_clickable(
) -> Result<(), Box<dyn std::error::Error>> {
    use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use grapt_client::wire;
    use ratatui::layout::Position;
    let asked = |id: &str| {
        let form = serde_json::json!({"data":{"id":id,"sessionID":"ses_row","title":"Questions",
            "metadata":{"kind":"request_user_input","delivery":"async"},
            "fields":[{"key":"color","title":"Color","description":"Which color?",
                "type":"string","required":true,"custom":true,
                "options":[{"value":"Red","label":"Red","description":"red"}]}]}});
        wire::decode_form(form.to_string().as_bytes())
    };
    fn row(terminal: &Terminal<TestBackend>) -> Option<Position> {
        let buffer = terminal.backend().buffer();
        let on_row = |at: &Position| {
            let line = (at.x..buffer.area.right()).map(|x| buffer[(x, at.y)].symbol());
            line.collect::<String>().starts_with("click or F6")
        };
        buffer.area.positions().find(on_row)
    }
    fn press(at: Position, ui: &mut Ui) -> bool {
        let event = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: at.x,
            row: at.y,
            modifiers: KeyModifiers::NONE,
        };
        crate::mouse::handle(event, ui);
        let opened = ui.question_shown();
        if opened {
            let escape = crossterm::event::KeyCode::Esc;
            ui.forms
                .key(crossterm::event::KeyEvent::new(escape, KeyModifiers::NONE));
        }
        opened
    }
    for typing in [false, true] {
        let mut terminal = Terminal::new(TestBackend::new(80, 24))?;
        let mut ui = Ui::new(false);
        ui.input.composer.insert_str("KEPT draft");
        let mut presenter = Presenter::default();
        terminal.draw(|f| presenter.render(&mut ui, f, false))?;
        assert!(presenter.chrome.is_some(), "no canvas was retained");
        assert_eq!(row(&terminal), None);
        let session = wire::session_id("ses_row")?;
        let mut at = Position::default();
        for (listed, says) in [
            (vec!["frm_one"], "1 question waiting"),
            (vec!["frm_one", "frm_two"], "2 questions waiting"),
            // The first was withdrawn, then the last gave way to another.
            (vec!["frm_two"], "1 question waiting"),
            (vec!["frm_three"], "1 question waiting"),
        ] {
            let rows = listed
                .iter()
                .map(|id| asked(id))
                .collect::<Result<_, _>>()?;
            ui.forms.update(Some(session.clone()), None, rows);
            terminal.draw(|f| presenter.render(&mut ui, f, typing))?;
            let text = crate::test_support::screen(&terminal);
            assert!(text.contains(says), "{listed:?} {typing}: {text}");
            at = row(&terminal).ok_or("row")?;
            assert!(press(at, &mut ui), "{listed:?} {typing}: a dead row");
            assert!(!ui.question_shown());
            terminal.draw(|f| presenter.render(&mut ui, f, typing))?;
            assert_eq!(row(&terminal), Some(at));
        }
        ui.forms.update(Some(session), None, Vec::new());
        terminal.draw(|f| presenter.render(&mut ui, f, typing))?;
        assert_eq!(
            row(&terminal),
            None,
            "{typing}: a withdrawn question stayed"
        );
        assert!(!press(at, &mut ui));
        assert_eq!(crate::keys::draft(&ui), "KEPT draft");
    }
    Ok(())
}
