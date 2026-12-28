//! Correction of a misspelled tool or parameter name that has one possible
//! meaning. A name with several is left for the refusal that suggests them.

use std::collections::HashSet;

use grapt_runtime::BoundedToolInput;
use serde_json::Value;

use super::aliases::{ALIASES, TOOL_NAME_ALIASES};
use super::spelling::{fold, intended};
use super::{declared_for_lens, unique_value, Fields, ToolSchemas, MAX_EXAMINED};
use crate::tool_lens::LensVocabulary;

/// Builtins an alias only suggests: they take differently shaped arguments,
/// or read the same ones differently, so the call would not do what it meant.
const SUGGEST_ONLY: &[&str] = &[
    "apply_patch",
    "grep",
    "patch",
    "spawn_agent",
    "subagent",
    "update_plan",
];

impl ToolSchemas {
    /// The tool that `tool`, which is not one of this surface's, can only have
    /// meant, as its canonical or published name. The name alone decides, so
    /// the durable record and the dispatcher read the same tool from it. The
    /// caller checks that it is permitted: a near match that is not permitted
    /// must not hide behind one that is.
    pub fn intended_tool<'a>(
        &'a self,
        tool: &str,
        vocabulary: &'a LensVocabulary,
        published: &[&'a str],
    ) -> Option<&'a str> {
        if vocabulary.offers_wire(tool) || published.contains(&tool) {
            return None;
        }
        let offered: Vec<&str> = self
            .builtin_names
            .iter()
            .map(String::as_str)
            .filter(|name| vocabulary.is_empty() || vocabulary.offers_canonical(name))
            .collect();
        let wanted = tool.to_ascii_lowercase();
        let spellings = offered
            .iter()
            .flat_map(|name| [(*name, *name), (vocabulary.name_for(name), *name)])
            .chain(published.iter().map(|name| (*name, *name)));
        let alias = TOOL_NAME_ALIASES.iter().find(|(name, _)| *name == wanted);
        // A builtin this surface leaves out was named on purpose.
        let left_out = !offered.contains(&wanted.as_str()) && self.builtin_names.contains(&wanted);
        if alias.is_none() && !left_out {
            return intended(tool, spellings);
        }
        let folded = fold(tool);
        intended(tool, spellings.filter(|(name, _)| fold(name) == folded)).or_else(|| {
            let (_, meanings) = alias?;
            meanings
                .iter()
                .filter(|name| !SUGGEST_ONLY.contains(name))
                .find_map(|name| offered.iter().copied().find(|offered| offered == name))
        })
    }

    /// `input`, as the model sent it, with every misspelled parameter renamed
    /// to the one the lens advertises, and those names. `None` unless each
    /// unknown parameter has exactly one meaning, so a call that would still
    /// be refused is refused as it was sent.
    pub fn correct_parameters<'a>(
        &'a self,
        tool: &str,
        input: &BoundedToolInput,
        vocabulary: &'a LensVocabulary,
    ) -> Option<(BoundedToolInput, Vec<&'a str>)> {
        let fields = self.builtin(tool)?;
        let Some(Value::Object(mut object)) = unique_value(input.as_bytes()) else {
            return None;
        };
        let declared = declared_for_lens(fields, tool, vocabulary);
        let mut taken: HashSet<&str> = HashSet::new();
        let mut unknown = Vec::new();
        for key in object.keys() {
            let known = vocabulary
                .canonical_param_for(tool, key)
                .or_else(|| declared.iter().copied().find(|name| name == key));
            match known.or_else(|| aliased(tool, key, fields)) {
                Some(name) => {
                    taken.insert(name);
                }
                None => unknown.push(key.clone()),
            }
        }
        if unknown.is_empty() || unknown.len() > MAX_EXAMINED {
            return None;
        }
        let missing = |name: &str| fields.required.iter().any(|required| required == name);
        let mut names = Vec::new();
        for key in unknown {
            // Only what the model was shown: a hidden name may count its value
            // differently.
            let spellings = declared
                .iter()
                .map(|name| (vocabulary.wire_param_for(tool, name), *name));
            // Another product's spelling is a weaker sign, so a slip for one
            // counts only toward a parameter the call cannot do without.
            let aliases = ALIASES
                .iter()
                .filter(|rule| rule.applies_to(tool) && missing(rule.declared))
                .filter_map(|rule| {
                    let name = declared.iter().find(|name| **name == rule.declared)?;
                    Some((rule.alias, *name))
                });
            let name = intended(&key, spellings.chain(aliases))?;
            if !taken.insert(name) {
                return None;
            }
            let value = object.remove(&key)?;
            let advertised = vocabulary.wire_param_for(tool, name);
            object.insert(advertised.to_owned(), value);
            names.push(advertised);
        }
        let bytes = serde_json::to_vec(&Value::Object(object)).ok()?;
        Some((BoundedToolInput::new(bytes).ok()?, names))
    }
}

/// The declared parameter an alias stands for.
fn aliased(tool: &str, key: &str, fields: &Fields) -> Option<&'static str> {
    ALIASES
        .iter()
        .find(|rule| {
            rule.applies_to(tool) && rule.alias == key && fields.kinds.contains_key(rule.declared)
        })
        .map(|rule| rule.declared)
}
