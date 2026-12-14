//! Composer edits have one bounded undo owner, including completion replacement.
use ratatui_textarea::{CursorMove, Input, Key, TextArea, WrapMode};
use std::{collections::VecDeque, ops::Deref};

const MAX_EDITS: usize = 128;
const MAX_HISTORY_BYTES: usize = 4 * 1024 * 1024;

// Store text contiguously: one String per line amplifies multiline history.
#[derive(Clone)]
struct Snapshot {
    text: String,
    cursor: (usize, usize),
}
impl Snapshot {
    fn capture(area: &TextArea<'_>) -> Self {
        Self {
            text: area.lines().join("\n"),
            cursor: {
                let ratatui_textarea::DataCursor(row, col) = area.cursor();
                (row, col)
            },
        }
    }
    fn bytes(&self) -> usize {
        self.text.capacity()
    }
}

#[derive(Clone)]
pub struct Editor<'a> {
    area: TextArea<'a>,
    undo: VecDeque<Snapshot>,
    redo: VecDeque<Snapshot>,
    limit: usize,
    /// The undo depth where a modal insert began; its edits undo as one.
    group: Option<usize>,
    /// Copy-on-select already copied the active selection on mouse release.
    selection_copied: bool,
}
impl Default for Editor<'_> {
    fn default() -> Self {
        Self::new(vec![String::new()])
    }
}
impl<'a> Deref for Editor<'a> {
    type Target = TextArea<'a>;
    fn deref(&self) -> &Self::Target {
        &self.area
    }
}
impl<'a> Editor<'a> {
    pub fn new(lines: Vec<String>) -> Self {
        let mut area = TextArea::new(lines);
        // Native selection replacement records two edits. Snapshot transactions
        // retain the complete draft/cursor and keep only one undo stack.
        area.set_max_histories(0);
        Self {
            area,
            undo: VecDeque::new(),
            redo: VecDeque::new(),
            limit: MAX_EDITS,
            group: None,
            selection_copied: false,
        }
    }
    pub fn set_max_histories(&mut self, limit: usize) {
        self.limit = limit.min(MAX_EDITS);
        self.group = None;
        self.undo.clear();
        self.redo.clear();
    }
    pub fn set_wrap_mode(&mut self, mode: WrapMode) {
        self.area.set_wrap_mode(mode);
    }
    /// Record that copy-on-select copied the active selection, so Ctrl+C
    /// dismisses it rather than copying it again.
    pub fn mark_selection_copied(&mut self) {
        self.selection_copied = self.area.is_selecting();
    }
    pub fn selection_copied(&self) -> bool {
        self.selection_copied && self.area.is_selecting()
    }
    pub fn move_cursor(&mut self, movement: CursorMove) {
        self.selection_copied = false;
        self.area.move_cursor(movement);
    }
    /// Put the cursor at `(row, column)`. `extend` keeps, or begins where
    /// the cursor was, a selection; otherwise any selection ends.
    pub fn point(&mut self, at: (usize, usize), extend: bool) {
        self.selection_copied = false;
        if !extend {
            self.area.cancel_selection();
        } else if !self.area.is_selecting() {
            self.area.start_selection();
        }
        goto(&mut self.area, at);
    }
    pub fn edit(&mut self, apply: impl FnOnce(&mut TextArea<'a>)) -> bool {
        self.selection_copied = false;
        let before = Snapshot::capture(&self.area);
        apply(&mut self.area);
        if self
            .area
            .lines()
            .iter()
            .map(String::as_str)
            .eq(before.text.split('\n'))
        {
            return false;
        }
        self.redo.clear();
        if self.limit > 0 {
            self.undo.push_back(before);
            self.trim_history();
        }
        true
    }
    /// Replace the whole draft with `text`. A selection ends first: the
    /// area's own clear would otherwise delete only the selected part.
    pub fn replace(&mut self, text: &str) -> bool {
        self.edit(|area| {
            area.cancel_selection();
            area.clear();
            area.insert_str(text);
        })
    }
    pub fn insert_str(&mut self, text: impl AsRef<str>) -> bool {
        self.edit(|area| {
            area.insert_str(text);
        })
    }
    pub fn input(&mut self, input: impl Into<Input>) -> bool {
        let input = input.into();
        match input {
            Input {
                key: Key::Char('u'),
                ctrl: true,
                alt: false,
                ..
            } => self.undo(),
            Input {
                key: Key::Char('r'),
                ctrl: true,
                alt: false,
                ..
            } => self.redo(),
            _ => self.edit(|area| {
                area.input(input);
            }),
        }
    }
    /// Later edits undo together until [`Self::end_group`].
    pub fn begin_group(&mut self) {
        self.group = Some(self.undo.len());
    }
    /// Keep only the snapshot from before the group began.
    pub fn end_group(&mut self) {
        if let Some(depth) = self.group.take() {
            if self.undo.len() > depth + 1 {
                self.undo.drain(depth + 1..);
            }
        }
    }
    pub fn undo(&mut self) -> bool {
        // Undoing ends any open group: its depth no longer names its start.
        self.group = None;
        let Some(before) = self.undo.pop_back() else {
            return false;
        };
        let current = self.restore(before);
        self.redo.push_back(current);
        self.trim_history();
        true
    }
    pub fn redo(&mut self) -> bool {
        self.group = None;
        let Some(after) = self.redo.pop_back() else {
            return false;
        };
        let current = self.restore(after);
        self.undo.push_back(current);
        self.trim_history();
        true
    }
    fn history_bytes(&self) -> usize {
        (self.undo.capacity() + self.redo.capacity()) * std::mem::size_of::<Snapshot>()
            + self
                .undo
                .iter()
                .chain(&self.redo)
                .map(Snapshot::bytes)
                .sum::<usize>()
    }
    fn trim_history(&mut self) {
        while self.undo.len() + self.redo.len() > self.limit
            || self.history_bytes() > MAX_HISTORY_BYTES
        {
            let oldest = if !self.undo.is_empty() {
                if let Some(depth) = &mut self.group {
                    *depth = depth.saturating_sub(1);
                }
                self.undo.pop_front()
            } else {
                self.redo.pop_front()
            };
            if oldest.is_none() {
                break;
            }
        }
    }
    fn restore(&mut self, state: Snapshot) -> Snapshot {
        self.selection_copied = false;
        let current = Snapshot::capture(&self.area);
        // Keep configuration and kill/yank state; text history owns only text/cursor.
        let yank = self.area.yank_text();
        self.area.cancel_selection();
        self.area.clear();
        self.area.insert_str(&state.text);
        goto(&mut self.area, state.cursor);
        self.area.set_yank_text(yank);
        current
    }
}

/// Put the cursor at `(row, column)`, clamped to the text.
pub fn goto(area: &mut TextArea<'_>, (row, column): (usize, usize)) {
    let max = usize::from(u16::MAX);
    area.move_cursor(CursorMove::Jump(
        row.min(max) as u16,
        column.min(max) as u16,
    ));
    // A valid 64 KiB draft can put its last row or column one past u16.
    for _ in max..row {
        area.move_cursor(CursorMove::Down);
    }
    for _ in max..column {
        area.move_cursor(CursorMove::Forward);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    #[test]
    fn maximum_draft_cursor_survives_undo_and_redo() {
        for text in ["x".repeat(65_536), "\n".repeat(65_536)] {
            let mut editor = Editor::default();
            editor.insert_str(&text);
            let cursor = editor.cursor();
            editor.input(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
            assert!(editor.undo());
            assert_eq!(editor.cursor(), cursor);
            assert!(editor.redo());
            assert!(editor.undo());
            assert_eq!(editor.cursor(), cursor);
            editor.insert_str("!");
            assert!(editor.lines().join("\n").ends_with('!'));
        }
    }

    #[test]
    fn multiline_history_is_bounded_and_keeps_recent_edits_atomic() {
        let text = "x\n".repeat(32000);
        let mut editor = Editor::default();
        editor.insert_str(&text);
        for _ in 0..128 {
            editor.insert_str("a");
        }
        assert!(editor.history_bytes() <= MAX_HISTORY_BYTES);
        assert!(editor.undo());
        assert_eq!(editor.lines().last(), Some(&"a".repeat(127)));
        assert!(editor.redo());
        assert_eq!(editor.lines().last(), Some(&"a".repeat(128)));
    }

    #[test]
    fn replacing_a_draft_with_a_selection_replaces_all_of_it() {
        let mut editor = Editor::default();
        editor.insert_str("keep none of this");
        // Anchored mid-draft: the area's own clear deletes only what lies
        // before the anchor.
        editor.move_cursor(CursorMove::Head);
        editor.move_cursor(CursorMove::WordForward);
        editor.input(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT));
        assert!(editor.is_selecting());
        editor.replace("");
        assert_eq!(editor.lines(), [""]);
    }

    #[test]
    fn undo_keeps_the_latest_kill_available_for_yank() {
        let mut editor = Editor::default();
        editor.insert_str("keep this kill");
        editor.move_cursor(CursorMove::Head);
        editor.input(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert_eq!(editor.yank_text(), "keep this kill");
        assert!(editor.undo());
        assert_eq!(editor.lines(), ["keep this kill"]);
        assert_eq!(editor.yank_text(), "keep this kill");
        assert!(editor.redo());
        assert_eq!(editor.yank_text(), "keep this kill");
        editor.input(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL));
        assert_eq!(editor.lines(), ["keep this kill"]);
    }
}
