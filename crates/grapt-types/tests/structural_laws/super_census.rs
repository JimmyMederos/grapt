//! LAW-04: no new `super::super::` in production code.
//!
//! A path that climbs two modules reaches past its parent's interface into
//! a sibling's private layout. Name the item from the crate root
//! (`crate::..`) or move it beside its user. Counts paths, `use` trees,
//! `pub(in ..)` visibilities and macro tokens, once per path, per file, and
//! production `#[path]` attributes that climb with `..`.

use proc_macro2::{TokenStream, TokenTree};
use syn::visit::{self, Visit};
use syn::UseTree;

use super::ledger::{Counts, Inventory};
use super::source_tree::Workspace;

pub(crate) const LEDGER: &str = "crates/grapt-types/tests/structural_laws/super-ratchet.json";
pub(crate) const COMMENT: &str = "Shrink-only counts of super::super:: paths in production code per file. Lower an entry as paths are rewritten from crate:: or code moves beside its user; never add or raise one.";
pub(crate) const REMEDY: &str = "name the item from crate:: or move the code beside its user";
const KEY: &str = "super::super";

pub(crate) fn inventory(workspace: &Workspace) -> Inventory {
    let mut out = Inventory::new();
    for file in workspace.crates.iter().flat_map(|c| &c.files) {
        let Some(ast) = &file.production else {
            continue;
        };
        let mut census = Census::default();
        census.visit_file(ast);
        if census.count > 0 {
            out.insert(
                file.path.clone(),
                Counts::from([(KEY.to_owned(), census.count)]),
            );
        }
    }
    for (file, path) in workspace.crates.iter().flat_map(|c| &c.upward_paths) {
        let key = format!("upward #[path = {path:?}]");
        *out.entry(file.clone()).or_default().entry(key).or_default() += 1;
    }
    out
}

#[derive(Default)]
pub(crate) struct Census {
    pub(crate) count: usize,
}

impl Census {
    fn use_tree(&mut self, tree: &UseTree, previous_super: bool, counted: bool) {
        match tree {
            UseTree::Path(path) => {
                let is_super = path.ident == "super";
                let hit = is_super && previous_super && !counted;
                self.count += usize::from(hit);
                self.use_tree(&path.tree, is_super, counted || hit);
            }
            UseTree::Group(group) => {
                for item in &group.items {
                    self.use_tree(item, previous_super, counted);
                }
            }
            UseTree::Name(name) => {
                self.count += usize::from(name.ident == "super" && previous_super && !counted);
            }
            UseTree::Rename(rename) => {
                self.count += usize::from(rename.ident == "super" && previous_super && !counted);
            }
            UseTree::Glob(_) => {}
        }
    }
}

impl<'ast> Visit<'ast> for Census {
    fn visit_path(&mut self, path: &'ast syn::Path) {
        let climbs = path
            .segments
            .iter()
            .zip(path.segments.iter().skip(1))
            .any(|(a, b)| a.ident == "super" && b.ident == "super");
        self.count += usize::from(climbs);
        visit::visit_path(self, path);
    }

    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        self.use_tree(&item.tree, false, false);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.count += climbs_in_tokens(mac.tokens.clone());
        visit::visit_macro(self, mac);
    }
}

fn climbs_in_tokens(tokens: TokenStream) -> usize {
    let tokens: Vec<TokenTree> = tokens.into_iter().collect();
    let is_super = |i: usize| matches!(tokens.get(i), Some(TokenTree::Ident(id)) if id == "super");
    let is_colon =
        |i: usize| matches!(tokens.get(i), Some(TokenTree::Punct(p)) if p.as_char() == ':');
    let step = |i: usize| is_super(i) && is_colon(i + 1) && is_colon(i + 2) && is_super(i + 3);
    // `super::{super::a, ..}`: a group right after `super::` whose items
    // start with `super` again.
    let grouped = |i: usize| -> usize {
        let Some(TokenTree::Group(group)) = tokens.get(i + 3) else {
            return 0;
        };
        if !(is_super(i) && is_colon(i + 1) && is_colon(i + 2)) {
            return 0;
        }
        let items: Vec<TokenTree> = group.stream().into_iter().collect();
        let starts = items.split(|t| matches!(t, TokenTree::Punct(p) if p.as_char() == ','));
        starts
            .filter(|item| matches!(item.first(), Some(TokenTree::Ident(id)) if id == "super"))
            .count()
    };
    let mut count = 0;
    for (index, token) in tokens.iter().enumerate() {
        if let TokenTree::Group(group) = token {
            count += climbs_in_tokens(group.stream());
        } else if step(index) && !(index >= 3 && step(index - 3)) {
            count += 1;
        } else {
            count += grouped(index);
        }
    }
    count
}
