//! Form drafts for session requests.
//! Copyright 2025 OpenAI. Apache-2.0; see licenses/openai-codex/
//! Modified by Grapt: canonical session forms, explicit settlement and bounded drafts.
mod ask;
mod card;
mod choice_draw;
mod choices {
    //! Selection controls for elicitation forms.
    //! Copyright 2025 OpenAI. Apache-2.0; see licenses/openai-codex/
    //! Modified by Grapt: bounded multi-selection, explicit commit and canonical values.
    use crate::forms::fields;
    use grapt_client::wire::{FormField, FormValue};

    pub(super) fn values(field: &FormField, selected: Option<&FormValue>) -> Vec<String> {
        let mut entries: Vec<_> = fields::options(field)
            .iter()
            .filter_map(|option| option["value"].as_str().map(str::to_owned))
            .collect();
        if fields::custom(field) {
            let selected = match selected {
                Some(FormValue::Text(text)) => vec![text.clone()],
                Some(FormValue::Texts(items)) => items.clone(),
                _ => Vec::new(),
            };
            for text in selected.into_iter().take(fields::MAX_OPTIONS) {
                if !entries.contains(&text) {
                    entries.push(text);
                }
            }
        }
        entries
    }
}
mod conditions;
mod defaults {
    //! Default selection for elicitation forms.
    //! Copyright 2025 OpenAI. Apache-2.0; see licenses/openai-codex/
    //! Modified by Grapt: seed bounded typed drafts once; never submit or reseed on polling.
    use grapt_client::wire::FormRow;

    pub(super) fn only_defaults_changed(old: &FormRow, new: &FormRow) -> bool {
        old.id == new.id
            && old.owner == new.owner
            && old.title == new.title
            && old.metadata == new.metadata
            && old.fields.len() == new.fields.len()
            && old.fields.iter().zip(&new.fields).all(|(old, new)| {
                old.key == new.key
                    && old.kind == new.kind
                    && old.title == new.title
                    && old.required == new.required
                    && old
                        .attributes
                        .iter()
                        .filter(|(key, _)| key.as_str() != "default")
                        .eq(new
                            .attributes
                            .iter()
                            .filter(|(key, _)| key.as_str() != "default"))
            })
    }
}
mod draft;
mod draw;
pub mod editor;
mod fields;
#[cfg(test)]
mod observe;
mod queue;
mod target;
use draft::Draft;
use grapt_client::wire::{FormRow, FormState, FormValue, SessionWireId};
pub(crate) use queue::unattended;
use std::collections::BTreeMap;
pub use target::Target;

pub const MAX_FORMS: usize = 16;
const MAX_FIELDS: usize = 32;
const MAX_FIELD: usize = 16_384;
const MAX_ANSWER: usize = 65_536;

/// Why a question, a field or an answer is outside what R can present or send.
#[derive(Debug, thiserror::Error)]
pub enum FormError {
    #[error("Too many fields for R; question remains unresolved")]
    TooManyFields,
    #[error("Unsupported field conditions")]
    UnsupportedConditions,
    #[error("Unsupported condition key")]
    UnsupportedConditionKey,
    #[error("Condition must name an earlier field; question unresolved")]
    ConditionNotEarlier,
    #[error("Unsupported condition value")]
    UnsupportedConditionValue,
    #[error("Unsupported condition operator")]
    UnsupportedConditionOperator,
    #[error("Unsupported field condition")]
    UnsupportedCondition,
    #[error("Unsupported field type")]
    UnsupportedFieldType,
    #[error("Unsupported field semantics: {0}")]
    UnsupportedSemantics(String),
    #[error("Unsupported choice field: no bounded options")]
    NoBoundedOptions,
    #[error("Unsupported or oversized default")]
    UnsupportedDefault,
    #[error("Number exceeds 128 bytes")]
    NumberTooLong,
    #[error("Enter a finite JSON number")]
    NotANumber(#[source] serde_json::Error),
    #[error("Integer exceeds the supported exact range")]
    IntegerOutOfRange,
    #[error("Number underflows the supported range")]
    NumberUnderflow,
    /// A value refused for one field, named by its displayable key.
    #[error("{note}: {}", crate::transcript::markdown::literal(.key))]
    Field { note: &'static str, key: String },
    #[error("Answer contains inactive or unknown fields")]
    InactiveFields,
    #[error("Unsupported field: {}; answer not sent", crate::transcript::markdown::literal(.0))]
    UnsupportedField(String),
    #[error("Answer exceeds its 64 KiB bound")]
    AnswerTooLarge,
    #[error("Answer exceeds its fields or 64 KiB bound")]
    AnswerOutsideFields,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Answer(BTreeMap<String, FormValue>),
    Cancel,
}
#[derive(Clone, Debug)]
pub struct Request {
    pub target: Target,
    pub form: FormRow,
    /// None is a read-only state check, including after an uncertain write.
    pub decision: Option<Decision>,
}
#[derive(Clone, Debug)]
pub struct Reply {
    pub target: Target,
    pub form: grapt_client::wire::FormWireId,
    pub state: Option<FormState>,
    /// A matching canonical FormInvalidAnswerError proves this decision was refused.
    pub validation_refused: bool,
    pub note: String,
}

#[derive(Default)]
pub struct Board {
    session: Option<SessionWireId>,
    location: Option<grapt_client::wire::FormLocation>,
    drafts: Vec<Draft>,
    selected: usize,
    pub focused: bool,
    omitted: usize,
    /// What the last frame of the question card painted that takes a click.
    /// Any change empties it, so a click never lands on a row that has moved.
    hits: Vec<(ratatui::layout::Rect, card::Press)>,
    /// Where the last frame painted the row of waiting questions, if it did.
    row: ratatui::layout::Rect,
    /// A decision a click made, until the loop sends it.
    clicked: Option<Request>,
}
impl std::fmt::Debug for Board {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Board")
            .field("drafts", &self.drafts.len())
            .field("selected", &self.selected)
            .field("focused", &self.focused)
            .finish_non_exhaustive()
    }
}

impl Board {
    pub fn input_band(&self) -> bool {
        self.focused
            && self
                .drafts
                .get(self.selected)
                .is_some_and(|d| is_ask(&d.row) && d.listed)
    }

    pub fn count(&self) -> usize {
        self.drafts.len() + self.omitted
    }
    pub fn update(
        &mut self,
        session: Option<SessionWireId>,
        location: Option<grapt_client::wire::FormLocation>,
        rows: Vec<FormRow>,
    ) -> bool {
        let selected = self
            .drafts
            .get(self.selected)
            .map(|draft| (draft.row.id.clone(), draft.target.clone()));
        let context_changed = self.session != session || self.location != location;
        self.drafts.retain(|draft| {
            draft
                .target
                .as_ref()
                .map(|target| target.active(session.as_ref(), location.as_ref()))
                .unwrap_or(!context_changed)
        });
        self.session = session;
        self.location = location;
        let old_rows: Vec<_> = self
            .drafts
            .iter()
            .map(|draft| (&draft.row, draft.listed))
            .collect();
        if !context_changed
            && self.omitted == rows.len().saturating_sub(MAX_FORMS)
            && old_rows.len() == rows.len().min(MAX_FORMS)
            && old_rows
                .iter()
                .zip(&rows)
                .all(|((old, listed), new)| *listed && *old == new)
        {
            return false;
        }
        self.unpainted();
        let unattended_shown = self.input_band() && !self.holds_turn();
        self.reconcile_drafts(&rows, selected.as_ref());
        // Existing answer drafts own their bounded slots. Newly discovered
        // questions never evict an edited or unconfirmed question off-screen.
        let mut discovered = None;
        for row in &rows {
            if self.drafts.len() == MAX_FORMS {
                break;
            }
            if !self.drafts.iter().any(|draft| draft.row.id == row.id) {
                // One the assistant does not wait for never takes the keys.
                if !unattended(row) {
                    discovered.get_or_insert_with(|| row.id.clone());
                }
                self.drafts.push(Draft::new(
                    Target::for_row(row, self.session.as_ref(), self.location.as_ref()),
                    row.clone(),
                ));
            }
        }
        self.omitted = rows
            .iter()
            .filter(|row| !self.drafts.iter().any(|draft| draft.row.id == row.id))
            .count();
        let kept = selected.and_then(|(id, target)| {
            self.drafts
                .iter()
                .position(|draft| draft.row.id == id && draft.target == target)
        });
        self.selected = kept.unwrap_or(0);
        let shown = self.drafts.get(self.selected);
        if self.focused
            && kept.is_none()
            && (unattended_shown || shown.is_some_and(|draft| unattended(&draft.row)))
        {
            self.release();
        }
        if self
            .drafts
            .get(self.selected)
            .is_some_and(|draft| is_ask(&draft.row) && !draft.listed)
        {
            self.focused = false;
        }
        if let Some(id) = discovered.filter(|_| !self.focused) {
            self.selected = self
                .drafts
                .iter()
                .position(|draft| draft.row.id == id)
                .unwrap_or(0);
            self.focused = true;
        }
        if self.drafts.is_empty() {
            self.focused = false;
        }
        true
    }
    fn reconcile_drafts(
        &mut self,
        rows: &[FormRow],
        selected: Option<&(grapt_client::wire::FormWireId, Option<Target>)>,
    ) {
        let previous = std::mem::take(&mut self.drafts);
        for mut draft in previous {
            let current = rows.iter().find(|row| row.id == draft.row.id);
            let unresolved = draft.pending || draft.decision.is_some();
            match current {
                Some(row) if row == &draft.row => draft.listed = true,
                Some(row) if defaults::only_defaults_changed(&draft.row, row) => {
                    draft.row = row.clone();
                    draft.listed = true;
                }
                Some(_) if unresolved => {
                    draft.listed = false;
                    draft.note =
                        "Question fields changed; original decision kept. Ctrl+O checks state"
                            .into();
                }
                Some(row) => {
                    draft = Draft::new(
                        Target::for_row(row, self.session.as_ref(), self.location.as_ref()),
                        row.clone(),
                    );
                    draft.note = "Question fields changed; review them before answering".into();
                }
                None => {
                    if is_ask(&draft.row) && !unresolved {
                        continue;
                    }
                    let selected_here = selected
                        .is_some_and(|(id, target)| *id == draft.row.id && *target == draft.target);
                    let open = draft.state.as_ref().is_none_or(FormState::is_open);
                    if !(open && (unresolved || !draft.values.is_empty() || selected_here)
                        || selected_here && self.focused && rows.is_empty())
                    {
                        continue;
                    }
                    draft.listed = false;
                    if open {
                        draft.note =
                            "No longer outstanding; Ctrl+O checks its state. Draft kept".into();
                    }
                }
            }
            self.drafts.push(draft);
        }
    }

    pub fn key(&mut self, key: crossterm::event::KeyEvent) -> Option<Request> {
        use crossterm::event::{KeyCode, KeyModifiers};
        self.hits.clear();
        if key.code == KeyCode::Esc {
            if self.input_band() {
                let draft = self.drafts.get_mut(self.selected)?;
                if draft.custom_edit && draft.editable() {
                    draft.edit_custom(false);
                    return None;
                }
                if !self.holds_turn() {
                    self.later();
                    return None;
                }
                return self
                    .drafts
                    .get_mut(self.selected)?
                    .key(crossterm::event::KeyEvent::new(
                        KeyCode::Char('r'),
                        KeyModifiers::CONTROL,
                    ));
            }
            self.focused = false;
            return None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('n' | 'p'))
        {
            let count = self.drafts.len();
            if count > 0 {
                self.selected = if key.code == KeyCode::Char('n') {
                    (self.selected + 1) % count
                } else {
                    (self.selected + count - 1) % count
                };
            }
            return None;
        }
        self.drafts.get_mut(self.selected)?.key(key)
    }
    /// Forget where the card was painted: until it is painted again, no
    /// click can mean any part of it.
    pub fn unpainted(&mut self) {
        self.hits.clear();
        self.row = ratatui::layout::Rect::default();
    }

    /// Press what the question card painted at `point`.
    pub fn click(&mut self, point: ratatui::layout::Position) {
        let hit = self.hits.iter().find(|(area, _)| area.contains(point));
        let Some(press) = hit.map(|(_, press)| *press) else {
            return;
        };
        self.hits.clear();
        if press == card::Press::Later {
            return self.later();
        }
        if let Some(draft) = self.drafts.get_mut(self.selected) {
            self.clicked = draft.press(press);
        }
    }

    /// The decision the last click made, once.
    pub fn take_clicked(&mut self) -> Option<Request> {
        self.clicked.take()
    }

    /// Scroll the question card by `rows`, down when positive.
    pub fn wheel(&mut self, rows: isize) {
        self.hits.clear();
        if let Some(draft) = self.drafts.get_mut(self.selected) {
            draft.follow = false;
            draft.scroll = draft.scroll.saturating_add_signed(rows);
        }
    }

    pub fn paste(&mut self, text: &str) {
        self.hits.clear();
        if let Some(draft) = self.drafts.get_mut(self.selected) {
            draft.paste(text);
        }
    }
    pub fn send_failed(&mut self, note: String) {
        if let Some(draft) = self.drafts.get_mut(self.selected) {
            draft.pending = false;
            draft.note = note;
        }
    }
    pub fn reply(&mut self, reply: Reply) -> bool {
        if !reply
            .target
            .active(self.session.as_ref(), self.location.as_ref())
        {
            return false;
        }
        self.unpainted();
        let selected = self
            .drafts
            .get(self.selected)
            .is_some_and(|draft| draft.row.id == reply.form);
        let Some(draft) = self.drafts.iter_mut().find(|draft| {
            draft.row.id == reply.form && draft.target.as_ref() == Some(&reply.target)
        }) else {
            return false;
        };
        draft.pending = false;
        draft.note = reply.note;
        if reply.state.is_some() {
            draft.state = reply.state;
        }
        if reply.validation_refused || draft.state.as_ref().is_some_and(|state| !state.is_open()) {
            draft.decision = None;
            if selected && is_ask(&draft.row) && draft.state.as_ref().is_some_and(|s| !s.is_open())
            {
                self.release();
            }
        }
        true
    }
}

fn is_ask(row: &FormRow) -> bool {
    row.metadata.get("kind").and_then(serde_json::Value::as_str) == Some("request_user_input")
}

pub(crate) fn supported(field: &grapt_client::wire::FormField) -> bool {
    fields::input(field).is_ok()
}

pub fn validate(row: &FormRow, values: &BTreeMap<String, FormValue>) -> Result<(), FormError> {
    if row.fields.len() > MAX_FIELDS {
        return Err(FormError::TooManyFields);
    }
    let (visible, active) = conditions::project(row, values)?;
    if active.len() != values.len() {
        return Err(FormError::InactiveFields);
    }
    let mut keys = std::collections::BTreeSet::new();
    let mut bytes = 13usize; // Include the JSON object wrapper and entry separators.
    for (index, field) in row.fields.iter().enumerate() {
        if !keys.insert(&field.key) || !supported(field) {
            return Err(FormError::UnsupportedField(field.key.clone()));
        }
        if !visible.contains(&index) {
            continue;
        }
        match values.get(&field.key) {
            Some(value) => {
                fields::validate_value(field, value)?;
                bytes += serde_json::Value::String(field.key.clone())
                    .to_string()
                    .len()
                    + value.to_json().to_string().len()
                    + 2;
                if bytes > MAX_ANSWER {
                    return Err(FormError::AnswerTooLarge);
                }
            }
            None if !field.required => {}
            None => {
                return Err(FormError::Field {
                    note: "Still needed",
                    key: field.key.clone(),
                })
            }
        }
    }
    if values.keys().any(|key| !keys.contains(key)) || bytes > MAX_ANSWER {
        return Err(FormError::AnswerOutsideFields);
    }
    Ok(())
}

#[cfg(test)]
mod inputs_tests;
#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
mod location_tests;

#[cfg(test)]
mod defaults_tests;

#[cfg(test)]
pub(crate) mod constraints_tests;
