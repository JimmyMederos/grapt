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
