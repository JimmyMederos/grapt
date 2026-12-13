//! LAW-06: no new test doubles or fixtures compiled into production `src/`.
//!
//! A double in production code ships, and a test that only meets the double
//! proves nothing about the real path. Files are recognised by a path
//! segment word (`double`, `fake`, `fixture`, `mock`, `stub`, or a plural),
//! and inline doubles by the same word in a production item's name
//! (`MockClock`, `mod fakes`, `fn stub_reply`); each one recorded may only
//! be removed.

use syn::visit::{self, Visit};
use syn::Item;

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
            let mut counts = Counts::new();
            if let Some(word) = double_word(&inner.trim_end_matches(".rs").to_ascii_lowercase()) {
                counts.insert(format!("named {word}"), 1);
            }
            if let Some(ast) = &file.production {
                let mut items = Items::default();
                items.visit_file(ast);
                for item in items.found {
                    *counts.entry(item).or_default() += 1;
                }
            }
            if !counts.is_empty() {
                out.insert(file.path.clone(), counts);
            }
        }
    }
    out
}

/// Production items whose own name is a double word.
#[derive(Default)]
struct Items {
    found: Vec<String>,
}

impl Items {
    fn check(&mut self, kind: &str, ident: &syn::Ident) {
        let name = ident.to_string();
        if double_word(&snake(&name)).is_some() {
            self.found.push(format!("inline {kind} {name}"));
        }
    }
}

impl<'ast> Visit<'ast> for Items {
    fn visit_item(&mut self, item: &'ast Item) {
        match item {
            Item::Struct(i) => self.check("struct", &i.ident),
            Item::Enum(i) => self.check("enum", &i.ident),
            Item::Union(i) => self.check("union", &i.ident),
            Item::Trait(i) => self.check("trait", &i.ident),
            Item::Type(i) => self.check("type", &i.ident),
            Item::Mod(i) => self.check("mod", &i.ident),
            Item::Fn(i) => self.check("fn", &i.sig.ident),
            Item::Const(i) => self.check("const", &i.ident),
            Item::Static(i) => self.check("static", &i.ident),
            _ => {}
        }
        visit::visit_item(self, item);
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        self.check("fn", &item.sig.ident);
        visit::visit_impl_item_fn(self, item);
    }
}

/// `MockClock`, `MOCK_CLOCK` and `mock_clock` become `mock_clock`, and an
/// acronym ends before a capitalised word: `HTTPMock` becomes `http_mock`.
fn snake(name: &str) -> String {
    let chars: Vec<char> = name.trim_start_matches("r#").chars().collect();
    let mut out = String::new();
    for (index, c) in chars.iter().enumerate() {
        let previous = index.checked_sub(1).map(|i| chars[i]);
        let next = chars.get(index + 1);
        let after_lower = previous.is_some_and(|p| p.is_lowercase() || p.is_ascii_digit());
        let acronym_end =
            previous.is_some_and(char::is_uppercase) && next.is_some_and(|n| n.is_lowercase());
        if c.is_uppercase() && (after_lower || acronym_end) {
            out.push('_');
        }
        out.extend(c.to_lowercase());
    }
    out
}

/// The double word among `lower`'s `/`, `_`, `-` or `.` separated words.
pub(crate) fn double_word(lower: &str) -> Option<&'static str> {
    let words: Vec<&str> = lower.split(['/', '_', '-', '.']).collect();
    WORDS.into_iter().find(|word| {
        words
            .iter()
            .any(|w| *w == *word || w.strip_suffix('s') == Some(word))
    })
}
