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
    let mut count = 0;
    let mut index = 0;
    while index < tokens.len() {
        // A `use` tree written in macro tokens is parsed and counted exactly
        // as a real one, nested groups included.
        if let Some((tree, len)) = use_tree_at(&tokens[index..]) {
            let mut census = Census::default();
            census.use_tree(&tree, false, false);
            count += census.count;
            index += len;
            continue;
        }
        if let TokenTree::Group(group) = &tokens[index] {
            count += climbs_in_tokens(group.stream());
        } else if step(index) && !(index >= 3 && step(index - 3)) {
            count += 1;
        }
        index += 1;
    }
    count
}

/// A use tree at the start of `tokens`, and how many tokens it spans:
/// `use <tree> ;`, or a bare `super :: { .. }` group passed to a macro that
/// builds the `use` itself.
fn use_tree_at(tokens: &[TokenTree]) -> Option<(UseTree, usize)> {
    let Some(TokenTree::Ident(keyword)) = tokens.first() else {
        return None;
    };
    if keyword == "super" {
        let [_, TokenTree::Punct(a), TokenTree::Punct(b), TokenTree::Group(group), ..] = tokens
        else {
            return None;
        };
        if a.as_char() != ':'
            || b.as_char() != ':'
            || group.delimiter() != proc_macro2::Delimiter::Brace
        {
            return None;
        }
        let tree: TokenStream = tokens[..4].iter().cloned().collect();
        return syn::parse2::<UseTree>(tree).ok().map(|tree| (tree, 4));
    }
    if keyword != "use" {
        return None;
    }
    let end = tokens
        .iter()
        .position(|t| matches!(t, TokenTree::Punct(p) if p.as_char() == ';'))?;
    let tree: TokenStream = tokens[1..end].iter().cloned().collect();
    syn::parse2::<UseTree>(tree)
        .ok()
        .map(|tree| (tree, end + 1))
}
