//! The assistant's questions, one at a time: what a row, a button and Enter
//! each do, and how answering one question leads to the next. Nothing here
//! sends an answer except Submit, or Enter once every question has one.
use super::{draft::Draft, fields, Request};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use grapt_client::wire::{FormField, FormValue};

/// A part of the card the pointer can press.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Press {
    /// An offered option or a written answer, by its row.
    Option(usize),
    /// The row that opens the written answer.
    Other,
    Back,
    Next,
    Submit,
    Decline,
    /// Back behind the row of waiting questions, unanswered.
    Later,
}

impl Draft {
    /// Whether `field` holds an answer the question accepts.
    pub(super) fn answered(&self, field: &FormField) -> bool {
        self.values
            .get(&field.key)
            .is_some_and(|value| fields::validate_value(field, value).is_ok())
    }

    /// Why the shown question has no answer to send: what is wrong with the
    /// one it holds, or that it holds none.
    fn trouble(&self) -> String {
        let held = self
            .current()
            .and_then(|field| Some((field, self.values.get(&field.key)?)));
        match held {
            Some((field, value)) if !matches!(value, FormValue::Texts(items) if items.is_empty()) => {
                fields::validate_value(field, value).err().map(|error| error.to_string())
            }
            _ => None,
        }
        .unwrap_or_else(|| "This question still needs an answer".into())
    }

    /// The shown question's place among the visible ones, and their count.
    pub(super) fn progress(&self) -> (usize, usize) {
        let visible = self.visible_fields();
        let at = visible.iter().position(|index| *index == self.field);
        (at.unwrap_or(0), visible.len())
    }

    /// The first question, in order, that still needs an answer.
    pub(super) fn unanswered(&self) -> Option<usize> {
        self.visible_fields().into_iter().find(|index| {
            self.row
                .fields
                .get(*index)
                .is_some_and(|field| !self.answered(field))
        })
    }

    pub(super) fn card_key(&mut self, key: KeyEvent) -> Option<Request> {
        self.note.clear();
        match key.code {
            KeyCode::Tab => self.turn(1),
            KeyCode::BackTab => self.turn(-1),
            KeyCode::Enter if key.modifiers.is_empty() && self.custom_edit => self.write(),
            KeyCode::Enter if key.modifiers.is_empty() => return self.proceed(),
            _ => {
                let control = key.modifiers.contains(KeyModifiers::CONTROL);
                self.edit_field(key, control);
                // Space chooses like a click, so one answer leads on.
                let options = self
                    .current()
                    .is_some_and(|field| matches!(fields::input(field), Ok(fields::Input::Choice)));
                if key.code == KeyCode::Char(' ') && options && !self.custom_edit {
                    self.lead_on();
                }
            }
        }
        None
    }

    pub(super) fn press(&mut self, press: Press) -> Option<Request> {
        if !self.editable() {
            // An unconfirmed decision may only be sent again as it was.
            return match press {
                Press::Submit => self.decision_key(KeyCode::Char('s')),
                Press::Decline => self.decision_key(KeyCode::Char('r')),
                Press::Option(_) | Press::Other | Press::Back | Press::Next | Press::Later => None,
            };
        }
        self.note.clear();
        match press {
            Press::Option(row) => {
                if self.leave() {
                    self.choose(row);
                    self.lead_on();
                }
            }
            Press::Other if !self.custom_edit => self.edit_custom(true),
            Press::Other => {}
            Press::Back => self.turn(-1),
            Press::Next => self.turn(1),
            Press::Submit => return self.submit(),
            Press::Decline => return self.decision_key(KeyCode::Char('r')),
            // The board's own: it hides the card.
            Press::Later => {}
        }
        None
    }

    /// Send every answer, or show the first question that has none.
    pub(super) fn submit(&mut self) -> Option<Request> {
        if self.decision.is_none() && self.editable() {
            if !self.leave() {
                return None;
            }
            if let Some(missing) = self.unanswered() {
                self.show(missing);
                self.note = self.trouble();
                return None;
            }
        }
        self.decision_key(KeyCode::Char('s'))
    }

    /// Enter on a list: choose the highlighted row, or go on once it is. It
    /// never takes a chosen answer back.
    fn proceed(&mut self) -> Option<Request> {
        let field = self.current()?.clone();
        let input = fields::input(&field).ok()?;
        if matches!(input, fields::Input::Choice | fields::Input::Multi) {
            let row = self.choices.get(&field.key).copied().unwrap_or(0);
            let Some(value) = self.choice_values(&field).get(row).cloned() else {
                self.edit_custom(true);
                return None;
            };
            let chosen = match self.values.get(&field.key) {
                Some(FormValue::Text(text)) => *text == value,
                Some(FormValue::Texts(items)) => !items.is_empty(),
                _ => false,
            };
            if !chosen {
                self.choose(row);
                self.lead_on();
                return None;
            }
        } else {
            self.save();
        }
        if !self.answered(&field) {
            self.note = self.trouble();
            return None;
        }
        let (at, count) = self.progress();
        if at + 1 < count {
            self.turn(1);
            return None;
        }
        self.submit()
    }

    /// Enter in the written answer: keep it, then lead on from it.
    fn write(&mut self) {
        if self
            .editor
            .lines()
            .iter()
            .all(|line| line.trim().is_empty())
        {
            self.note = "Type an answer first, or press Esc for the options".into();
        } else if self.leave() {
            self.lead_on();
        }
    }

    /// Having answered a question that takes one answer, show the next while
    /// any still needs one. Several answers may be wanted, so those stay.
    fn lead_on(&mut self) {
        let single = self
            .current()
            .is_some_and(|field| field.kind == "string" && self.answered(field));
        let Some(missing) = self.unanswered().filter(|_| single) else {
            return;
        };
        let (at, _) = self.progress();
        let next = self.visible_fields().get(at + 1).copied();
        self.show(next.unwrap_or(missing));
    }

    fn turn(&mut self, step: isize) {
        let visible = self.visible_fields();
        let (at, count) = self.progress();
        if count > 1 && self.leave() {
            let count = count.cast_signed();
            let to = (at.cast_signed() + step).rem_euclid(count);
            self.show(visible[to.cast_unsigned()]);
        }
    }

    fn show(&mut self, field: usize) {
        self.field = field;
        self.custom_edit = false;
        self.restore();
        self.reveal();
    }

    /// Settle the open editor. A written answer is kept as an answer; false
    /// when it cannot be, and the editor stays open with the reason.
    fn leave(&mut self) -> bool {
        if !self.custom_edit {
            self.save();
            return true;
        }
        if self
            .editor
            .lines()
            .iter()
            .all(|line| line.trim().is_empty())
        {
            self.edit_custom(false);
            return true;
        }
        self.commit_custom();
        !self.custom_edit
    }

    fn current(&self) -> Option<&FormField> {
        self.row.fields.get(self.field)
    }
}

#[cfg(test)]
mod tests;
