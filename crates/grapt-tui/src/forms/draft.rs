//! Editable state and input handling for one form.
//! Copyright 2025 OpenAI. Apache-2.0; see licenses/openai-codex/

use crate::forms::{
    choices, conditions, fields, validate, Decision, Request, Target, MAX_ANSWER, MAX_FIELD,
    MAX_FIELDS,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use grapt_client::wire::{FormField, FormRow, FormState, FormValue};
use ratatui_textarea::{CursorMove, TextArea};
use std::collections::BTreeMap;

pub(super) struct Draft {
    pub target: Option<Target>,
    pub row: FormRow,
    pub field: usize,
    pub scroll: usize,
    /// Whether the question card keeps the highlighted row in view, or the
    /// place the reader scrolled to.
    pub follow: bool,
    pub values: BTreeMap<String, FormValue>,
    pub inputs: BTreeMap<String, String>,
    pub choices: BTreeMap<String, usize>,
    pub custom_edit: bool,
    pub editor: TextArea<'static>,
    pub listed: bool,
    pub pending: bool,
    pub decision: Option<Decision>,
    pub state: Option<FormState>,
    pub note: String,
}
impl Draft {
    pub fn new(target: Option<Target>, row: FormRow) -> Self {
        let mut editor = TextArea::default();
        editor.set_max_histories(32);
        let mut draft = Self {
            target,
            row,
            field: 0,
            scroll: 0,
            follow: true,
            values: BTreeMap::new(),
            inputs: BTreeMap::new(),
            choices: BTreeMap::new(),
            custom_edit: false,
            editor,
            listed: true,
            pending: false,
            decision: None,
            state: None,
            note: "Answer explicitly with Ctrl+S; Ctrl+R declines the question".into(),
        };
        if super::is_ask(&draft.row) {
            draft.note.clear();
        }
        if draft
            .row
            .metadata
            .get("kind")
            .and_then(serde_json::Value::as_str)
            == Some("mcp-url-elicitation")
        {
            draft.note =
                "Choose accept or decline, then Ctrl+S. Ctrl+R cancels; Esc only closes.".into();
        }
        draft.seed_defaults();
        draft
    }

    fn seed_defaults(&mut self) {
        for field in self.row.fields.iter().take(MAX_FIELDS) {
            if fields::input(field).is_err() {
                continue;
            }
            if let Ok(Some(value)) = fields::default_value(field) {
                self.values.insert(field.key.clone(), value);
            }
        }
        let bytes = self
            .values
            .iter()
            .map(|(key, value)| key.len() + value.to_json().to_string().len() + 4)
            .sum::<usize>()
            + 13;
        if bytes > MAX_ANSWER {
            self.values.clear();
            self.note = "Defaults exceed the 64 KiB answer bound; enter answers explicitly".into();
            return;
        }
        if !self.values.is_empty() && !super::is_ask(&self.row) {
            self.note =
                "Defaults filled; review or edit, then Ctrl+S answers. Ctrl+R declines".into();
        }
        for field in &self.row.fields {
            match self.values.get(&field.key) {
                Some(FormValue::Text(text)) if field.attributes.contains_key("options") => {
                    if let Some(index) = fields::options(field)
                        .iter()
                        .position(|option| option["value"].as_str() == Some(text))
                    {
                        self.choices.insert(field.key.clone(), index);
                    }
                }
                Some(FormValue::Text(text)) => {
                    self.inputs.insert(field.key.clone(), text.clone());
                }
                Some(FormValue::Number(number)) => {
                    self.inputs.insert(field.key.clone(), number.to_string());
                }
                Some(FormValue::Texts(items)) => {
                    if let Some(index) = items.first().and_then(|value| {
                        fields::options(field)
                            .iter()
                            .position(|option| option["value"].as_str() == Some(value))
                    }) {
                        self.choices.insert(field.key.clone(), index);
                    }
                }
                _ => {}
            }
        }
        self.restore();
    }

    pub(super) fn visible_fields(&self) -> Vec<usize> {
        conditions::project(&self.row, &self.values)
            .map(|(visible, _)| visible)
            .unwrap_or_else(|_| (0..self.row.fields.len().min(MAX_FIELDS)).collect())
    }

    fn addressed(&self) -> bool {
        self.target
            .as_ref()
            .is_some_and(|target| target.owner_matches(&self.row))
    }
    /// Bring the highlighted row back into view.
    pub(super) fn reveal(&mut self) {
        self.scroll = 0;
        self.follow = true;
    }
    pub(super) fn editable(&self) -> bool {
        self.addressed()
            && self.listed
            && !self.pending
            && self.decision.is_none()
            && self.state.as_ref().is_none_or(FormState::is_open)
    }
    pub(super) fn save(&mut self) {
        if self.custom_edit {
            if let Some(field) = self.row.fields.get(self.field) {
                self.inputs
                    .insert(field.key.clone(), self.editor.lines().join("\n"));
            }
            return;
        }
        if let Some(field) = self.row.fields.get(self.field).filter(|field| {
            matches!(
                fields::input(field),
                Ok(fields::Input::Text | fields::Input::Number)
            )
        }) {
            let text = self.editor.lines().join("\n");
            self.inputs.insert(field.key.clone(), text.clone());
            let value = if text.is_empty() {
                self.values
                    .get(&field.key)
                    .filter(|value| matches!(value, FormValue::Text(text) if text.is_empty()))
                    .cloned()
            } else if field.kind == "string" {
                Some(FormValue::Text(text))
            } else {
                fields::parse_number(&text).ok().map(FormValue::Number)
            };
            if let Some(value) = value {
                self.values.insert(field.key.clone(), value);
            } else {
                self.values.remove(&field.key);
            }
        }
    }
    pub(super) fn restore(&mut self) {
        if self.custom_edit {
            if let Some(field) = self.row.fields.get(self.field) {
                if let Some(FormValue::Text(value)) = self.values.get(&field.key) {
                    self.inputs
                        .entry(field.key.clone())
                        .or_insert_with(|| value.clone());
                }
            }
        }
        let text = self
            .row
            .fields
            .get(self.field)
            .and_then(|field| self.inputs.get(&field.key))
            .map(String::as_str)
            .unwrap_or("");
        self.editor = TextArea::new(text.split('\n').map(str::to_owned).collect());
        self.editor.set_max_histories(32);
        self.editor.set_wrap_mode(ratatui_textarea::WrapMode::None);
        self.editor.move_cursor(CursorMove::Bottom);
        self.editor.move_cursor(CursorMove::End);
    }
    fn request(&mut self, decision: Option<Decision>) -> Option<Request> {
        if !self.addressed() {
            self.note = "Unattributed question; R cannot address this owner".into();
            return None;
        }
        if self.pending {
            return None;
        }
        self.pending = true;
        self.note = if decision.is_some() {
            "Sending once; answer draft kept until state confirms settlement"
        } else {
            "Reading form state; draft kept"
        }
        .into();
        Some(Request {
            target: self.target.clone()?,
            form: self.row.clone(),
            decision,
        })
    }
    pub fn key(&mut self, key: KeyEvent) -> Option<Request> {
        let ask = super::is_ask(&self.row);
        if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
            self.follow = false;
            self.scroll = if key.code == KeyCode::PageUp {
                self.scroll.saturating_sub(1)
            } else {
                self.scroll.saturating_add(1)
            };
            return None;
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if control && key.code == KeyCode::Char('o') {
            return self.request(None);
        }
        if ask && self.decision.is_none() && control && key.code == KeyCode::Char('s') {
            return self.submit();
        }
        if control && matches!(key.code, KeyCode::Char('s' | 'r')) {
            return self.decision_key(key.code);
        }
        if !self.editable() {
            if ask && key.code == KeyCode::Enter {
                return self.decision_key(KeyCode::Char('s'));
            }
            self.note =
                "Draft kept; Ctrl+O checks state. Retry only the original decision explicitly"
                    .into();
            return None;
        }
        if ask {
            return self.card_key(key);
        }
        let visible = self.visible_fields();
        let count = visible.len();
        if count > 0 && matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            self.save();
            self.custom_edit = false;
            let current = visible
                .iter()
                .position(|index| *index == self.field)
                .unwrap_or(0);
            self.field = visible[if key.code == KeyCode::BackTab {
                (current + count - 1) % count
            } else {
                (current + 1) % count
            }];
            self.restore();
            self.reveal();
            return None;
        }
        self.edit_field(key, control);
        None
    }

    pub(super) fn decision_key(&mut self, code: KeyCode) -> Option<Request> {
        // Recorded only when it is sent: one kept from a refused key would
        // later pass for a decision the service may have seen.
        if self.pending {
            self.note = "Waiting for the last request; nothing sent".into();
            return None;
        }
        if !self.addressed() {
            return self.request(None);
        }
        if self.state.as_ref().is_some_and(|state| !state.is_open()) {
            self.note = "Question already settled; no reply sent".into();
            return None;
        }
        if !self.listed && self.decision.is_none() {
            self.note = "Question left the list; Ctrl+O checks its state".into();
            return None;
        }
        let decision = if let Some(previous) = &self.decision {
            if matches!(
                (code, previous),
                (KeyCode::Char('s'), Decision::Answer(_)) | (KeyCode::Char('r'), Decision::Cancel)
            ) {
                previous.clone()
            } else {
                self.note =
                    "Original decision unconfirmed; Ctrl+O checks it before changing the answer"
                        .into();
                return None;
            }
        } else if code == KeyCode::Char('r') {
            Decision::Cancel
        } else {
            self.answer_decision()?
        };
        self.decision = Some(decision.clone());
        self.request(Some(decision))
    }

    fn answer_decision(&mut self) -> Option<Decision> {
        if self.custom_edit {
            self.note = "Enter chooses custom text; Ctrl+E returns to options".into();
            return None;
        }
        self.save();
        let (visible, values) = match conditions::project(&self.row, &self.values) {
            Ok(projected) => projected,
            Err(error) => {
                self.note = error.to_string();
                return None;
            }
        };
        for field in visible
            .iter()
            .filter_map(|index| self.row.fields.get(*index))
        {
            if field.kind == "number" || field.kind == "integer" {
                if let Some(text) = self.inputs.get(&field.key).filter(|text| !text.is_empty()) {
                    if let Err(error) = fields::parse_number(text) {
                        self.note = format!(
                            "{error}: {}",
                            crate::transcript::markdown::literal(&field.key)
                        );
                        return None;
                    }
                }
            }
        }
        if let Err(error) = validate(&self.row, &values) {
            self.note = error.to_string();
            return None;
        }
        Some(Decision::Answer(values))
    }

    /// Open the custom answer, or go back to the options keeping its text.
    pub(super) fn edit_custom(&mut self, open: bool) {
        self.save();
        self.custom_edit = open;
        self.restore();
        self.reveal();
        self.note = match (super::is_ask(&self.row), open) {
            (true, _) => "",
            (false, true) => "Type custom text; Enter chooses it explicitly",
            (false, false) => "Custom draft kept; choose an option or Ctrl+E edits it",
        }
        .into();
    }

    pub(super) fn edit_field(&mut self, key: KeyEvent, control: bool) {
        let Some(field) = self.row.fields.get(self.field) else {
            return;
        };
        if control
            && key.code == KeyCode::Char('e')
            && fields::custom(field)
            && matches!(
                fields::input(field),
                Ok(fields::Input::Choice | fields::Input::Multi)
            )
        {
            self.edit_custom(!self.custom_edit);
            return;
        }
        if self.custom_edit && key.code == KeyCode::Enter && key.modifiers.is_empty() {
            self.commit_custom();
            return;
        }
        if self.custom_edit {
            let previous = self.editor.clone();
            self.editor.input(key);
            if self.editor.lines().join("\n").len() > MAX_FIELD {
                self.editor = previous;
                self.note = "Custom text exceeds 16 KiB; edit refused".into();
            }
            self.save();
            return;
        }
        if let Err(error) = fields::input(field) {
            self.note = error.to_string();
        } else if matches!(
            fields::input(field),
            Ok(fields::Input::Choice | fields::Input::Multi)
        ) {
            self.choice_key(key);
        } else if field.kind == "boolean" {
            if key.code == KeyCode::Char(' ') && !control {
                let value = !matches!(self.values.get(&field.key), Some(FormValue::Flag(true)));
                self.values
                    .insert(field.key.clone(), FormValue::Flag(value));
            } else if matches!(key.code, KeyCode::Delete | KeyCode::Backspace) {
                self.values.remove(&field.key);
            } else {
                self.note = "Boolean field: Space chooses true or false".into();
            }
        } else if matches!(
            fields::input(field),
            Ok(fields::Input::Text | fields::Input::Number)
        ) {
            // Clone before edits so paste, undo and newline paths share a hard byte bound.
            let previous = self.editor.clone();
            if matches!(key.code, KeyCode::Delete | KeyCode::Backspace)
                && self.editor.lines().iter().all(String::is_empty)
            {
                self.values.remove(&field.key);
            }
            self.editor.input(key);
            if self.editor.lines().join("\n").len() > MAX_FIELD {
                self.editor = previous;
                self.note = "Field exceeds 16 KiB; edit refused".into();
            }
            self.save();
        } else {
            self.note = "Unsupported field type; question remains unresolved".into();
        }
    }
    pub fn paste(&mut self, text: &str) {
        // A paste onto the question card can only be the written answer.
        let written = super::is_ask(&self.row)
            && self.row.fields.get(self.field).is_some_and(|field| {
                fields::custom(field)
                    && matches!(
                        fields::input(field),
                        Ok(fields::Input::Choice | fields::Input::Multi)
                    )
            });
        if written && !self.custom_edit && self.editable() {
            self.edit_custom(true);
        }
        if !self.editable()
            || !self.row.fields.get(self.field).is_some_and(|field| {
                self.custom_edit
                    || matches!(
                        fields::input(field),
                        Ok(fields::Input::Text | fields::Input::Number)
                    )
            })
        {
            self.note = "Paste needs an editable text or numeric field; draft kept".into();
            return;
        }
        if text
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
            || self
                .editor
                .lines()
                .join("\n")
                .len()
                .saturating_add(text.len())
                > MAX_FIELD
        {
            self.note = "Paste is not bounded text (16 KiB); nothing inserted".into();
            return;
        }
        self.editor.insert_str(text);
        self.save();
    }

    fn choice_key(&mut self, key: KeyEvent) {
        let Some(field) = self.row.fields.get(self.field) else {
            return;
        };
        // The last row writes a custom answer, where the field takes one.
        let rows = self.choice_values(field).len() + usize::from(fields::custom(field));
        if rows == 0 || !key.modifiers.is_empty() && key.modifiers != KeyModifiers::SHIFT {
            return;
        }
        let cursor = self.choices.entry(field.key.clone()).or_default();
        match key.code {
            KeyCode::Up => *cursor = (*cursor + rows - 1) % rows,
            KeyCode::Down => *cursor = (*cursor + 1) % rows,
            KeyCode::Home => *cursor = 0,
            KeyCode::End => *cursor = rows - 1,
            KeyCode::Delete | KeyCode::Backspace => {
                *cursor = 0;
                self.values.remove(&field.key);
            }
            KeyCode::Char(' ') | KeyCode::Enter => {
                let row = *cursor;
                // Enter confirms: it never takes back one of several answers.
                let kept = key.code == KeyCode::Enter
                    && matches!(
                        (self.values.get(&field.key), self.choice_values(field).get(row)),
                        (Some(FormValue::Texts(items)), Some(value)) if items.contains(value)
                    );
                if !kept {
                    self.choose(row);
                }
                return;
            }
            _ if super::is_ask(&self.row) => {}
            _ => {
                self.note = "Choose an offered option with ↑/↓ and Space; Ctrl+S answers".into();
            }
        }
        self.reveal();
    }

    /// Choose the option at `row`: the one answer, or one of several, where
    /// choosing it again takes it back. The row after them writes an answer.
    pub(super) fn choose(&mut self, row: usize) {
        let Some(field) = self.row.fields.get(self.field) else {
            return;
        };
        let key = field.key.clone();
        let Some(value) = self.choice_values(field).get(row).cloned() else {
            if fields::custom(field) {
                self.edit_custom(true);
            }
            return;
        };
        let answer = if field.kind == "multiselect" {
            let mut items = match self.values.get(&key) {
                Some(FormValue::Texts(items)) => items.clone(),
                _ => Vec::new(),
            };
            if items.contains(&value) {
                items.retain(|item| *item != value);
            } else {
                items.push(value);
            }
            if items.len() > fields::MAX_OPTIONS
                || items.iter().map(String::len).sum::<usize>() > MAX_ANSWER
            {
                self.note = "Selections exceed 64 KiB; draft kept".into();
                return;
            }
            FormValue::Texts(items)
        } else {
            FormValue::Text(value)
        };
        self.values.insert(key.clone(), answer);
        let last = self.choice_values(field).len().saturating_sub(1);
        self.choices.insert(key, row.min(last));
        self.reveal();
    }

    pub(super) fn commit_custom(&mut self) {
        let Some(field) = self.row.fields.get(self.field) else {
            return;
        };
        let text = self.editor.lines().join("\n");
        let value = if field.kind == "multiselect" {
            let mut items = match self.values.get(&field.key) {
                Some(FormValue::Texts(items)) => items.clone(),
                _ => Vec::new(),
            };
            if !items.contains(&text) {
                items.push(text.clone());
            }
            FormValue::Texts(items)
        } else {
            FormValue::Text(text.clone())
        };
        if matches!(&value, FormValue::Texts(items) if items.len() > fields::MAX_OPTIONS) {
            self.note = "Too many custom selections; draft kept".into();
            return;
        }
        if super::is_ask(&self.row) {
            // The editor stays open on an answer the question refuses.
            if let Err(error) = fields::validate_value(field, &value) {
                self.note = error.to_string();
                return;
            }
        }
        if value.to_json().to_string().len() > MAX_ANSWER {
            self.note = "Custom selections exceed 64 KiB; draft kept".into();
            return;
        }
        self.inputs
            .insert(field.key.clone(), self.editor.lines().join("\n"));
        self.values.insert(field.key.clone(), value);
        self.custom_edit = false;
        let cursor = self
            .choice_values(field)
            .iter()
            .position(|entry| entry == &text)
            .unwrap_or(0);
        self.choices.insert(field.key.clone(), cursor);
        self.note = if super::is_ask(&self.row) {
            if field.kind == "multiselect" {
                // The kept answer has its own row; the next one starts blank.
                self.inputs.remove(&field.key);
            }
            ""
        } else {
            "Custom value chosen; Ctrl+S answers, Ctrl+E edits custom text"
        }
        .into();
        self.reveal();
    }

    pub(super) fn choice_values(&self, field: &FormField) -> Vec<String> {
        choices::values(field, self.values.get(&field.key))
    }
}
