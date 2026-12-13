//! Shrink-only ledgers: `{"comment": .., "entries": {owner: {key: count}}}`.
//!
//! The working tree must match its ledger exactly, so debt that is paid
//! down is recorded in the same change. `scripts/build/ratchet_monotonic.py`
//! refuses any ledger entry that is new or larger than on the base commit.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde_json::{Map, Value};

pub(crate) type Counts = BTreeMap<String, usize>;
pub(crate) type Inventory = BTreeMap<String, Counts>;

pub(crate) fn read(root: &Path, relpath: &str) -> Result<Inventory, String> {
    let text = fs::read_to_string(root.join(relpath))
        .map_err(|error| format!("cannot read ledger {relpath}: {error}"))?;
    parse(relpath, &text)
}

pub(crate) fn parse(relpath: &str, text: &str) -> Result<Inventory, String> {
    let document: Value =
        serde_json::from_str(text).map_err(|error| format!("{relpath}: {error}"))?;
    let entries = document
        .get("entries")
        .and_then(Value::as_object)
        .ok_or_else(|| format!("{relpath}: entries must be an object"))?;
    let mut out = Inventory::new();
    for (owner, raw) in entries {
        let keys = raw
            .as_object()
            .filter(|keys| !keys.is_empty())
            .ok_or_else(|| format!("{relpath}: {owner} must map keys to counts"))?;
        let mut counts = Counts::new();
        for (key, count) in keys {
            let count = count
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| *n > 0)
                .ok_or_else(|| format!("{relpath}: {owner} {key} needs a positive count"))?;
            counts.insert(key.clone(), count);
        }
        out.insert(owner.clone(), counts);
    }
    Ok(out)
}

/// A top-level string field of a ledger, if it has one.
pub(crate) fn field(root: &Path, relpath: &str, name: &str) -> Result<Option<String>, String> {
    let text = fs::read_to_string(root.join(relpath))
        .map_err(|error| format!("cannot read ledger {relpath}: {error}"))?;
    let document: Value =
        serde_json::from_str(&text).map_err(|error| format!("{relpath}: {error}"))?;
    Ok(document
        .get(name)
        .and_then(Value::as_str)
        .map(str::to_owned))
}

pub(crate) fn render(comment: &str, inventory: &Inventory) -> Result<String, String> {
    render_with(comment, &[], inventory)
}

/// A ledger with extra top-level string fields after its comment.
pub(crate) fn render_with(
    comment: &str,
    fields: &[(&str, &str)],
    inventory: &Inventory,
) -> Result<String, String> {
    let mut entries = Map::new();
    for (owner, counts) in inventory {
        let keys = counts
            .iter()
            .map(|(key, count)| (key.clone(), Value::from(*count)))
            .collect();
        entries.insert(owner.clone(), Value::Object(keys));
    }
    let mut document = Map::new();
    document.insert("comment".to_owned(), Value::from(comment));
    for (name, value) in fields {
        document.insert((*name).to_owned(), Value::from(*value));
    }
    document.insert("entries".to_owned(), Value::Object(entries));
    serde_json::to_string_pretty(&Value::Object(document))
        .map(|text| text + "\n")
        .map_err(|error| error.to_string())
}

/// Exact comparison: new or grown debt is refused, and paid-down debt must
/// be lowered in the ledger in the same change.
/// `remedy` tells the author what to do about new or grown debt.
pub(crate) fn compare(
    relpath: &str,
    law: &str,
    remedy: &str,
    found: &Inventory,
    ledger: &Inventory,
) -> Vec<String> {
    let mut failures = Vec::new();
    for (owner, counts) in found {
        let recorded = ledger.get(owner);
        for (key, count) in counts {
            match recorded.and_then(|r| r.get(key)) {
                None => failures.push(format!("{owner}: new {law}: {key} (x{count}); {remedy}")),
                Some(was) if count > was => {
                    failures.push(format!(
                        "{owner}: {law} {key} grew from {was} to {count}; {remedy}"
                    ));
                }
                Some(was) if count < was => failures.push(format!(
                    "{owner}: {law} {key} shrank from {was} to {count}; lower it in {relpath}"
                )),
                Some(_) => {}
            }
        }
    }
    for (owner, counts) in ledger {
        for key in counts.keys() {
            if !found.get(owner).is_some_and(|f| f.contains_key(key)) {
                failures.push(format!(
                    "{owner}: {law} {key} is gone; remove it from {relpath}"
                ));
            }
        }
    }
    failures
}
