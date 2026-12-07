use super::*;
use crate::{
    backend::{
        commands::{Completion, View},
        Backend,
    },
    keys,
    ui::{ActiveModal, Ui},
};
use crossterm::event::{KeyEvent, KeyModifiers};
use ratatui::{backend::TestBackend, Terminal};
use std::sync::mpsc;
type TestResult = Result<(), Box<dyn std::error::Error>>;
fn completion(
    text: &str,
    consume: bool,
    replacement: Option<String>,
    view: Option<View>,
) -> Completion {
    Completion {
        prepared_prompt: None,
        prepared_files: Vec::new(),
        text: text.into(),
        session: None,
        consume,
        replacement,
        view,
        notice: "test".into(),
        sent: false,
        read: None,
        change: None,
        setting: None,
        content: None,
        effect: crate::backend::commands::Effect::None,
    }
}
#[test]
fn completion_consumes_only_its_original_draft_and_refused_init_expands_only_that_draft() {
    for edited in [false, true] {
        let mut ui = Ui::new(false);
        ui.composer.insert_str("/init");
        ui.pending = Some("/init".into());
        if edited {
            ui.composer.insert_str(" new draft");
        }
        let before = keys::draft(&ui);
        ui.command_update(completion(
            "/init",
            false,
            Some("EXPANDED guidance".into()),
            None,
        ));
        assert!(ui.pending.is_none());
        assert_eq!(
            keys::draft(&ui),
            if edited {
                before.as_str()
            } else {
                "EXPANDED guidance"
            }
        );
    }
    let mut ui = Ui::new(false);
    ui.composer.insert_str("/status edited");
    ui.command_update(completion("/status", true, None, Some(View::Status)));
    assert_eq!(keys::draft(&ui), "/status edited");
    assert!(matches!(ui.modal, Some(crate::ui::ActiveModal::Usage(_))));
    ui.command_update(completion("/status edited", true, None, None));
    assert!(keys::draft(&ui).is_empty());
}
#[test]
fn pane_scrolls_resizes_reaches_tail_and_keeps_editor_keys_and_paste_out() -> TestResult {
    let (commands, rx) = crate::command_channel();
    let updates = crate::backend::Handoff::default();
    let (wake, _) = mpsc::sync_channel(1);
    let backend = Backend {
        commands,
        updates,
        wake,
    };
    let mut ui = Ui::new(false);
    ui.composer.insert_str("KEEP 中 draft");
    let cursor = ui.composer.cursor();
    let rows = (0..100)
        .map(|i| format!("line {i} with 中 and a long readable explanation"))
        .chain(["TAIL result".into()])
        .collect();
    ui.modal = Some(crate::test_support::command(rows));
    for (width, height) in [(40, 16), (100, 30), (9, 7), (1, 1)] {
        let mut terminal = Terminal::new(TestBackend::new(width, height))?;
        terminal.draw(|frame| ui.draw(frame))?;
        keys::handle_key(
            KeyEvent::new(KeyCode::End, KeyModifiers::NONE),
            &mut ui,
            &backend,
        )?;
        terminal.draw(|frame| ui.draw(frame))?;
        if width > 30 {
            let text = crate::test_support::screen(&terminal);
            assert!(text.contains("TAIL result"), "{text}");
        }
    }
    for code in [
        KeyCode::Char('x'),
        KeyCode::Enter,
        KeyCode::F(3),
        KeyCode::Up,
        KeyCode::Home,
    ] {
        keys::handle_key(KeyEvent::new(code, KeyModifiers::NONE), &mut ui, &backend)?;
    }
    assert!(!keys::paste("HIDDEN paste", &mut ui));
    assert_eq!(keys::draft(&ui), "KEEP 中 draft");
    assert_eq!(ui.composer.cursor(), cursor);
    assert!(rx.try_recv().is_err());
    keys::handle_key(
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        &mut ui,
        &backend,
    )?;
    assert!(ui.modal.is_none());
    assert!(keys::paste(" visible", &mut ui));
    Ok(())
}
#[test]
fn result_memory_and_narrow_wrapping_are_bounded_and_say_when_truncated() -> TestResult {
    let mut pane = Pane::new(vec!["中".repeat(MAX_BYTES)]);
    assert!(pane.rows.iter().map(String::len).sum::<usize>() <= MAX_BYTES + TRUNCATED.len());
    assert_eq!(pane.rows.last().map(String::as_str), Some(TRUNCATED));
    let mut terminal = Terminal::new(TestBackend::new(1, 7))?;
    terminal.draw(|frame| pane.draw(frame, frame.area(), Palette::new(false)))?;
    assert!(pane.wrapped.len() <= MAX_WRAPPED + 1);
    assert_eq!(pane.wrapped.last().map(String::as_str), Some(TRUNCATED));
    Ok(())
}

#[test]
fn a_selected_session_outside_the_picker_drives_interrupt_and_clears_old_results() -> TestResult {
    let (commands, rx) = crate::command_channel();
    let updates = crate::backend::Handoff::default();
    let (wake, _) = mpsc::sync_channel(1);
    let backend = Backend {
        commands,
        updates,
        wake,
    };
    let mut ui = Ui::new(false);
    ui.composer.insert_str("KEEP pending edit");
    ui.pending = Some("/diff".into());
    ui.session_update(
        Some(grapt_client::wire::session_id("ses_first_visible")?),
        false,
    );
    ui.modal = Some(crate::ui::ActiveModal::Models(
        crate::models::Picker::default(),
    ));
    ui.session_update(
        Some(grapt_client::wire::session_id("ses_hidden_current")?),
        true,
    );
    assert!(
        ui.agents.is_empty(),
        "the selected session is not in the bounded picker page"
    );
    assert!(ui.running());
    assert!(ui.modal.is_none());
    // A later switch clears an open command pane the same way.
    ui.modal = Some(crate::test_support::command(vec![
        "old workspace result".into()
    ]));
    ui.session_update(
        Some(grapt_client::wire::session_id("ses_next_switch")?),
        true,
    );
    assert!(ui.modal.is_none());
    assert_eq!(keys::draft(&ui), "KEEP pending edit");
    assert_eq!(ui.pending.as_deref(), Some("/diff"));
    keys::handle_key(
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        &mut ui,
        &backend,
    )?;
    assert!(matches!(
        rx.try_recv()?,
        crate::backend::Command::InterruptAndResume(_)
    ));
    assert!(ui.modal.is_none());
    ui.session_update(
        Some(grapt_client::wire::session_id("ses_next_switch")?),
        false,
    );
    assert!(!ui.running());
    Ok(())
}

#[test]
fn command_feedback_stays_visible_at_narrow_widths() -> TestResult {
    for width in [40, 80, 120] {
        let mut ui = Ui::new(false);
        ui.composer.insert_str("/new extra");
        ui.status = "Use /new to start a session with the selected agent, model and effort.".into();
        let mut terminal = Terminal::new(TestBackend::new(width, 24))?;
        terminal.draw(|frame| ui.draw(frame))?;
        let text = crate::test_support::screen(&terminal);
        assert!(text.contains("Use /new to start"), "{width}: {text}");
        assert_eq!(keys::draft(&ui), "/new extra");
    }
    Ok(())
}

#[test]
fn delayed_results_keep_a_filtered_palette() -> TestResult {
    let mut ui = Ui::new(false);
    ui.modal = Some(ActiveModal::Palette(
        crate::command_palette::Picker::default(),
    ));
    for ch in "dif".chars() {
        crate::command_palette::key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            None,
            &mut ui,
        );
    }
    // A delayed roster, a status-only notice and a held read all land late.
    ui.roster_update(Vec::new());
    ui.command_update(completion(
        "/mcp",
        false,
        None,
        Some(View::Notice("MCP resource 503".into())),
    ));
    ui.command_update(completion(
        "/diff",
        false,
        None,
        Some(View::Text(vec!["DIFF rows".into()])),
    ));
    assert!(matches!(ui.modal, Some(ActiveModal::Palette(_))));
    assert_eq!(ui.command_notice.as_deref(), Some("MCP resource 503"));
    let mut terminal = Terminal::new(TestBackend::new(100, 30))?;
    terminal.draw(|frame| ui.draw(frame))?;
    let text = crate::test_support::screen(&terminal);
    assert!(
        text.contains("Search: dif"),
        "the filter was clobbered: {text}"
    );
    // A confirmed effect is never dropped behind the palette: its receipt
    // waits, and surfaces when the user's modal closes.
    let rows = vec!["PRESET author".to_owned()];
    let mut receipt = completion("/permissions", true, None, Some(View::Text(rows)));
    receipt.effect = crate::backend::commands::Effect::Applied;
    ui.command_update(receipt);
    assert!(matches!(ui.modal, Some(ActiveModal::Palette(_))));
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    crate::command_palette::key(esc, None, &mut ui);
    assert!(ui.modal.is_none());
    assert!(ui.settle_deferred_receipt());
    assert!(matches!(ui.modal, Some(ActiveModal::Command { .. })));
    terminal.draw(|frame| ui.draw(frame))?;
    let text = crate::test_support::screen(&terminal);
    assert!(text.contains("PRESET author"), "{text}");
    // With the slot free, the same results still open their views.
    ui.modal = None;
    ui.command_update(completion(
        "/diff",
        false,
        None,
        Some(View::Text(vec!["DIFF rows".into()])),
    ));
    assert!(matches!(ui.modal, Some(ActiveModal::Command { .. })));
    ui.modal = None;
    ui.roster_update(Vec::new());
    assert!(matches!(ui.modal, Some(ActiveModal::Agents(_))));
    Ok(())
}
