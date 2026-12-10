//! Opt-in modal editing of the composer draft.
//!
//! Insert mode leaves every key to the ordinary composer except `Esc`. Normal
//! mode owns unmodified printable keys, so they move and edit instead of
//! typing, and passes chords, function keys and `Enter` on unchanged.
use crate::editor::{goto, Editor};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_textarea::{CursorMove, DataCursor, TextArea};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operator {
    Delete,
    Change,
    Yank,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Insert,
    Normal,
    /// `g` waits for the second `g` of `gg`.
    Go,
    OperatorPending(Operator),
}

/// What a key did in Vim mode.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The key moved, edited or changed mode; `edited` when the text changed.
    Handled { edited: bool },
    /// The key belongs to the ordinary composer path.
    Pass,
    /// The edit would exceed the draft bound and was not made.
    TooLarge,
}

#[derive(Default)]
struct Register {
    text: String,
    linewise: bool,
}

#[derive(Default)]
pub struct Vim {
    mode: Mode,
    register: Register,
}

#[derive(Clone, Copy)]
enum Motion {
    Move(CursorMove),
    FirstNonBlank,
    /// `e`: the character under the cursor is part of the range.
    WordEnd,
    /// `w`: an operator stops at the end of the line.
    WordForward,
    /// `cw` on a word: just past the word's last character, on its row.
    WordTail,
}

impl Motion {
    fn of(ch: char) -> Option<Self> {
        Some(match ch {
            'h' => Self::Move(CursorMove::Back),
            'l' => Self::Move(CursorMove::Forward),
            'j' => Self::Move(CursorMove::Down),
            'k' => Self::Move(CursorMove::Up),
            'w' => Self::WordForward,
            'b' => Self::Move(CursorMove::WordBack),
            'e' => Self::WordEnd,
            '0' => Self::Move(CursorMove::Head),
            '^' => Self::FirstNonBlank,
            '$' => Self::Move(CursorMove::End),
            _ => return None,
        })
    }

    fn apply(self, area: &mut TextArea<'_>) {
        let DataCursor(_, column) = area.cursor();
        match self {
            // `h` and `l` stay on their line.
            Self::Move(CursorMove::Back) if column == 0 => {}
            Self::Move(CursorMove::Forward) if column >= line(area).chars().count() => {}
            Self::Move(movement) => area.move_cursor(movement),
            Self::FirstNonBlank => first_non_blank(area),
            Self::WordEnd => area.move_cursor(CursorMove::WordEnd),
            Self::WordForward => area.move_cursor(CursorMove::WordForward),
            Self::WordTail => {
                let row = area.cursor().0;
                let mut rest = line(area).chars().skip(column);
                let class = rest.next().map(kind);
                let length = 1 + rest.take_while(|c| Some(kind(*c)) == class).count();
                goto(area, (row, column + length));
            }
        }
    }
}

impl Vim {
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// The mode indicator shown on the composer.
    pub fn label(&self) -> &'static str {
        match self.mode {
            Mode::Insert => "-- INSERT --",
            Mode::Normal => "-- NORMAL --",
            Mode::Go => "-- NORMAL -- g",
            Mode::OperatorPending(Operator::Delete) => "-- NORMAL -- d",
            Mode::OperatorPending(Operator::Change) => "-- NORMAL -- c",
            Mode::OperatorPending(Operator::Yank) => "-- NORMAL -- y",
        }
    }

    /// Start over in Insert with an empty register.
    pub fn reset(&mut self, editor: &mut Editor<'_>) {
        editor.end_group();
        *self = Self::default();
    }

    /// Follow a draft replaced outside Vim: close the open undo group, drop
    /// a pending operator and rest Normal mode on a character.
    pub fn settle(&mut self, editor: &mut Editor<'_>) {
        editor.end_group();
        if self.mode != Mode::Insert {
            self.mode = Mode::Normal;
            clamp(editor);
        }
    }

    /// Route `key`; `room` is how many bytes the draft may still grow.
    pub fn key(&mut self, key: KeyEvent, editor: &mut Editor<'_>, room: usize) -> Outcome {
        if self.mode == Mode::Insert {
            if key.code != KeyCode::Esc || !key.modifiers.is_empty() {
                return Outcome::Pass;
            }
            editor.end_group();
            self.mode = Mode::Normal;
            editor.edit(|area| Motion::Move(CursorMove::Back).apply(area));
            return Outcome::Handled { edited: false };
        }
        let pending = self.mode != Mode::Normal;
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            self.mode = Mode::Normal;
            return Outcome::Pass;
        }
        let ch = match key.code {
            KeyCode::Char(ch) => ch,
            KeyCode::Backspace | KeyCode::Left => 'h',
            KeyCode::Right => 'l',
            // An empty draft leaves Delete to the held-message controls.
            KeyCode::Delete if !editor.is_empty() => 'x',
            KeyCode::Esc if pending => {
                self.mode = Mode::Normal;
                return Outcome::Handled { edited: false };
            }
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
                return Outcome::Handled { edited: false }
            }
            KeyCode::Enter => {
                // Like a shell's Vi mode, the next draft starts in Insert.
                self.mode = Mode::Insert;
                return Outcome::Pass;
            }
            _ => {
                self.mode = Mode::Normal;
                return Outcome::Pass;
            }
        };
        let outcome = match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Go => {
                if ch == 'g' {
                    editor.move_cursor(CursorMove::Top);
                    editor.edit(first_non_blank);
                }
                Outcome::Handled { edited: false }
            }
            Mode::OperatorPending(operator) => self.operate(operator, ch, editor),
            Mode::Normal | Mode::Insert => self.normal(ch, editor, room),
        };
        if self.mode != Mode::Insert {
            clamp(editor);
        }
        outcome
    }

    fn normal(&mut self, ch: char, editor: &mut Editor<'_>, room: usize) -> Outcome {
        if let Some(motion) = Motion::of(ch) {
            editor.edit(|area| motion.apply(area));
            return Outcome::Handled { edited: false };
        }
        let edited = match ch {
            'g' => {
                self.mode = Mode::Go;
                false
            }
            'G' => {
                editor.move_cursor(CursorMove::Bottom);
                editor.edit(first_non_blank);
                false
            }
            'd' | 'c' | 'y' => {
                self.mode = Mode::OperatorPending(match ch {
                    'd' => Operator::Delete,
                    'c' => Operator::Change,
                    _ => Operator::Yank,
                });
                false
            }
            'D' => return self.operate(Operator::Delete, '$', editor),
            'C' => return self.operate(Operator::Change, '$', editor),
            'x' => return self.operate(Operator::Delete, 'l', editor),
            'p' | 'P' => return self.put(ch == 'p', editor, room),
            'u' => editor.undo(),
            'i' | 'a' | 'I' | 'A' | 'o' | 'O' => return self.insert(ch, editor, room),
            _ => false,
        };
        Outcome::Handled { edited }
    }

    fn insert(&mut self, ch: char, editor: &mut Editor<'_>, room: usize) -> Outcome {
        if matches!(ch, 'o' | 'O') && room == 0 {
            return Outcome::TooLarge;
        }
        self.mode = Mode::Insert;
        editor.begin_group();
        let edited = editor.edit(|area| match ch {
            'a' if !line(area).is_empty() => area.move_cursor(CursorMove::Forward),
            'I' => first_non_blank(area),
            'A' => area.move_cursor(CursorMove::End),
            'o' => {
                area.move_cursor(CursorMove::End);
                area.insert_newline();
            }
            'O' => {
                area.move_cursor(CursorMove::Head);
                area.insert_newline();
                area.move_cursor(CursorMove::Up);
            }
            _ => {}
        });
        Outcome::Handled { edited }
    }

    fn operate(&mut self, operator: Operator, ch: char, editor: &mut Editor<'_>) -> Outcome {
        let letter = match operator {
            Operator::Delete => 'd',
            Operator::Change => 'c',
            Operator::Yank => 'y',
        };
        let DataCursor(row, column) = editor.cursor();
        let last = editor.lines().len().saturating_sub(1);
        let rows = match ch {
            _ if ch == letter => Some((row, row)),
            'j' => Some((row, (row + 1).min(last))),
            'k' => Some((row.saturating_sub(1), row)),
            'G' => Some((row, last)),
            _ => None,
        };
        if let Some(rows) = rows {
            return Outcome::Handled {
                edited: self.lines(operator, rows, editor),
            };
        }
        let Some(mut motion) = Motion::of(ch) else {
            return Outcome::Handled { edited: false };
        };
        let on_word = line(editor)
            .chars()
            .nth(column)
            .is_some_and(|c| !c.is_whitespace());
        if operator == Operator::Change && on_word && matches!(motion, Motion::WordForward) {
            // `cw` on a word changes to its end, keeping the following space.
            motion = Motion::WordTail;
        }
        if operator == Operator::Change {
            editor.begin_group();
            self.mode = Mode::Insert;
        }
        let mut spanned = false;
        let edited = editor.edit(|area| {
            area.start_selection();
            motion.apply(area);
            match motion {
                Motion::WordEnd => area.move_cursor(CursorMove::Forward),
                Motion::WordForward if area.cursor().0 != row => {
                    // `dw` on a line's last word stops at the end of that line.
                    goto(area, (row, column));
                    area.start_selection();
                    area.move_cursor(CursorMove::End);
                }
                _ => {}
            }
            spanned = area.cursor() != (row, column);
            if operator == Operator::Yank {
                area.copy();
                let DataCursor(end_row, end_column) = area.cursor();
                goto(area, (row, column).min((end_row, end_column)));
            } else {
                area.cut();
            }
        });
        let text = editor.yank_text();
        // A zero-width yank keeps the register it found.
        if edited || (operator == Operator::Yank && spanned) {
            self.register = Register {
                text,
                linewise: false,
            };
        }
        Outcome::Handled { edited }
    }

    /// Apply `operator` to whole rows `first..=last`.
    fn lines(
        &mut self,
        operator: Operator,
        (first, last): (usize, usize),
        editor: &mut Editor<'_>,
    ) -> bool {
        let rows = editor.lines().get(first..=last).unwrap_or_default();
        let mut text = rows.join("\n");
        text.push('\n');
        self.register = Register {
            text,
            linewise: true,
        };
        let count = editor.lines().len();
        match operator {
            Operator::Yank => false,
            Operator::Change => {
                editor.begin_group();
                self.mode = Mode::Insert;
                editor.edit(|area| {
                    goto(area, (first, 0));
                    area.start_selection();
                    goto(area, (last, 0));
                    area.move_cursor(CursorMove::End);
                    area.cut();
                })
            }
            Operator::Delete => editor.edit(|area| {
                if last + 1 < count {
                    goto(area, (first, 0));
                    area.start_selection();
                    goto(area, (last + 1, 0));
                } else if first > 0 {
                    goto(area, (first - 1, 0));
                    area.move_cursor(CursorMove::End);
                    area.start_selection();
                    goto(area, (last, 0));
                    area.move_cursor(CursorMove::End);
                } else {
                    area.move_cursor(CursorMove::Top);
                    area.move_cursor(CursorMove::Head);
                    area.start_selection();
                    area.move_cursor(CursorMove::Bottom);
                    area.move_cursor(CursorMove::End);
                }
                area.cut();
                goto(area, (first.min(area.lines().len().saturating_sub(1)), 0));
                first_non_blank(area);
            }),
        }
    }

    /// `p` puts the register after the cursor or line; `P` before.
    fn put(&mut self, after: bool, editor: &mut Editor<'_>, room: usize) -> Outcome {
        let Register { text, linewise } = &self.register;
        if text.is_empty() {
            return Outcome::Handled { edited: false };
        }
        if text.len() > room {
            return Outcome::TooLarge;
        }
        let edited = editor.edit(|area| {
            if *linewise {
                let body = text.strip_suffix('\n').unwrap_or(text);
                if after {
                    area.move_cursor(CursorMove::End);
                    area.insert_newline();
                    area.insert_str(body);
                } else {
                    area.move_cursor(CursorMove::Head);
                    area.insert_str(text);
                    area.move_cursor(CursorMove::Up);
                }
                // Rest on the first put line.
                let row = area.cursor().0.saturating_sub(body.matches('\n').count());
                goto(area, (row, 0));
                first_non_blank(area);
            } else {
                if after && !line(area).is_empty() {
                    area.move_cursor(CursorMove::Forward);
                }
                area.insert_str(text);
                area.move_cursor(CursorMove::Back);
            }
        });
        Outcome::Handled { edited }
    }
}

fn line<'t>(area: &'t TextArea<'_>) -> &'t str {
    area.lines().get(area.cursor().0).map_or("", String::as_str)
}

/// Word classes as the editor's word motions draw them.
fn kind(c: char) -> u8 {
    if c.is_whitespace() {
        0
    } else if c.is_ascii_punctuation() && c != '_' {
        1
    } else {
        2
    }
}

fn first_non_blank(area: &mut TextArea<'_>) {
    let row = area.cursor().0;
    let column = line(area).chars().take_while(|c| c.is_whitespace()).count();
    goto(area, (row, column));
}

/// Normal mode rests on a character, never past the end of a nonempty line.
fn clamp(editor: &mut Editor<'_>) {
    let DataCursor(row, column) = editor.cursor();
    let length = editor
        .lines()
        .get(row)
        .map_or(0, |line| line.chars().count());
    if length > 0 && column >= length {
        editor.edit(|area| goto(area, (row, length - 1)));
    }
}

#[cfg(test)]
mod tests;
