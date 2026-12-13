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
