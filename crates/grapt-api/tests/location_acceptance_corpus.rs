//! The R4H-L acceptance corpus is bound to the code that actually proves it.
//!
//! `fixtures/rust-reconstruction/r4-host-auth-foundation/` states four listener
//! laws language-neutrally. Prose alone releases nothing, so this owner proves
//! the corpus is a CLOSED typed document whose every scenario is owned by a real
//! test in a real compiled target, and whose action log states outcomes that
//! agree with the scenario claims.
//!
//! ## What R1 held this lane for, and what changed
//!
//! The first version of this owner was not fail-closed. It required only
//! nonempty strings for `contract` and friends, never pinning the admitted
//! contract or `schema_version`; it discarded the parsed `test_target`; it
//! reduced ownership to the substring `fn NAME(` in an arbitrary file; and it
//! read nothing of an action record beyond ordinal, scenario, actor and kind.
//! A review found three corruptions that passed against it: a fabricated
//! contract value, an owner pointing at an ordinary helper in an unrelated file,
//! and a fixed-bind scenario whose terminal bind expected `acquired: false`
//! while its claim required success.
//!
//! Each of those is now a refusal, and each has its own resurrection row in
//! `mutations/location/manifest.json` (QL10-QL15) so the refusal is shown to fail rather
//! than asserted.
//!
//! ## How the binding is structural
//!
//! `tests/location_support/mod.rs` is compiled into both this target and
//! `location_listener_contract`. This file checks the manifest against that inventory;
//! `location_listener_contract` proves the inventory's owners are real functions in
//! itself with a `[fn(); N]` array, so renaming one breaks compilation. The
//! target source is embedded here with `include_str!`, so it cannot vanish, and
//! owners are recognised by walking test attributes rather than by substring.
//!
//! Every guard fails closed: missing, unreadable, malformed, unknown-key,
//! duplicate, uncovered and contradictory are all failures, never a skip. That
//! matters more than usual here, because this corpus is not validated by the
//! The oracle's manifest gate — this is the only executable thing between it and
//! rot.
//!
//! The validators are pure functions over text. The negative tests drive them
//! with crafted inputs and never write a file, because writing into the
//! repository mid-battery would void the run measuring it.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::Value;

#[path = "location_support/mod.rs"]
mod support;

/// The declared target's source, embedded at compile time. If the file is
/// deleted or renamed, this target stops compiling.
const TARGET_SOURCE: &str = include_str!("location_listener_contract.rs");

#[path = "location_acceptance_corpus/authoritative_and_basic_negatives.rs"]
mod authoritative_and_basic_negatives;
#[path = "location_acceptance_corpus/fixtures_and_controls.rs"]
mod fixtures_and_controls;
#[path = "location_acceptance_corpus/manifest_owner_actions.rs"]
mod manifest_owner_actions;
#[path = "location_acceptance_corpus/placeholder_identity_and_hostile_negatives.rs"]
mod placeholder_identity_and_hostile_negatives;
#[path = "location_acceptance_corpus/typed_nested_semantics.rs"]
mod typed_nested_semantics;

fn require_str(object: &Value, key: &str, context: &str) -> Result<String, String> {
    match object.get(key) {
        Some(Value::String(value)) if !value.is_empty() => Ok(value.clone()),
        Some(Value::String(_)) => Err(format!("{context}: `{key}` is empty")),
        Some(_) => Err(format!("{context}: `{key}` is not a string")),
        None => Err(format!("{context}: `{key}` is missing")),
    }
}

/// Refuses keys outside the allowed set and keys in the forbidden set.
fn require_closed_keys(
    object: &Value,
    allowed: &[&str],
    forbidden: &[&str],
    context: &str,
) -> Result<(), String> {
    let Some(map) = object.as_object() else {
        return Err(format!("{context}: not a JSON object"));
    };
    for key in map.keys() {
        if forbidden.contains(&key.as_str()) {
            return Err(format!(
                "{context}: `{key}` is forbidden here and must not be declared"
            ));
        }
        if !allowed.contains(&key.as_str()) {
            return Err(format!(
                "{context}: `{key}` is not part of the declared contract; allowed keys are {allowed:?}"
            ));
        }
    }
    for key in allowed {
        if !map.contains_key(*key) {
            return Err(format!("{context}: `{key}` is missing"));
        }
    }
    Ok(())
}
