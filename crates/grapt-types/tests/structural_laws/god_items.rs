//! LAW-08: no new god files, god structs or mega-enums in production code.
//!
//! - A production file above `FILE_LINES` weighed production lines (tokens
//!   other than doc comments, test-only items removed).
//! - A struct above `STRUCT_FIELDS` fields.
//! - An enum above `ENUM_VARIANTS` variants.
//!
//! Each recorded one may only shrink; a new one is refused. Items are named
//! by their module path inside the file, so two items sharing a name in one
//! file stay apart.

use syn::visit::{self, Visit};
use syn::{Fields, Item};

use super::ledger::{Counts, Inventory};
use super::source_tree::Workspace;

pub(crate) const FILE_LEDGER: &str =
    "crates/grapt-types/tests/structural_laws/god-file-ratchet.json";
pub(crate) const STRUCT_LEDGER: &str =
    "crates/grapt-types/tests/structural_laws/god-struct-ratchet.json";
pub(crate) const ENUM_LEDGER: &str =
    "crates/grapt-types/tests/structural_laws/mega-enum-ratchet.json";
pub(crate) const FILE_COMMENT: &str = "Shrink-only weighed production lines of each production file above 700. Lower an entry as the file shrinks and remove it at or below 700; never add or raise one.";
pub(crate) const STRUCT_COMMENT: &str = "Shrink-only field counts of production structs above 25 fields. Lower an entry as fields move into cohesive parts and remove it at or below 25; never add or raise one.";
pub(crate) const ENUM_COMMENT: &str = "Shrink-only variant counts of production enums above 60 variants. Lower an entry as variants move into scoped enums and remove it at or below 60; never add or raise one.";
pub(crate) const FILE_REMEDY: &str =
    "split the file along a single responsibility, or shrink it, before it passes 700 lines";
pub(crate) const STRUCT_REMEDY: &str =
    "group related fields into a cohesive part instead of adding to a struct above 25 fields";
pub(crate) const ENUM_REMEDY: &str =
    "scope the new cases in their own enum instead of growing one above 60 variants";
pub(crate) const FILE_LINES: usize = 700;
pub(crate) const STRUCT_FIELDS: usize = 25;
pub(crate) const ENUM_VARIANTS: usize = 60;
const LINES_KEY: &str = "production lines";

/// Every production file above the line bound.
pub(crate) fn files(workspace: &Workspace) -> Inventory {
    let mut out = Inventory::new();
    for file in workspace.crates.iter().flat_map(|c| &c.files) {
        if file.production.is_none() {
            continue;
        }
        let lines = file.code_lines - file.test_lines;
        if lines > FILE_LINES {
            out.insert(
                file.path.clone(),
                Counts::from([(LINES_KEY.to_owned(), lines)]),
            );
        }
    }
    out
}

/// Every production struct and enum above its bound, as `(structs, enums)`.
pub(crate) fn items(workspace: &Workspace) -> (Inventory, Inventory) {
    let (mut structs, mut enums) = (Inventory::new(), Inventory::new());
    for file in workspace.crates.iter().flat_map(|c| &c.files) {
        let Some(ast) = &file.production else {
            continue;
        };
        let mut census = Census::default();
        census.visit_file(ast);
        for (into, found) in [(&mut structs, census.structs), (&mut enums, census.enums)] {
            if !found.is_empty() {
                into.insert(file.path.clone(), found);
            }
        }
    }
    (structs, enums)
}

#[derive(Default)]
struct Census {
    /// Inline modules and fn bodies enclosing the item being visited.
    scope: Vec<String>,
    structs: Counts,
    enums: Counts,
}

impl Census {
    fn name(&self, kind: &str, ident: &syn::Ident) -> String {
        let mut path = self.scope.clone();
        path.push(ident.to_string());
        format!("{kind} {}", path.join("::"))
    }
}

impl<'ast> Visit<'ast> for Census {
    fn visit_item(&mut self, item: &'ast Item) {
        match item {
            Item::Struct(s) => {
                let fields = match &s.fields {
                    Fields::Named(named) => named.named.len(),
                    Fields::Unnamed(unnamed) => unnamed.unnamed.len(),
                    Fields::Unit => 0,
                };
                if fields > STRUCT_FIELDS {
                    self.structs.insert(self.name("struct", &s.ident), fields);
                }
            }
            Item::Union(u) => {
                let fields = u.fields.named.len();
                if fields > STRUCT_FIELDS {
                    self.structs.insert(self.name("union", &u.ident), fields);
                }
            }
            Item::Enum(e) => {
                if e.variants.len() > ENUM_VARIANTS {
                    self.enums
                        .insert(self.name("enum", &e.ident), e.variants.len());
                }
            }
            Item::Mod(m) => {
                self.scope.push(m.ident.to_string());
                visit::visit_item(self, item);
                self.scope.pop();
                return;
            }
            Item::Fn(f) => {
                self.scope.push(format!("{}()", f.sig.ident));
                visit::visit_item(self, item);
                self.scope.pop();
                return;
            }
            _ => {}
        }
        visit::visit_item(self, item);
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        self.scope.push(format!("{}()", item.sig.ident));
        visit::visit_impl_item_fn(self, item);
        self.scope.pop();
    }
}
