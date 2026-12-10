use super::*;

fn press(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

/// Type `keys` from Normal mode at the start of `text`, with Insert-mode
/// keys reaching the editor as the composer would deliver them.
fn typed(text: &str, keys: &str) -> (Vim, Editor<'static>) {
    let mut editor = Editor::new(text.split('\n').map(String::from).collect());
    let mut vim = Vim {
        mode: Mode::Normal,
        ..Vim::default()
    };
    for ch in keys.chars() {
        let code = if ch == '\x1b' {
            KeyCode::Esc
        } else {
            KeyCode::Char(ch)
        };
        if vim.key(press(code, KeyModifiers::NONE), &mut editor, 1024) == Outcome::Pass {
            editor.input(press(code, KeyModifiers::NONE));
        }
    }
    (vim, editor)
}

#[test]
fn normal_mode_motions_and_operators_edit_the_draft_like_vim() {
    for (text, keys, expected, cursor) in [
        ("one two three", "wdw", "one three", (0, 4)),
        ("one two", "wcwX\x1b", "one X", (0, 4)),
        ("one\ntwo", "dw", "\ntwo", (0, 0)),
        ("ab cd", "$bC!\x1b", "ab !", (0, 3)),
        ("ab cd", "ywP", "ab ab cd", (0, 2)),
        ("ab", "$x", "a", (0, 0)),
        ("x\nab", "jhx", "x\nb", (1, 0)),
        ("héllo wörld", "wD", "héllo ", (0, 5)),
        ("héllo wörld", "$bdb", "wörld", (0, 0)),
        ("a\nb\nc", "Gdd", "a\nb", (1, 0)),
        ("only", "dd", "", (0, 0)),
        ("a\nb\nc", "dj", "c", (0, 0)),
        ("a\nb\nc", "jdk", "c", (0, 0)),
        ("a\nb", "yyp", "a\na\nb", (1, 0)),
        ("a\nb", "jyyP", "a\nb\nb", (1, 0)),
        ("  ab\ncd", "jcc\x1b", "  ab\n", (1, 0)),
        ("  ab\ncd", "jgg", "  ab\ncd", (0, 2)),
        ("ab\n  cd", "G", "ab\n  cd", (1, 2)),
        ("ab", "A12\x1bu", "ab", (0, 1)),
        ("ab", "oX\x1bu", "ab", (0, 0)),
        ("ab", "ddu", "ab", (0, 0)),
        ("ab", "Ox\x1b", "x\nab", (0, 0)),
        ("ab", "Ix\x1b", "xab", (0, 0)),
        ("ab", "dq", "ab", (0, 0)),
    ] {
        let (vim, editor) = typed(text, keys);
        let context = format!("{text:?} after {keys:?}");
        assert_eq!(editor.lines().join("\n"), expected, "{context}");
        assert_eq!(editor.cursor(), cursor, "{context}");
        assert_eq!(vim.mode(), Mode::Normal, "{context}");
    }
}

#[test]
fn only_draft_keys_are_taken_and_pending_state_is_visible() {
    let (mut vim, mut editor) = typed("ab", "d");
    assert_eq!(vim.label(), "-- NORMAL -- d");
    let esc = press(KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(
        vim.key(esc, &mut editor, 9),
        Outcome::Handled { edited: false }
    );
    // Idle Normal-mode Esc, chords and function keys keep their ordinary meaning.
    for key in [
        esc,
        press(KeyCode::Char('g'), KeyModifiers::CONTROL),
        press(KeyCode::F(8), KeyModifiers::NONE),
    ] {
        assert_eq!(vim.key(key, &mut editor, 9), Outcome::Pass, "{key:?}");
        assert_eq!(vim.mode(), Mode::Normal);
    }
    let shift_enter = press(KeyCode::Enter, KeyModifiers::SHIFT);
    assert_eq!(
        vim.key(shift_enter, &mut editor, 9),
        Outcome::Handled { edited: false }
    );
    let enter = press(KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(vim.key(enter, &mut editor, 9), Outcome::Pass);
    assert_eq!((vim.mode(), vim.label()), (Mode::Insert, "-- INSERT --"));
    let typed = press(KeyCode::Char('d'), KeyModifiers::NONE);
    assert_eq!(vim.key(typed, &mut editor, 9), Outcome::Pass);
}

#[test]
fn edits_past_the_draft_bound_are_refused_unchanged() {
    let (mut vim, mut editor) = typed("ab", "yy");
    for ch in ['p', 'o'] {
        let key = press(KeyCode::Char(ch), KeyModifiers::NONE);
        assert_eq!(vim.key(key, &mut editor, 0), Outcome::TooLarge);
        assert_eq!(editor.lines(), ["ab"]);
        assert_eq!(vim.mode(), Mode::Normal);
    }
}
