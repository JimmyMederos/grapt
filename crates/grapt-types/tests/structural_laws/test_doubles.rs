//! LAW-06: no new test doubles or fixtures compiled into production `src/`.
//!
//! A double in production code ships, and a test that only meets the double
//! proves nothing about the real path. Files are recognised by a path
//! segment word (`double`, `fake`, `fixture`, `mock`, `stub`, or a plural);
//! each one recorded may only be removed.

use super::ledger::{Counts, Inventory};
use super::source_tree::{Role, Workspace};

pub(crate) const LEDGER: &str = "crates/grapt-types/tests/structural_laws/test-double-ratchet.json";
pub(crate) const COMMENT: &str = "Shrink-only production src/ files named as test doubles or fixtures. Move each behind #[cfg(test)] or into tests/ and remove its entry; never add one.";
pub(crate) const REMEDY: &str = "move it into tests/ or behind #[cfg(test)]";
const WORDS: [&str; 5] = ["double", "fake", "fixture", "mock", "stub"];

pub(crate) fn inventory(workspace: &Workspace) -> Inventory {
    let mut out = Inventory::new();
    for member in &workspace.crates {
        let src = format!("{}/src/", member.dir);
        for file in member.files.iter().filter(|f| f.role != Role::Test) {
            let Some(inner) = file.path.strip_prefix(&src) else {
                continue;
            };
            if let Some(word) = double_word(inner) {
                out.insert(
                    file.path.clone(),
                    Counts::from([(format!("named {word}"), 1)]),
                );
            }
        }
    }
    out
}

fn double_word(path: &str) -> Option<&'static str> {
    let lower = path.trim_end_matches(".rs").to_ascii_lowercase();
    let words: Vec<&str> = lower.split(['/', '_', '-', '.']).collect();
    WORDS.into_iter().find(|word| {
        words
            .iter()
            .any(|w| *w == *word || w.strip_suffix('s') == Some(word))
    })
}
