use super::*;

fn three() -> Picker {
    Picker::new(
        [
            ("third prompt", true),
            ("second\nprompt", true),
            ("first pro", false),
        ]
        .into_iter(),
    )
}

fn shown(text: &str, whole: bool) -> Option<ShownPrompt> {
    Some(ShownPrompt {
        text: text.into(),
        whole,
    })
}

#[test]
fn rows_count_back_as_rewind_does_and_esc_never_runs_anything() {
    let mut picker = three();
    assert_eq!(
        picker
            .rows
            .iter()
            .map(|row| row.prompts)
            .collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert_eq!(picker.rows[1].excerpt, "second…");
    // Esc backs out of each stage without running a command.
    assert_eq!(picker.key(KeyCode::Down), Outcome::Stay);
    assert_eq!(picker.key(KeyCode::Enter), Outcome::Stay);
    assert_eq!(picker.key(KeyCode::Char('r')), Outcome::Stay);
    assert_eq!(picker.key(KeyCode::Esc), Outcome::Stay);
    assert_eq!(picker.key(KeyCode::Esc), Outcome::Stay);
    assert_eq!(picker.key(KeyCode::Esc), Outcome::Close);
}

#[test]
fn each_choice_runs_its_existing_command_only_after_confirmation() {
    let mut picker = three();
    picker.key(KeyCode::End);
    picker.key(KeyCode::Enter);
    // An unbound key changes nothing.
    assert_eq!(picker.key(KeyCode::Char('x')), Outcome::Stay);
    picker.key(KeyCode::Char('r'));
    assert_eq!(
        picker.key(KeyCode::Enter),
        Outcome::Run {
            command: "/rewind 3".into(),
            // A truncated prompt still counts, and binds as a prefix.
            shown: shown("first pro", false),
            next: None
        }
    );

    let mut files = three();
    files.key(KeyCode::Enter);
    // The file review is read-only, so it needs no confirmation.
    assert_eq!(
        files.key(KeyCode::Char('f')),
        Outcome::Run {
            command: "/undo".into(),
            shown: None,
            next: None
        }
    );

    let mut both = three();
    both.key(KeyCode::Down);
    both.key(KeyCode::Enter);
    both.key(KeyCode::Char('b'));
    assert_eq!(both.key(KeyCode::Char('n')), Outcome::Stay);
    both.key(KeyCode::Char('b'));
    let Outcome::Run {
        command,
        shown: bound,
        next,
    } = both.key(KeyCode::Char('y'))
    else {
        panic!("a confirmed choice did not run");
    };
    assert_eq!(command, "/rewind 2");
    assert_eq!(bound, shown("second\nprompt", true));
    assert!(next.is_some_and(|next| next.contains("/undo")));
}

#[test]
fn an_empty_history_offers_nothing_to_run() {
    let mut picker = Picker::new(std::iter::empty());
    assert_eq!(picker.key(KeyCode::Char('r')), Outcome::Stay);
    assert_eq!(picker.key(KeyCode::Enter), Outcome::Close);
}

#[test]
fn rows_stop_at_the_rewind_bound() {
    let prompts = vec![("p", true); MAX_CHECKPOINTS + 5];
    let picker = Picker::new(prompts.iter().copied());
    assert_eq!(picker.rows.len(), MAX_CHECKPOINTS);
}

#[test]
fn every_stage_paints_in_a_tiny_and_a_zero_area() {
    let mut picker = three();
    for size in [(0, 0), (1, 1), (8, 3), (80, 20)] {
        let backend = ratatui::backend::TestBackend::new(size.0, size.1);
        let mut terminal = match ratatui::Terminal::new(backend) {
            Ok(terminal) => terminal,
            Err(error) => panic!("terminal: {error}"),
        };
        for key in [KeyCode::Null, KeyCode::Enter, KeyCode::Char('b')] {
            picker.key(key);
            if let Err(error) = terminal.draw(|frame| {
                picker.draw(
                    frame,
                    frame.area(),
                    crate::transcript::palette::Palette::new(false),
                )
            }) {
                panic!("draw: {error}");
            }
        }
        picker.key(KeyCode::Esc);
        picker.key(KeyCode::Esc);
    }
}

/// A row binds its rewind to the prompt's raw text, never the row's display
/// excerpt, so tabs and control characters cannot read as another prompt.
#[test]
fn a_rewind_binds_the_raw_prompt_not_its_display_excerpt() {
    let raw = "tab\there \u{1b}[31mred\u{7}\nsecond line";
    let mut picker = Picker::new([(raw, true)].into_iter());
    assert_ne!(picker.rows[0].excerpt, raw);
    picker.key(KeyCode::Enter);
    picker.key(KeyCode::Char('r'));
    assert_eq!(
        picker.key(KeyCode::Enter),
        Outcome::Run {
            command: "/rewind 1".into(),
            shown: shown(raw, true),
            next: None
        }
    );
}
