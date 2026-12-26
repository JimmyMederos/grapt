use super::{Presenter, Ui};
use grapt_client::SliceKind;
use ratatui::{backend::TestBackend, Terminal};

#[test]
fn moved_rows_match_full_paints_after_overlay_and_composer_geometry_changes() -> Result<(), String>
{
    let mut ui = Ui::new(false);
    let mut fresh = Ui::new(false);
    let text = (0..80)
        .map(|index| format!("row {index}: **界e\u{301}👩‍💻**\n\n"))
        .collect::<String>();
    for target in [&mut ui, &mut fresh] {
        target.transcript.update(
            true,
            0,
            vec![crate::test_support::slice(
                SliceKind::Text,
                0,
                text.clone(),
                true,
            )],
        );
        for _ in 0..80 {
            if !target.transcript.draining() {
                break;
            }
            target.transcript.drain();
        }
        assert!(!target.transcript.draining());
    }
    let mut presenter = Presenter::default();
    let mut terminal = Terminal::new(TestBackend::new(60, 18)).map_err(|e| e.to_string())?;
    let mut reference = Terminal::new(TestBackend::new(60, 18)).map_err(|e| e.to_string())?;
    for step in 0..12 {
        for target in [&mut ui, &mut fresh] {
            target.transcript.scroll = step * 3;
            if step == 2 {
                target.modal = Some(crate::test_support::agents(Vec::new()));
            } else if step == 3 {
                target.modal = None;
            } else if step == 5 {
                target
                    .input
                    .composer
                    .insert_str("draft\nsecond line\nthird line");
            } else if step == 8 {
                target.palette = crate::transcript::palette::Palette::new(true);
            }
        }
        if step == 10 {
            terminal.backend_mut().resize(45, 16);
            reference.backend_mut().resize(45, 16);
        }
        terminal
            .draw(|frame| presenter.render(&mut ui, frame, false))
            .map_err(|e| e.to_string())?;
        reference
            .draw(|frame| fresh.draw(frame))
            .map_err(|e| e.to_string())?;
        assert_eq!(
            terminal.backend().buffer(),
            reference.backend().buffer(),
            "transition {step}"
        );
    }
    Ok(())
}

#[test]
fn a_withdrawn_activity_label_is_blanked_on_a_stream_paint() -> Result<(), String> {
    let mut ui = Ui::new(false);
    let phase = crate::activity::Phase::Compacting;
    ui.activity
        .observe(true, None, phase, tokio::time::Instant::now());
    let mut presenter = Presenter::default();
    let mut terminal = Terminal::new(TestBackend::new(60, 18)).map_err(|e| e.to_string())?;
    let mut painted = |ui: &mut Ui| -> Result<String, String> {
        let frame = terminal
            .draw(|frame| presenter.render(ui, frame, false))
            .map_err(|e| e.to_string())?;
        Ok(frame
            .buffer
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect())
    };
    assert!(painted(&mut ui)?.contains("Compacting"));
    // Still reserved, no longer labelled: the cached chrome takes the stream paint.
    ui.launch.readiness = crate::launch::Readiness::Paused;
    assert!(!painted(&mut ui)?.contains("Compacting"));
    Ok(())
}

#[test]
fn a_vim_mode_change_alone_repaints_the_composer_rule() -> Result<(), Box<dyn std::error::Error>> {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let mut ui = Ui::new(false);
    ui.preferences.values.input_mode = crate::settings::InputMode::Vim;
    let mut presenter = Presenter::default();
    let mut terminal = Terminal::new(TestBackend::new(60, 18))?;
    // The draft is empty and the cursor stays at (0, 0) throughout.
    for (key, label) in [
        (None, "INSERT"),
        (Some(KeyCode::Esc), "NORMAL"),
        (Some(KeyCode::Enter), "INSERT"),
    ] {
        if let Some(code) = key {
            ui.input.vim.key(
                KeyEvent::new(code, KeyModifiers::NONE),
                &mut ui.input.composer,
                9,
            );
        }
        terminal.draw(|frame| presenter.render(&mut ui, frame, false))?;
        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(screen.contains(label), "{label}: {screen}");
    }
    Ok(())
}

#[test]
fn draw_stream_scrolling_hero_never_smears_onto_retained_canvas(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut ui = Ui::new(false);
    let mut fresh = Ui::new(false);
    let rows: Vec<_> = (0..12)
        .map(|n| crate::test_support::slice(SliceKind::User, n, format!("m{n}"), true))
        .collect();
    for target in [&mut ui, &mut fresh] {
        target.workspace.update(|w| w.move_to(Some("/work/app")));
        target.transcript.update(false, 0, rows.clone());
    }
    let mut presenter = Presenter::default();
    let mut terminal = Terminal::new(TestBackend::new(80, 24))?;
    let mut reference = Terminal::new(TestBackend::new(80, 24))?;
    // Paint with full hero, then scroll hero away and back through draw_stream.
    for delta in [0_i64, -3, -6, -6, 4, 8] {
        for target in [&mut ui, &mut fresh] {
            if delta != 0 {
                target.navigation.scroll(delta);
                target.advance_history();
            }
        }
        terminal.draw(|frame| presenter.render(&mut ui, frame, false))?;
        reference.draw(|frame| fresh.draw(frame))?;
        assert_eq!(
            terminal.backend().buffer(),
            reference.backend().buffer(),
            "hero smear after scroll {delta}"
        );
    }
    Ok(())
}
#[test]
fn draw_stream_live_compaction_disappearance_clears_trailing_row(
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_client::wire::{Compaction, CompactionPhase};
    let mut ui = Ui::new(false);
    let mut fresh = Ui::new(false);
    let base = crate::test_support::slice(SliceKind::Text, 0, "short", true);
    for target in [&mut ui, &mut fresh] {
        target.transcript.update(true, 0, vec![base.clone()]);
        target.transcript.observe_compacting(true);
    }
    let mut presenter = Presenter::default();
    let mut terminal = Terminal::new(TestBackend::new(64, 16))?;
    let mut reference = Terminal::new(TestBackend::new(64, 16))?;
    terminal.draw(|frame| presenter.render(&mut ui, frame, false))?;
    reference.draw(|frame| fresh.draw(frame))?;
    assert_eq!(terminal.backend().buffer(), reference.backend().buffer());
    let bottom = ui.layout.transcript_area.bottom().saturating_sub(1);
    let row_text = |buf: &ratatui::buffer::Buffer, y: u16| -> String {
        (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()
    };
    assert!(
        row_text(terminal.backend().buffer(), bottom).contains("◇ Compacting…"),
        "expected live compaction on bottom row"
    );

    // A durable Running compaction cell hides the live bottom row while Chrome::live_compaction
    // stays Some, forcing Presenter::render down the retained draw_stream path.
    let mut running = crate::test_support::slice(SliceKind::Text, 1, String::new(), true);
    running.compaction = Some(Box::new(Compaction {
        id: grapt_client::wire::message_id("msg_cmp_1")?,
        phase: CompactionPhase::Running,
    }));
    let tail = crate::test_support::slice(SliceKind::Text, 2, "ok", true);
    for target in [&mut ui, &mut fresh] {
        target
            .transcript
            .update(false, 1, vec![running.clone(), tail.clone()]);
    }
    terminal.draw(|frame| presenter.render(&mut ui, frame, false))?;
    reference.draw(|frame| fresh.draw(frame))?;
    assert_eq!(terminal.backend().buffer(), reference.backend().buffer());
    assert!(
        !row_text(terminal.backend().buffer(), bottom).contains("◇ Compacting…"),
        "stale live compaction smeared on bottom row"
    );
    Ok(())
}

#[test]
fn dismissing_draft_selection_triggers_redraw_without_moving_cursor(
) -> Result<(), Box<dyn std::error::Error>> {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let mut ui = Ui::new(false);
    let mut fresh = Ui::new(false);
    for target in [&mut ui, &mut fresh] {
        target.input.composer.insert_str("hello world");
        for _ in 0..5 {
            target
                .input
                .composer
                .input(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT));
        }
    }
    let mut presenter = Presenter::default();
    let mut terminal = Terminal::new(TestBackend::new(60, 18))?;
    let mut reference = Terminal::new(TestBackend::new(60, 18))?;
    terminal.draw(|frame| presenter.render(&mut ui, frame, false))?;
    reference.draw(|frame| fresh.draw(frame))?;
    assert_eq!(terminal.backend().buffer(), reference.backend().buffer());
    let sel_bg = ui.palette.selection();
    assert!(terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .any(|c| c.bg == sel_bg));

    // Dismiss selection without moving cursor or editing text (as Ctrl+C or cursor click does).
    for target in [&mut ui, &mut fresh] {
        let ratatui_textarea::DataCursor(row, col) = target.input.composer.cursor();
        target.input.composer.point((row, col), false);
    }
    terminal.draw(|frame| presenter.render(&mut ui, frame, false))?;
    reference.draw(|frame| fresh.draw(frame))?;
    assert_eq!(terminal.backend().buffer(), reference.backend().buffer());
    assert!(terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .all(|c| c.bg != sel_bg));
    Ok(())
}

#[test]
fn a_retained_frame_is_the_full_frame_and_names_every_write() -> crate::test_support::Result {
    let script = |full: bool, light: bool| -> crate::test_support::Result<Vec<_>> {
        let mut terminal = Terminal::new(TestBackend::new(60, 20))?;
        let (mut ui, mut presenter) = (Ui::new(light), Presenter::default());
        let mut shown = Vec::new();
        let mut text = String::from("first 界 row\n");
        for step in 0..24_usize {
            match step {
                6 => terminal.backend_mut().resize(47, 13),
                9 => ui.status = "Reconnecting".into(),
                12 => ui.transcript.scroll = 4,
                15 => ui.transcript.scroll = 0,
                18 => {
                    ui.input.composer.insert_str("draft");
                }
                _ => text.push_str(&format!("line {step} 👩🏽‍💻 | `code`\n\n")),
            }
            let row = crate::test_support::slice(SliceKind::Text, 0, text.as_str(), false);
            ui.transcript.update(step == 0, 0, vec![row]);
            while ui.transcript.drain() {}
            ui.transcript.observe_compacting((20..22).contains(&step));
            if full {
                presenter.chrome = None;
            }
            terminal.draw(|frame| presenter.render(&mut ui, frame, false))?;
            shown.push(terminal.backend().buffer().clone());
        }
        if !full {
            // Nothing new: only the bands a stream frame always repaints.
            terminal.draw(|frame| presenter.render(&mut ui, frame, false))?;
            assert_eq!(presenter.damage.len(), 3, "{:?}", presenter.damage);
        }
        Ok(shown)
    };
    for light in [false, true] {
        for (step, (retained, full)) in script(false, light)?
            .into_iter()
            .zip(script(true, light)?)
            .enumerate()
        {
            assert_eq!(retained, full, "light={light} step={step}");
        }
    }
    Ok(())
}

#[test]
fn a_borrowed_capture_sees_every_text_the_kept_one_owns() {
    let area = ratatui::layout::Rect::new(0, 0, 80, 24);
    let mut ui = Ui::new(false);
    let mut kept = super::Chrome::capture(&ui, area).into_owned();
    assert!(kept.matches(&ui, area));
    assert!(!kept.matches(&ui, ratatui::layout::Rect::new(0, 0, 80, 23)));
    let edits: [fn(&mut Ui); 5] = [
        |ui| ui.status.push('!'),
        |ui| {
            ui.input.composer.insert_str("draft\nsecond");
        },
        |ui| ui.clipboard.notice("Copied", std::time::Duration::ZERO),
        |ui| ui.palette = crate::transcript::palette::Palette::new(true),
        |ui| ui.session.edit().title.push('t'),
    ];
    for (index, edit) in edits.into_iter().enumerate() {
        edit(&mut ui);
        assert!(!kept.matches(&ui, area), "edit {index} went unseen");
        kept = super::Chrome::capture(&ui, area).into_owned();
        assert!(kept.matches(&ui, area));
    }
}
