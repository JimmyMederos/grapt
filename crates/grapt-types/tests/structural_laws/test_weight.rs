//! LAW-06: test code may not outweigh the production code it checks.
//!
//! Weight is lines carrying a token other than a doc comment. Test code is
//! everything under a crate's `tests/`, `benches/` and `examples/`, files only
//! test targets compile, test-only items inside `src/`, and doctests. A crate or the
//! workspace above 1.0 test lines per production line is recorded in the
//! ledger and may only fall; everything else stays at or below 1.0.
//!
//! Production lines are what a shipped binary builds: code gated to a
//! feature no shipped build enables, files named as test doubles, and crates
//! outside the shipped closure weigh as test code. The ledger names this
//! denominator, so it cannot change without the ledger saying so.

use super::ledger::{Counts, Inventory};
use super::source_tree::Workspace;

pub(crate) const LEDGER: &str = "crates/grapt-types/tests/structural_laws/test-weight-ratchet.json";
pub(crate) const COMMENT: &str = "Shrink-only test lines per 1000 production lines, for each crate above 1000 and for the workspace. Lower an entry when its ratio falls by more than the slack; remove it at or below 1000; never add or raise one.";
pub(crate) const WORKSPACE_KEY: &str = "(workspace)";
/// The production denominator this law computes, as its ledger records it.
pub(crate) const DENOMINATOR: &str = "shipped";
const KEY: &str = "test lines per 1000 production lines";
const CEILING: u64 = 1000;
/// How far a ratio may fall below its entry before the entry must follow.
const SLACK: u64 = 10;

#[derive(Default, Clone, Copy)]
pub(crate) struct Weight {
    pub(crate) production: u64,
    pub(crate) test: u64,
}

impl Weight {
    /// Test lines over what `limit` per mille allows at this production size.
    fn excess(self, limit: u64) -> u64 {
        self.test.saturating_sub(limit * self.production / 1000)
    }

    /// Rounded up, so a ratio just over the ceiling never reads as equal.
    fn per_mille(self) -> Option<u64> {
        (self.production > 0).then(|| (self.test * 1000).div_ceil(self.production))
    }
}

pub(crate) fn weights(workspace: &Workspace) -> Vec<(String, Weight)> {
    let mut total = Weight::default();
    let mut out = Vec::new();
    for member in &workspace.crates {
        let mut weight = Weight::default();
        let mut testkit = 0;
        for file in &member.files {
            // Testkit lines are production code only tests build.
            testkit += file.testkit_lines as u64;
            let test = (file.test_lines + file.testkit_lines) as u64;
            weight.test += test;
            weight.production += file.code_lines as u64 - test;
        }
        total.production += weight.production;
        total.test += weight.test;
        // Test tooling no shipped binary builds weighs only in the workspace.
        if weight.production > 0 || testkit == 0 {
            out.push((member.name.clone(), weight));
        }
    }
    out.push((WORKSPACE_KEY.to_owned(), total));
    out
}

/// A ledger recorded over a different denominator compares nothing.
pub(crate) fn denominator(recorded: Option<&str>) -> Vec<String> {
    match recorded {
        Some(DENOMINATOR) => Vec::new(),
        other => vec![format!(
            "{LEDGER}: records the {other:?} denominator, but this law computes {DENOMINATOR:?}"
        )],
    }
}

pub(crate) fn evaluate(weights: &[(String, Weight)], ledger: &Inventory) -> Vec<String> {
    let mut failures = Vec::new();
    for (owner, weight) in weights {
        let recorded = ledger
            .get(owner)
            .and_then(|counts| counts.get(KEY))
            .map(|n| *n as u64);
        let Some(now) = weight.per_mille() else {
            if weight.test > 0 {
                failures.push(format!(
                    "{owner}: {} test lines and no production code",
                    weight.test
                ));
            }
            continue;
        };
        let lines = format!(
            "{} test / {} production lines",
            weight.test, weight.production
        );
        match recorded {
            None if now > CEILING => failures.push(format!(
                "{owner}: {now} test lines per 1000 production lines ({lines}) exceeds {CEILING}; {}",
                trim(weight.excess(CEILING))
            )),
            Some(was) if now > was => failures.push(format!(
                "{owner}: test weight grew from {was} to {now} per 1000 ({lines}); {}",
                trim(weight.excess(was))
            )),
            Some(_) if now <= CEILING => failures.push(format!(
                "{owner}: test weight is {now} per 1000, at or below {CEILING}; remove it from {LEDGER}"
            )),
            Some(was) if now + SLACK < was => failures.push(format!(
                "{owner}: test weight fell from {was} to {now} per 1000; lower it to {now} in {LEDGER}"
            )),
            _ => {}
        }
    }
    for owner in ledger.keys() {
        if !weights.iter().any(|(name, _)| name == owner) {
            failures.push(format!("{owner}: no such crate; remove it from {LEDGER}"));
        }
    }
    failures
}

fn trim(lines: u64) -> String {
    format!(
        "trim {lines} test lines (redundant tests against doubles first; keep real-wire tests) or add that much production code"
    )
}

/// The ledger a maintainer would write for `weights` today.
pub(crate) fn snapshot(weights: &[(String, Weight)]) -> Inventory {
    weights
        .iter()
        .filter_map(|(owner, weight)| {
            let now = weight.per_mille().filter(|now| *now > CEILING)?;
            let now = usize::try_from(now).ok()?;
            Some((owner.clone(), Counts::from([(KEY.to_owned(), now)])))
        })
        .collect()
}
