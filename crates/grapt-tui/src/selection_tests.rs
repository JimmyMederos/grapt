use crate::{clipboard::Action, mouse, ui::Ui};
use crossterm::event::{Event, KeyModifiers};
use ratatui::{buffer::Buffer, layout::Rect, style::Style};

#[test]
fn transcript_drag_copies_unicode_and_right_click_respects_modal_ownership(
) -> crate::test_support::Result {
    let mut ui = Ui::new(false);
    ui.input.composer.insert_str("kept draft");
    ui.layout.transcript_area = Rect::new(2, 3, 16, 2);
    let mut canvas = Buffer::empty(ui.layout.transcript_area);
    canvas.set_string(2, 3, "界e\u{301} first", Style::default());
    canvas.set_string(2, 4, "second", Style::default());
    let report = |bytes: &[u8], ui: &mut Ui| -> crate::test_support::Result {
        let Some(Event::Mouse(event)) = mouse::decode(bytes)? else {
            return Err("Expected mouse report".into());
        };
        mouse::handle(event, ui);
        Ok(())
    };
    // Start inside the second display cell of a wide character; copy it whole.
    report(b"\x1b[<0;4;4M", &mut ui)?;
    ui.selection.capture(&canvas, ui.layout.transcript_area);
    report(b"\x1b[<32;5;5M", &mut ui)?;
    report(b"\x1b[<0;5;5m", &mut ui)?;
    let Some(Action::Copy(text)) = ui.clipboard.take_request() else {
        return Err("Transcript drag did not request a copy".into());
    };
    assert_eq!(text, "界e\u{301} first\nsec");
    assert_eq!(ui.input.composer.lines(), ["kept draft"]);
    report(b"\x1b[<2;3;8M", &mut ui)?;
    assert!(matches!(ui.clipboard.take_request(), Some(Action::Paste)));
    ui.modal = Some(crate::test_support::agents(Vec::new()));
    report(b"\x1b[<2;3;8M", &mut ui)?;
    assert!(ui.clipboard.take_request().is_none());
    ui.modal = None;
    let Some(Event::Mouse(mut event)) = mouse::decode(b"\x1b[<0;3;4M")? else {
        return Err("Expected left press".into());
    };
    event.modifiers = KeyModifiers::SHIFT;
    mouse::handle(event, &mut ui);
    assert!(!ui.selection.pressed());
    Ok(())
}

/// A press made before a resize can lie outside the transcript painted after
/// it: dragging from it selects nothing rather than indexing past the canvas.
#[test]
fn a_press_from_before_a_resize_selects_nothing_after_it() {
    let mut ui = Ui::new(false);
    ui.layout.transcript_area = Rect::new(2, 1, 40, 20);
    let report = |bytes: &[u8], ui: &mut Ui| match mouse::decode(bytes) {
        Ok(Some(Event::Mouse(event))) => mouse::handle(event, ui),
        _ => panic!("expected a mouse report"),
    };
    report(b"\x1b[<0;5;16M", &mut ui);
    ui.layout.transcript_area = Rect::new(2, 1, 20, 5);
    let canvas = Buffer::empty(ui.layout.transcript_area);
    ui.selection.capture(&canvas, ui.layout.transcript_area);
    report(b"\x1b[<32;6;3M", &mut ui);
    let area = ui.layout.transcript_area;
    ui.selection.paint(&mut canvas.clone(), area, ui.palette);
    report(b"\x1b[<0;6;3m", &mut ui);
    assert!(ui.clipboard.take_request().is_none());
}

/// A drag across the draft copies only draft text, inclusive of both end
/// cells, and paints it selected; the prompt chevron is not text.
#[test]
fn a_draft_drag_copies_only_draft_text_and_paints_it() -> crate::test_support::Result {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    let mut ui = Ui::new(false);
    ui.input.composer.insert_str("hello world");
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 12))?;
    terminal.draw(|frame| ui.draw(frame))?;
    let text = ui.layout.composer_text;
    let mut pointer = |kind, column| {
        let event = MouseEvent {
            kind,
            column,
            row: text.y,
            modifiers: KeyModifiers::NONE,
        };
        mouse::handle(event, &mut ui)
    };
    pointer(MouseEventKind::Down(MouseButton::Left), text.x - 2);
    pointer(MouseEventKind::Down(MouseButton::Left), text.x + 6);
    pointer(MouseEventKind::Drag(MouseButton::Left), text.x + 1);
    pointer(MouseEventKind::Up(MouseButton::Left), text.x + 1);
    let Some(Action::Copy(copied)) = ui.clipboard.take_request() else {
        return Err("a draft drag did not copy".into());
    };
    assert_eq!(copied, "ello w");
    terminal.draw(|frame| ui.draw(frame))?;
    let buffer = terminal.backend().buffer();
    let painted: String = (text.x..text.right())
        .filter(|x| buffer[(*x, text.y)].bg == ui.palette.selection())
        .map(|x| buffer[(x, text.y)].symbol())
        .collect();
    // The cursor keeps its own cell at the selection's start.
    assert_eq!(painted, "llo w");
    assert_eq!(ui.input.composer.lines(), ["hello world"]);
    Ok(())
}

/// Shift+arrows select draft text and Ctrl+C copies it, leaving the draft;
/// without a selection Ctrl+C still clears the draft and arms quit.
#[test]
fn ctrl_c_copies_a_selection_and_otherwise_keeps_its_meaning() -> crate::test_support::Result {
    use crossterm::event::{KeyCode, KeyEvent};
    let mut ui = Ui::new(false);
    let (backend, _received, _ready) = crate::test_support::backend();
    ui.input.composer.insert_str("send this");
    for _ in 0..4 {
        let left = KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT);
        crate::keys::handle_key(left, &mut ui, &backend)?;
    }
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    let press = |ui: &mut Ui, at| crate::ui_ops::quit::key(ctrl_c, ui, &backend, at);
    assert_eq!(press(&mut ui, std::time::Duration::ZERO), Some(false));
    assert!(matches!(ui.clipboard.take_request(), Some(Action::Copy(text)) if text == "this"));
    assert_eq!(ui.input.composer.lines(), ["send this"]);
    assert!(!ui.input.composer.is_selecting());
    assert_eq!(
        press(&mut ui, std::time::Duration::from_secs(5)),
        Some(false)
    );
    assert!(ui.clipboard.take_request().is_none());
    assert_eq!(ui.input.composer.lines(), [""]);
    assert_eq!(
        press(&mut ui, std::time::Duration::from_secs(5)),
        Some(true)
    );
    Ok(())
}

/// A selection copy-on-select already copied is only ended by Ctrl+C: idle,
/// the draft is kept and quit stays unarmed; running, the turn still stops.
#[test]
fn ctrl_c_after_copy_on_select_ends_the_selection_and_still_interrupts(
) -> crate::test_support::Result {
    use crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
    let mut ui = Ui::new(false);
    let (backend, received, _ready) = crate::test_support::backend();
    ui.input.composer.insert_str("hello world");
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 12))?;
    terminal.draw(|frame| ui.draw(frame))?;
    let text = ui.layout.composer_text;
    for (kind, column) in [
        (MouseEventKind::Down(MouseButton::Left), text.x + 6),
        (MouseEventKind::Drag(MouseButton::Left), text.x + 1),
        (MouseEventKind::Up(MouseButton::Left), text.x + 1),
    ] {
        let modifiers = KeyModifiers::NONE;
        mouse::handle(
            MouseEvent {
                kind,
                column,
                row: text.y,
                modifiers,
            },
            &mut ui,
        );
    }
    assert!(matches!(ui.clipboard.take_request(), Some(Action::Copy(_))));
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    let press = |ui: &mut Ui| crate::ui_ops::quit::key(ctrl_c, ui, &backend, Default::default());
    assert_eq!(press(&mut ui), Some(false));
    assert!(ui.clipboard.take_request().is_none(), "copied again");
    assert!(!ui.input.composer.is_selecting());
    assert_eq!(ui.input.composer.lines(), ["hello world"]);
    assert!(ui.quit.hint().is_none(), "quit should stay unarmed");
    assert!(received.try_recv().is_err());

    ui.input.pending = Some("hello world".into());
    ui.layout.transcript_area = Rect::new(2, 3, 16, 2);
    let mut canvas = Buffer::empty(ui.layout.transcript_area);
    canvas.set_string(2, 3, "first", Style::default());
    for bytes in [&b"\x1b[<0;3;4M"[..], b"\x1b[<32;6;4M", b"\x1b[<0;6;4m"] {
        let Some(Event::Mouse(event)) = mouse::decode(bytes)? else {
            return Err("Expected mouse report".into());
        };
        mouse::handle(event, &mut ui);
        ui.selection.capture(&canvas, ui.layout.transcript_area);
    }
    assert!(matches!(ui.clipboard.take_request(), Some(Action::Copy(text)) if text == "firs"));
    assert_eq!(press(&mut ui), Some(false));
    assert!(ui.clipboard.take_request().is_none(), "copied again");
    assert!(ui.selection.text().is_none());
    assert!(matches!(
        received.try_recv()?,
        crate::backend::Command::Interrupt(_)
    ));
    Ok(())
}

/// Cancelling a copy-on-select draft selection clears its copied mark, so an
/// explicit Shift-selection of the same span still copies on Ctrl+C without
/// interrupting an active or pending turn.
#[test]
fn shift_selection_after_cancelled_copy_on_select_copies_without_interrupting(
) -> crate::test_support::Result {
    use crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
    let mut ui = Ui::new(false);
    let (backend, received, _ready) = crate::test_support::backend();
    ui.input.composer.insert_str("hello world");
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 12))?;
    terminal.draw(|frame| ui.draw(frame))?;
    let text = ui.layout.composer_text;
    let send_mouse = |ui: &mut Ui, kind, column| {
        mouse::handle(
            MouseEvent {
                kind,
                column,
                row: text.y,
                modifiers: KeyModifiers::NONE,
            },
            ui,
        );
    };
    send_mouse(&mut ui, MouseEventKind::Down(MouseButton::Left), text.x + 1);
    send_mouse(&mut ui, MouseEventKind::Drag(MouseButton::Left), text.x + 7);
    send_mouse(&mut ui, MouseEventKind::Up(MouseButton::Left), text.x + 7);
    let expected_range = ui.input.composer.selection_range();
    let copied = match ui.clipboard.take_request() {
        Some(Action::Copy(text)) => text,
        _ => return Err("expected copy-on-select draft copy".into()),
    };
    assert_eq!(copied, "ello wo");
    // Single-click cancels the mouse selection and puts the cursor back at column 1.
    send_mouse(&mut ui, MouseEventKind::Down(MouseButton::Left), text.x + 1);
    send_mouse(&mut ui, MouseEventKind::Up(MouseButton::Left), text.x + 1);
    assert!(!ui.input.composer.is_selecting());
    ui.input.pending = Some("hello world".into());
    for _ in 0..copied.chars().count() {
        ui.input
            .composer
            .input(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT));
    }
    assert_eq!(ui.input.composer.selection_range(), expected_range);
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(
        crate::ui_ops::quit::key(ctrl_c, &mut ui, &backend, Default::default()),
        Some(false)
    );
    let recopied = match ui.clipboard.take_request() {
        Some(Action::Copy(text)) => text,
        _ => return Err("expected explicit Shift-selection Ctrl+C copy".into()),
    };
    assert_eq!(recopied, copied);
    assert!(
        received.try_recv().is_err(),
        "explicit Shift-selection Ctrl+C must not interrupt the turn"
    );
    Ok(())
}

/// Backspace at the start of the draft removes the last attachment, as it
/// would a character there; a selected draft is deleted instead.
#[test]
fn backspace_at_the_draft_start_removes_the_last_image() -> crate::test_support::Result {
    use crossterm::event::{KeyCode, KeyEvent};
    let mut ui = Ui::new(false);
    let (backend, _received, _ready) = crate::test_support::backend();
    for name in ["a.png", "b.png"] {
        let image = grapt_image::prepare_rgba(2, 2, vec![255; 16])?;
        ui.input
            .images
            .add(crate::images::prepared(name.into(), image)?)?;
    }
    let backspace = KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE);
    crate::keys::handle_key(backspace, &mut ui, &backend)?;
    assert_eq!(ui.input.images.len(), 1);
    ui.input.composer.insert_str("x");
    ui.input.composer.point((0, 0), true);
    crate::keys::handle_key(backspace, &mut ui, &backend)?;
    assert_eq!(
        (ui.input.images.len(), ui.input.composer.lines()),
        (1, &[String::new()][..])
    );
    Ok(())
}

/// A pasted image path reads with a passing footer hint, and the service
/// notice never keeps "Reading image…" once the image is attached.
#[test]
fn reading_an_image_never_sticks_as_a_service_notice() -> crate::test_support::Result {
    use std::time::Duration;
    let directory = std::env::temp_dir().join(format!("grapt-reading-{}", std::process::id()));
    std::fs::create_dir_all(&directory)?;
    let path = directory.join("pixel.png");
    std::fs::write(&path, grapt_image::prepare_rgba(2, 2, vec![255; 16])?.bytes)?;
    let (wake, woken) = std::sync::mpsc::sync_channel(1);
    let mut worker = crate::clipboard::Worker::start(wake)?;
    let mut ui = Ui::new(false);
    crate::ui_ops::paste::paste(&path.to_string_lossy(), &mut ui);
    crate::ui_ops::clipboard::poll(&mut worker, &mut ui, Duration::ZERO);
    assert_eq!(ui.clipboard.hint(), Some("Reading image…"));
    woken.recv_timeout(Duration::from_secs(10))?;
    crate::ui_ops::clipboard::poll(&mut worker, &mut ui, Duration::ZERO);
    std::fs::remove_dir_all(&directory)?;
    assert_eq!(ui.input.images.len(), 1);
    assert!(!ui.status.contains("Reading image"), "{}", ui.status);
    assert_eq!(
        ui.clipboard.hint(),
        Some("Image attached; Backspace at start removes it")
    );
    Ok(())
}
