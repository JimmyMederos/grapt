use super::*;
use crate::{
    backend::commands::{Completion, View},
    keys,
    test_support::esc,
    ui::{ActiveModal, Ui},
};
use crossterm::event::{KeyEvent, KeyModifiers};
use ratatui::{backend::TestBackend, Terminal};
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
        shell: None,
    }
}

/// A confirmed effect's receipt, as the palette-deferral path receives it.
fn applied_receipt(
    text: &str,
    row: &str,
    session: Option<grapt_client::wire::SessionWireId>,
) -> Completion {
    let mut receipt = completion(text, true, None, Some(View::Text(vec![row.to_owned()])));
    receipt.effect = crate::backend::commands::Effect::Applied;
    receipt.session = session;
    receipt
}

/// The painted screen after one draw at the given size.
fn drawn(ui: &mut Ui, width: u16, height: u16) -> crate::test_support::Result<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height))?;
    terminal.draw(|frame| ui.draw(frame))?;
    Ok(crate::test_support::screen(&terminal))
}

/// The character key event a test types.
fn typed(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)
}

/// The open command palette modal.
fn palette() -> ActiveModal {
    ActiveModal::Palette(crate::command_palette::Picker::default())
}
#[test]
fn completion_consumes_only_its_original_draft_and_refused_init_expands_only_that_draft() {
    for edited in [false, true] {
        let mut ui = Ui::new(false);
        ui.input.composer.insert_str("/init");
        ui.input.pending = Some("/init".into());
        if edited {
            ui.input.composer.insert_str(" new draft");
        }
        let before = keys::draft(&ui);
        ui.command_update(completion(
            "/init",
            false,
            Some("EXPANDED guidance".into()),
            None,
        ));
        assert!(ui.input.pending.is_none());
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
    ui.input.composer.insert_str("/status edited");
    ui.command_update(completion("/status", true, None, Some(View::Status)));
    assert_eq!(keys::draft(&ui), "/status edited");
    assert!(matches!(ui.modal, Some(crate::ui::ActiveModal::Usage(_))));
    ui.command_update(completion("/status edited", true, None, None));
    assert!(keys::draft(&ui).is_empty());
}
#[test]
fn pane_scrolls_resizes_reaches_tail_and_keeps_editor_keys_and_paste_out() -> TestResult {
    let (backend, rx, _ready) = crate::test_support::backend();
    let mut ui = Ui::new(false);
    ui.input.composer.insert_str("KEEP 中 draft");
    let cursor = ui.input.composer.cursor();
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
    assert_eq!(ui.input.composer.cursor(), cursor);
    assert!(rx.try_recv().is_err());
    keys::handle_key(esc(), &mut ui, &backend)?;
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
    let (backend, rx, _ready) = crate::test_support::backend();
    let mut ui = Ui::new(false);
    ui.input.composer.insert_str("KEEP pending edit");
    ui.input.pending = Some("/diff".into());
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
        ui.session.agents.is_empty(),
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
    assert_eq!(ui.input.pending.as_deref(), Some("/diff"));
    keys::handle_key(esc(), &mut ui, &backend)?;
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
        ui.input.composer.insert_str("/new extra");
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
    ui.modal = Some(palette());
    for ch in "dif".chars() {
        crate::keys::palette_key(typed(ch), None, &mut ui);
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
    assert_eq!(
        ui.notices.command_notice.as_deref(),
        Some("MCP resource 503")
    );
    let text = drawn(&mut ui, 100, 30)?;
    assert!(text.contains("> dif"), "the filter was clobbered: {text}");
    // A confirmed effect is never dropped behind the palette: its receipt
    // waits, and surfaces when the user's modal closes.
    let rows = vec!["PRESET author".to_owned()];
    let mut receipt = completion("/permissions", true, None, Some(View::Text(rows)));
    receipt.effect = crate::backend::commands::Effect::Applied;
    ui.command_update(receipt);
    assert!(matches!(ui.modal, Some(ActiveModal::Palette(_))));
    crate::keys::palette_key(esc(), None, &mut ui);
    assert!(ui.modal.is_none());
    assert!(ui.settle_deferred_receipt());
    assert!(matches!(ui.modal, Some(ActiveModal::Command { .. })));
    let text = drawn(&mut ui, 100, 30)?;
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

#[test]
fn a_session_switch_retires_the_former_sessions_deferred_receipt() -> TestResult {
    let mut ui = Ui::new(false);
    ui.session_update(Some(grapt_client::wire::session_id("ses_origin")?), false);
    ui.modal = Some(palette());
    ui.command_update(applied_receipt(
        "/preset",
        "ORIGIN receipt",
        Some(grapt_client::wire::session_id("ses_origin")?),
    ));
    // The palette keeps the receipt waiting…
    assert!(!ui.settle_deferred_receipt());
    // …but leaving its session retires it: it surfaces in no other session.
    ui.session_update(Some(grapt_client::wire::session_id("ses_next")?), false);
    crate::keys::palette_key(esc(), None, &mut ui);
    assert!(ui.modal.is_none());
    assert!(!ui.settle_deferred_receipt());
    let text = drawn(&mut ui, 100, 30)?;
    assert!(!text.contains("ORIGIN receipt"), "{text}");
    Ok(())
}

#[test]
fn prior_session_safety_waits_for_the_filtered_palette_to_close() -> TestResult {
    let (backend, _, _) = crate::test_support::backend();
    let mut ui = Ui::new(false);
    ui.session_update(Some(grapt_client::wire::session_id("ses_origin")?), false);
    ui.modal = Some(palette());
    for ch in "dif".chars() {
        keys::handle_key(typed(ch), &mut ui, &backend)?;
    }
    ui.defer_safety(sandbox_warning());
    ui.session_update(Some(grapt_client::wire::session_id("ses_next")?), false);
    assert!(!ui.publish_command_result(None));
    assert!(!ui.settle_deferred_receipt());
    assert!(drawn(&mut ui, 100, 30)?.contains("> dif"));
    keys::handle_key(esc(), &mut ui, &backend)?;
    assert!(ui.settle_deferred_receipt());
    assert!(drawn(&mut ui, 100, 30)?.contains("A sent request may have created the file"));
    Ok(())
}

#[test]
fn two_consecutive_confirmed_receipts_settle_in_arrival_order() -> TestResult {
    let mut ui = Ui::new(false);
    ui.modal = Some(palette());
    ui.command_update(applied_receipt("/preset one", "FIRST receipt", None));
    ui.command_update(applied_receipt("/preset two", "SECOND receipt", None));
    crate::keys::palette_key(esc(), None, &mut ui);
    assert!(ui.modal.is_none());
    // The first receipt survives; the second waits its turn.
    assert!(ui.settle_deferred_receipt());
    let text = drawn(&mut ui, 100, 30)?;
    assert!(text.contains("FIRST receipt"), "{text}");
    assert!(!text.contains("SECOND receipt"), "{text}");
    ui.modal = None;
    assert!(ui.settle_deferred_receipt());
    let text = drawn(&mut ui, 100, 30)?;
    assert!(text.contains("SECOND receipt"), "{text}");
    Ok(())
}

#[test]
fn a_newer_effect_retires_an_older_queued_receipt() -> TestResult {
    let mut ui = Ui::new(false);
    ui.modal = Some(palette());
    ui.command_update(applied_receipt("/inspect", "OLD receipt", None));
    ui.modal = None;
    // A newer confirmed effect is shown directly; the older queued receipt
    // never resurfaces behind it.
    ui.command_update(applied_receipt("/author", "NEW receipt", None));
    assert!(matches!(ui.modal, Some(ActiveModal::Command { .. })));
    ui.modal = None;
    assert!(!ui.settle_deferred_receipt());
    let text = drawn(&mut ui, 100, 30)?;
    assert!(!text.contains("OLD receipt"), "{text}");
    Ok(())
}

#[test]
fn a_deferred_receipt_never_paints_over_connect_or_a_focused_question() -> TestResult {
    let (backend, _received, _ready) = crate::test_support::backend();
    let mut ui = Ui::new(false);
    ui.modal = Some(palette());
    ui.command_update(applied_receipt("/preset", "RECEIPT rows", None));
    // Ctrl+A clears the palette and opens Connect.
    crate::actions::run(crate::actions::Action::Connect, &mut ui, &backend)?;
    assert!(ui.connect.visible());
    // The receipt never paints behind Connect…
    assert!(!ui.settle_deferred_receipt());
    assert!(ui.modal.is_none());
    let text = drawn(&mut ui, 100, 30)?;
    assert!(!text.contains("RECEIPT rows"), "{text}");
    // …and never covers a focused question or swallows its typed input.
    keys::handle_key(esc(), &mut ui, &backend)?;
    assert!(!ui.connect.visible());
    ui.forms.focused = true;
    assert!(!ui.settle_deferred_receipt());
    keys::handle_key(typed('x'), &mut ui, &backend)?;
    assert!(ui.modal.is_none());
    Ok(())
}

#[test]
fn a_safety_receipt_waits_behind_the_palette_and_warnings_never_retire_it() -> TestResult {
    let mut ui = Ui::new(false);
    ui.modal = Some(palette());
    // The production shape of a readback warning: a confirmed effect
    // whose result is already safety details.
    let mut receipt = completion(
        "/permissions bypass confirm",
        true,
        None,
        Some(View::NoticeText {
            notice: "Permission preset selected; not read back: HTTP 503".into(),
            rows: vec!["Run /permissions to read it.".into()],
        }),
    );
    receipt.effect = crate::backend::commands::Effect::Applied;
    ui.command_update(receipt);
    assert!(
        matches!(ui.modal, Some(ActiveModal::Palette(_))),
        "the confirmed receipt clobbered the palette"
    );
    // Both warnings land while the palette is open.
    ui.command_update(completion(
        "/mcp",
        false,
        None,
        Some(View::Notice("MCP resource 503".into())),
    ));
    ui.command_update(sandbox_warning());
    assert!(matches!(ui.modal, Some(ActiveModal::Palette(_))));
    crate::keys::palette_key(esc(), None, &mut ui);
    assert!(ui.settle_deferred_receipt());
    assert!(drawn(&mut ui, 120, 30)?.contains("Run /permissions to read it."));
    ui.modal = None;
    assert!(ui.settle_deferred_receipt());
    assert!(drawn(&mut ui, 120, 30)?.contains("A sent request may have created the file"));
    Ok(())
}

fn sandbox_warning() -> Completion {
    completion(
        "/sandbox",
        false,
        None,
        Some(View::NoticeText {
            notice: "Sandbox file creation not confirmed; draft kept.".into(),
            rows: vec!["No automatic retry. A sent request may have created the file.".into()],
        }),
    )
}

#[test]
fn a_second_confirmed_write_behind_connect_keeps_the_first_receipt_waiting() -> TestResult {
    let (backend, _received, _ready) = crate::test_support::backend();
    let mut ui = Ui::new(false);
    ui.modal = Some(palette());
    ui.command_update(applied_receipt("/preset one", "FIRST receipt", None));
    // The user leaves the palette and opens Connect before either
    // receipt surfaces.
    crate::actions::run(crate::actions::Action::Connect, &mut ui, &backend)?;
    assert!(ui.connect.visible());
    // A second confirmed write completes behind Connect: it must not
    // paint there, and must not retire the first receipt the user has
    // not yet seen.
    ui.command_update(applied_receipt("/preset two", "SECOND receipt", None));
    ui.command_update(sandbox_warning());
    assert!(
        ui.modal.is_none(),
        "the second receipt painted behind Connect"
    );
    keys::handle_key(esc(), &mut ui, &backend)?;
    assert!(!ui.connect.visible());
    for detail in [
        "FIRST receipt",
        "SECOND receipt",
        "A sent request may have created the file",
    ] {
        assert!(ui.settle_deferred_receipt(), "{detail}");
        let text = drawn(&mut ui, 100, 30)?;
        assert!(text.contains(detail), "{text}");
        keys::handle_key(esc(), &mut ui, &backend)?;
    }
    Ok(())
}

#[test]
fn a_status_notice_retires_an_open_help_pane_so_the_error_shows() -> TestResult {
    let mut ui = Ui::new(false);
    ui.modal = Some(crate::test_support::command(vec!["Help line".into()]));
    ui.command_update(completion(
        "/mcp",
        false,
        None,
        Some(View::Notice("MCP resource 503".into())),
    ));
    assert!(ui.modal.is_none(), "the 503 must retire the open Help pane");
    let text = drawn(&mut ui, 160, 45)?;
    assert!(text.contains("MCP resource 503"), "{text}");
    assert!(!text.contains("Help line"), "{text}");
    Ok(())
}

#[test]
fn late_results_keep_the_sessions_picker_query() -> TestResult {
    let mut ui = Ui::new(false);
    ui.modal = Some(ActiveModal::Sessions(crate::sessions::Picker::new(&[])));
    if let Some(ActiveModal::Sessions(picker)) = &mut ui.modal {
        for ch in "rel".chars() {
            picker.key(
                KeyCode::Char(ch),
                &ui.session.agents,
                &ui.session.session_pins,
            );
        }
    }
    let diff = Some(View::Text(vec!["DIFF rows".into()]));
    ui.command_update(completion("/diff", false, None, diff));
    let warning = Some(View::Notice("MCP resource 503".into()));
    ui.command_update(completion("/mcp", false, None, warning));
    let Some(ActiveModal::Sessions(picker)) = &ui.modal else {
        return Err("a late result replaced the Sessions picker".into());
    };
    assert_eq!(picker.query(), "rel");
    assert_eq!(
        ui.notices.command_notice.as_deref(),
        Some("MCP resource 503")
    );
    Ok(())
}

#[test]
fn a_session_switch_keeps_an_unread_warning_and_retires_a_receipt_notice() -> TestResult {
    let mut ui = Ui::new(false);
    ui.session_update(Some(grapt_client::wire::session_id("ses_origin")?), false);
    let warning = Some(View::Notice("MCP resource 503".into()));
    ui.command_update(completion("/mcp", false, None, warning));
    ui.session_update(Some(grapt_client::wire::session_id("ses_next")?), false);
    assert_eq!(
        ui.notices.command_notice.as_deref(),
        Some("MCP resource 503")
    );
    assert!(drawn(&mut ui, 100, 30)?.contains("MCP resource 503"));
    let receipt = View::NoticeText {
        notice: "Preset applied".into(),
        rows: vec!["PRESET author".into()],
    };
    ui.command_update(completion("/preset", true, None, Some(receipt)));
    assert_eq!(ui.notices.command_notice.as_deref(), Some("Preset applied"));
    ui.session_update(Some(grapt_client::wire::session_id("ses_origin")?), false);
    assert!(ui.notices.command_notice.is_none());
    Ok(())
}

#[test]
fn an_idle_sessions_picker_yields_to_a_late_result() -> TestResult {
    let mut ui = Ui::new(false);
    ui.modal = Some(ActiveModal::Sessions(crate::sessions::Picker::new(&[])));
    let diff = Some(View::Text(vec!["DIFF rows".into()]));
    ui.command_update(completion("/diff", false, None, diff));
    if !matches!(ui.modal, Some(ActiveModal::Command { .. })) {
        return Err("an untouched Sessions picker held back the result".into());
    }
    Ok(())
}

/// A live permission ask, as the service presents one.
fn permission_ask() -> Result<grapt_client::PermissionAsk, Box<dyn std::error::Error>> {
    Ok(grapt_client::PermissionAsk {
        session_id: grapt_client::wire::session_id("ses_modal")?,
        request_id: grapt_client::wire::permission_id("per_modal")?,
        title: "Approval".into(),
        subtitle: String::new(),
        live: true,
        allow_always: true,
        call: None,
        preview: None,
    })
}

/// A permission ask or the connect screen draws over an open palette; a
/// paste never lands in the palette's hidden search.
#[test]
fn a_hidden_palette_never_takes_a_paste() -> TestResult {
    for over in ["permission", "connect"] {
        let mut ui = Ui::new(false);
        ui.modal = Some(palette());
        if over == "permission" {
            ui.permissions.edit().permission = Some(permission_ask()?);
        } else {
            ui.connect.open(None);
        }
        keys::paste("hidden-search", &mut ui);
        let Some(ActiveModal::Palette(picker)) = &ui.modal else {
            return Err(format!("the palette closed under {over}").into());
        };
        assert_eq!(
            picker.query(),
            "",
            "a paste under {over} reached the palette"
        );
    }
    Ok(())
}

/// A late status-only notice or safety detail leaves a picker the user
/// opened to choose from in place; the notice still reaches the footer.
#[test]
fn a_late_notice_keeps_a_picker_the_user_opened() -> TestResult {
    let grants = crate::grants::Snapshot {
        session: grapt_client::wire::session_id("ses_modal")?,
        rows: Ok(Vec::new()),
        policy: "Preset: default | effective: inspect".into(),
        notice: String::new(),
    };
    let pickers = [
        ActiveModal::Sessions(crate::sessions::Picker::new(&[])),
        ActiveModal::Models(crate::models::Picker::default()),
        crate::test_support::agents(Vec::new()),
        ActiveModal::Grants(crate::grants::Pane::new(grants)),
    ];
    for picker in pickers {
        let mut ui = Ui::new(false);
        ui.modal = Some(picker);
        let opened = std::mem::discriminant(ui.modal.as_ref().ok_or("opened")?);
        ui.command_update(completion(
            "/mcp",
            false,
            None,
            Some(View::Notice("MCP resource 503".into())),
        ));
        ui.command_update(completion(
            "/doctor",
            false,
            None,
            Some(View::NoticeText {
                notice: "Late detail".into(),
                rows: vec!["LATE DETAIL".into()],
            }),
        ));
        let kept = ui.modal.as_ref().map(std::mem::discriminant);
        assert_eq!(kept, Some(opened), "a late notice displaced the picker");
        assert_eq!(
            ui.notices.command_notice.as_deref(),
            Some("MCP resource 503")
        );
    }
    Ok(())
}

/// A background roster never opens the Agents picker over a permission
/// ask, the connect screen or a focused question.
#[test]
fn a_background_roster_never_covers_a_focused_form() -> TestResult {
    let session = grapt_client::wire::session_id("ses_modal")?;
    for over in ["permission", "connect", "question"] {
        let mut ui = Ui::new(false);
        match over {
            "permission" => ui.permissions.edit().permission = Some(permission_ask()?),
            "connect" => ui.connect.open(None),
            _ => {
                ui.forms.update(
                    Some(session.clone()),
                    None,
                    vec![crate::test_support::question("frm_modal", &session)?],
                );
                assert!(ui.forms.focused, "the question did not take focus");
            }
        }
        assert!(!ui.roster_update(Vec::new()));
        assert!(ui.modal.is_none(), "a roster opened over the {over}");
    }
    // With nothing owning input, the roster still opens its picker.
    let mut ui = Ui::new(false);
    assert!(ui.roster_update(Vec::new()));
    assert!(matches!(ui.modal, Some(ActiveModal::Agents(_))));
    Ok(())
}
