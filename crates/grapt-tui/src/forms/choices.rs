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
