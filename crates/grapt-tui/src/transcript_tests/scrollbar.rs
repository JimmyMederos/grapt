use crate::backend::CommandId;
use grapt_client::{client::HistoryMove, Slice, SliceKind};
use ratatui::{backend::TestBackend, Terminal};

// Synthetic rows, duplicated from the transcript crate's scrollbar unit tests.
fn row(text: String, kind: SliceKind, closed: bool) -> Slice {
    Slice {
        compaction: None,
        kind,
        tool_id: None,
        tool_phase: None,
        ordinal: 0,
        text,
        read_detail_start: None,
        tool_summary: None,
        marks: Vec::new(),
        closed,
        footer: None,
        truncated_bytes: 0,
    }
}

/// One update carrying a page move, applied as the frame loop applies it.
fn paged(ui: &mut crate::ui::Ui, rows: Vec<Slice>, (id, movement): (CommandId, HistoryMove)) {
    let moves = [(id, movement, true)];
    ui.transcript_update((true, 0, rows, false), &moves);
    ui.settle_navigation(&moves, &[]);
}

fn lines(count: usize) -> String {
    (0..count).map(|i| format!("ROW_{i:03}\n")).collect()
}

#[test]
fn cold_paged_thumb_drag_keeps_the_grab_under_the_pointer() -> Result<(), String> {
    for page_before_release in [true, false] {
        assert_cold_paged_drag(page_before_release)?;
    }
    Ok(())
}

fn assert_cold_paged_drag(page_before_release: bool) -> Result<(), String> {
    use crate::mouse;
    use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    let (mut ui, mut terminal) = cold_scrollbar_fixture()?;
    let bar = ui
        .transcript
        .scrollbar_geometry(ui.scrollbar_area)
        .ok_or("missing bar")?;
    let report = |kind, y| MouseEvent {
        kind,
        column: bar.area.x,
        row: y,
        modifiers: KeyModifiers::NONE,
    };
    // The commands that sent the page request and, on the grab, its cancel.
    let handoff = crate::backend::Handoff::default();
    let (older, cancel) = (
        handoff.envelope(crate::backend::Command::Models).0,
        handoff.envelope(crate::backend::Command::Models).0,
    );
    ui.navigation.jump(HistoryMove::Older);
    ui.navigation.sent(older);
    mouse::handle(
        report(MouseEventKind::Down(MouseButton::Left), bar.thumb.y),
        &mut ui,
    );
    ui.navigation.sent(cancel);
    let target = bar.track.y + (bar.track.height - bar.thumb.height) / 2;
    mouse::handle(
        report(MouseEventKind::Drag(MouseButton::Left), target),
        &mut ui,
    );
    terminal
        .draw(|frame| ui.draw(frame))
        .map_err(|e| e.to_string())?;
    assert_initial_thumb_move(&ui, bar.thumb.height, bar.maximum, target)?;
    let original = ui.transcript.slices().cloned().collect::<Vec<_>>();
    let mut incoming = Some(
        (2_000..4_001)
            .map(|i| row(format!("entry {i}\n{}", lines(80)), SliceKind::User, true))
            .collect(),
    );
    if page_before_release {
        paged(
            &mut ui,
            incoming.take().ok_or("missing page")?,
            (older, HistoryMove::Older),
        );
        paged(&mut ui, original.clone(), (cancel, HistoryMove::Cancel));
    }
    assert_drag_preserves_page(
        &mut ui,
        &mut terminal,
        bar.track,
        (bar.thumb.height, bar.maximum),
        report,
    )?;
    mouse::handle(
        report(MouseEventKind::Drag(MouseButton::Left), target),
        &mut ui,
    );
    terminal
        .draw(|frame| ui.draw(frame))
        .map_err(|e| e.to_string())?;
    let selected = ui.transcript.window_first().ok_or("no selected row")?;
    let source = ui.transcript.cell_slice(selected.index).text.clone();
    mouse::handle(
        report(MouseEventKind::Up(MouseButton::Left), target),
        &mut ui,
    );
    if !page_before_release {
        paged(
            &mut ui,
            incoming.take().ok_or("missing late page")?,
            (older, HistoryMove::Older),
        );
        paged(&mut ui, original, (cancel, HistoryMove::Cancel));
    }
    assert_eq!(
        ui.transcript.cell_count(),
        2_000,
        "cancel did not restore the captured page"
    );
    ui.navigation.advance(&mut ui.transcript);
    assert!(!ui.navigation.loading());
    terminal
        .draw(|frame| ui.draw(frame))
        .map_err(|e| e.to_string())?;
    let restored = ui
        .transcript
        .window_first()
        .ok_or("lost selected row on release")?;
    assert_eq!(ui.transcript.cell_slice(restored.index).text, source);
    assert_eq!(
        restored.start, selected.start,
        "obsolete page intent replaced the drag selection"
    );
    assert_wheel_after_drag(&mut ui, &mut terminal, target, report)?;
    Ok(())
}

fn cold_scrollbar_fixture() -> Result<(crate::ui::Ui, Terminal<TestBackend>), String> {
    use crate::ui::Ui;
    let mut ui = Ui::new(false);
    ui.navigation.edges = (true, true);
    ui.transcript.update(
        true,
        0,
        (0..2_000)
            .map(|i| row(format!("entry {i}\n{}", lines(80)), SliceKind::User, true))
            .collect(),
    );
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).map_err(|e| e.to_string())?;
    terminal
        .draw(|frame| ui.draw(frame))
        .map_err(|e| e.to_string())?;
    Ok((ui, terminal))
}

fn assert_initial_thumb_move(
    ui: &crate::ui::Ui,
    original_thumb_height: u16,
    original_maximum: usize,
    target: u16,
) -> Result<(), String> {
    let moved = ui
        .transcript
        .scrollbar_geometry(ui.scrollbar_area)
        .ok_or("missing moved bar")?;
    assert!(
        moved.thumb.y.abs_diff(target) <= 1,
        "grabbed thumb fell behind the pointer: thumb {}, pointer {target}",
        moved.thumb.y
    );
    assert_eq!(
        moved.thumb.height, original_thumb_height,
        "cold layout changed thumb size mid-drag"
    );
    assert_eq!(
        moved.maximum, original_maximum,
        "cold layout changed the drag range"
    );
    assert!(
        ui.transcript
            .measured()
            .filter(|measured| *measured)
            .count()
            <= usize::from(ui.transcript_area.height) + 2,
        "drag measured the hidden history prefix"
    );
    Ok(())
}

fn assert_drag_preserves_page(
    ui: &mut crate::ui::Ui,
    terminal: &mut Terminal<TestBackend>,
    track: ratatui::layout::Rect,
    (thumb_height, maximum): (u16, usize),
    report: impl Fn(crossterm::event::MouseEventKind, u16) -> crossterm::event::MouseEvent,
) -> Result<(), String> {
    use crate::mouse;
    use crossterm::event::{MouseButton, MouseEventKind};
    for target in track.y..=track.bottom() - thumb_height {
        mouse::handle(report(MouseEventKind::Drag(MouseButton::Left), target), ui);
        terminal
            .draw(|frame| ui.draw(frame))
            .map_err(|e| e.to_string())?;
        let moved = ui
            .transcript
            .scrollbar_geometry(ui.scrollbar_area)
            .ok_or("missing grabbed bar")?;
        assert!(moved.thumb.y.abs_diff(target) <= 1);
        assert_eq!((moved.thumb.height, moved.maximum), (thumb_height, maximum));
        assert_eq!(
            ui.transcript.cell_count(),
            2_000,
            "page replacement moved the captured entries"
        );
        assert!(ui.navigation.advance(&mut ui.transcript).is_none());
        assert!(ui.navigation.boundary(&mut ui.transcript).is_none());
    }
    Ok(())
}

fn assert_wheel_after_drag(
    ui: &mut crate::ui::Ui,
    terminal: &mut Terminal<TestBackend>,
    target: u16,
    report: impl Fn(crossterm::event::MouseEventKind, u16) -> crossterm::event::MouseEvent,
) -> Result<(), String> {
    use crate::mouse;
    use crossterm::event::{MouseButton, MouseEventKind};
    let bar = ui
        .transcript
        .scrollbar_geometry(ui.scrollbar_area)
        .ok_or("missing released bar")?;
    mouse::handle(
        report(MouseEventKind::Down(MouseButton::Left), bar.thumb.y),
        ui,
    );
    mouse::handle(report(MouseEventKind::Drag(MouseButton::Left), target), ui);
    terminal
        .draw(|frame| ui.draw(frame))
        .map_err(|e| e.to_string())?;
    mouse::handle(report(MouseEventKind::Up(MouseButton::Left), target), ui);
    let before = ui.transcript.window_first().ok_or("no reading anchor")?;
    ui.navigation.scroll(-1);
    assert!(ui.navigation.advance(&mut ui.transcript).is_none());
    terminal
        .draw(|frame| ui.draw(frame))
        .map_err(|e| e.to_string())?;
    let after = ui
        .transcript
        .window_first()
        .ok_or("no reading anchor after wheel")?;
    assert_eq!(after.index, before.index);
    assert_eq!(
        after.start,
        before.start + 1,
        "release changed the meaning of relative scroll"
    );
    Ok(())
}
