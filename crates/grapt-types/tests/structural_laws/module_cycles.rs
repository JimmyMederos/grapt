//! LAW-09: no new module dependency cycles, at any depth.
//!
//! For each production target (the library and each binary), every path in
//! production code is resolved to the module that defines what it names:
//! `use` trees (at module level and in fn bodies), qualified paths in types,
//! expressions, patterns, bounds and visibilities, and `crate::`, `super::`
//! and `self::` paths inside macro tokens. A name reached through a `use`
//! binding or a glob re-export resolves to its definer, so routing a
//! reference through a re-export does not hide it.
//!
//! A reference from module `S` to module `D` is lifted to the two distinct
//! children of their deepest common ancestor: `a::x::p -> b::q` is `a -> b`,
//! and `p::x -> p::y` is itself. A parent naming its child, or a child its
//! parent, is the module tree, not a dependency, and is dropped. Strongly
//! connected components of the lifted graph are the cycles, so two cyclic
//! modules tucked under one parent are still siblings in a cycle.
//!
//! Per crate target the ledger names every edge inside a cycle, so breaking
//! one cycle never pays for a new one: an edge not listed is refused, and a
//! target not listed is held at none. `GRAPT_LAW_CYCLES=<crate>` prints each cycle with a witness
//! for every edge.

use std::collections::{BTreeMap, BTreeSet};

use proc_macro2::{TokenStream, TokenTree};
use syn::visit::{self, Visit};
use syn::{Item, UseTree};

use super::ledger::Inventory;
use super::source_tree::{MemberCrate, Workspace};

pub(crate) const LEDGER: &str =
    "crates/grapt-types/tests/structural_laws/module-cycles-ratchet.json";
pub(crate) const COMMENT: &str = "Shrink-only module dependency cycles per crate target, at every depth: every edge inside a cycle, by name. A target or edge not listed is held at none. Remove an edge once its cycle is broken; never add one.";
pub(crate) const REMEDY: &str = "break the cycle: move the shared item to the module both depend on, or invert the dependency; GRAPT_LAW_CYCLES=<crate> shows each edge's witness";
/// How many bindings a name may pass through before it is left unresolved.
const HOPS: usize = 8;

type Module = Vec<String>;
type Edge = (Module, Module);

/// One cyclic component: its modules and its edges, each with a witness.
pub(crate) struct Cycle {
    pub(crate) modules: Vec<Module>,
    pub(crate) edges: Vec<(Edge, String)>,
}

pub(crate) fn inventory(workspace: &Workspace) -> Inventory {
    let explain = std::env::var("GRAPT_LAW_CYCLES").ok();
    let mut out = Inventory::new();
    for member in &workspace.crates {
        for (target, cycles) in cycles(member) {
            if cycles.is_empty() {
                continue;
            }
            let owner = match target.as_str() {
                "lib" => member.name.clone(),
                _ => format!("{} ({target})", member.name),
            };
            if explain.as_ref().is_some_and(|n| owner.contains(n.as_str())) {
                print_cycles(&owner, &cycles);
            }
            let edges = cycles.iter().flat_map(|cycle| &cycle.edges);
            let named = edges.map(|((from, to), _)| (edge_name(from, to), 1));
            out.insert(owner, named.collect());
        }
    }
    out
}

/// An edge as the ledger names it: `a::x -> b`.
fn edge_name(from: &Module, to: &Module) -> String {
    format!("{} -> {}", from.join("::"), to.join("::"))
}

fn print_cycles(owner: &str, cycles: &[Cycle]) {
    let name = |module: &Module| format!("crate::{}", module.join("::"));
    for cycle in cycles {
        let members: Vec<String> = cycle.modules.iter().map(name).collect();
        println!("{owner}: cycle of {}", members.join(", "));
        for ((from, to), witness) in &cycle.edges {
            println!("  {} -> {}  ({witness})", name(from), name(to));
        }
    }
}

/// Every production target's cycles, by target label.
pub(crate) fn cycles(member: &MemberCrate) -> BTreeMap<String, Vec<Cycle>> {
    let mut targets: BTreeMap<&str, Vec<(&str, &syn::File, &Module)>> = BTreeMap::new();
    for file in &member.files {
        let Some(ast) = &file.production else {
            continue;
        };
        for (target, module) in &file.modules {
            targets
                .entry(target.as_str())
                .or_default()
                .push((file.path.as_str(), ast, module));
        }
    }
    targets
        .into_iter()
        .map(|(target, files)| (target.to_owned(), target_cycles(&files)))
        .collect()
}

fn target_cycles(files: &[(&str, &syn::File, &Module)]) -> Vec<Cycle> {
    let mut tree = Tree::default();
    for (_, ast, module) in files {
        tree.modules.entry((*module).clone()).or_default();
        let scope = (*module).clone();
        Collect {
            tree: &mut tree,
            scope,
        }
        .visit_file(ast);
    }
    let mut refs = Refs {
        tree: &tree,
        scope: Vec::new(),
        file: "",
        edges: BTreeMap::new(),
    };
    for (path, ast, module) in files {
        refs.file = path;
        refs.scope = (*module).clone();
        refs.visit_file(ast);
    }
    components(&refs.edges)
}

/// What one module declares and imports.
#[derive(Default)]
struct Names {
    defines: BTreeSet<String>,
    /// Imported name to the path it names, as written in this module.
    binds: BTreeMap<String, Vec<String>>,
    globs: Vec<Vec<String>>,
}

impl Names {
    fn has(&self, name: &str) -> bool {
        self.defines.contains(name) || self.binds.contains_key(name)
    }
}

#[derive(Default)]
struct Tree {
    modules: BTreeMap<Module, Names>,
}

impl Tree {
    /// `segments`, written in `scope`, as a path from the crate root; `None`
    /// when it names something outside the crate.
    fn absolute(&self, scope: &[String], segments: &[String], hops: usize) -> Option<Module> {
        let (first, rest) = segments.split_first()?;
        match first.as_str() {
            "crate" | "$crate" => Some(rest.to_vec()),
            "self" => Some([scope, rest].concat()),
            "super" => {
                let ups = segments.iter().take_while(|s| *s == "super").count();
                let base = scope.get(..scope.len().checked_sub(ups)?)?;
                Some([base, &segments[ups..]].concat())
            }
            "Self" => None,
            _ => {
                let child = [scope, std::slice::from_ref(first)].concat();
                if self.modules.contains_key(&child) {
                    return Some([scope, segments].concat());
                }
                let names = self.modules.get(scope)?;
                if let Some(bound) = names.binds.get(first) {
                    let hops = hops.checked_sub(1)?;
                    let target = self.absolute(scope, bound, hops)?;
                    return Some([target.as_slice(), rest].concat());
                }
                if names.defines.contains(first) {
                    return Some([scope, segments].concat());
                }
                let hops = hops.checked_sub(1)?;
                names.globs.iter().find_map(|glob| {
                    let target = self.absolute(scope, glob, hops)?;
                    let there = self.modules.get(&target)?;
                    there
                        .has(first)
                        .then(|| [target.as_slice(), segments].concat())
                })
            }
        }
    }

    /// The module that defines what `path` (from the crate root) names.
    fn defining(&self, path: &[String], hops: usize) -> Module {
        let mut module: Module = Vec::new();
        for (index, segment) in path.iter().enumerate() {
            let next = [module.as_slice(), std::slice::from_ref(segment)].concat();
            if self.modules.contains_key(&next) {
                module = next;
                continue;
            }
            let Some(names) = self.modules.get(&module) else {
                return module;
            };
            if names.defines.contains(segment) {
                return module;
            }
            let Some(hops) = hops.checked_sub(1) else {
                return module;
            };
            let rest = &path[index + 1..];
            if let Some(bound) = names.binds.get(segment) {
                return match self.absolute(&module, bound, hops) {
                    Some(target) => self.defining(&[target.as_slice(), rest].concat(), hops),
                    None => module,
                };
            }
            for glob in &names.globs {
                let Some(target) = self.absolute(&module, glob, hops) else {
                    continue;
                };
                if self
                    .modules
                    .get(&target)
                    .is_some_and(|there| there.has(segment))
                {
                    return self.defining(&[target.as_slice(), &path[index..]].concat(), hops);
                }
            }
            return module;
        }
        module
    }
}

/// Every `use` in `tree`, as `(path, bound name)`; a glob binds no name.
fn flatten(tree: &UseTree, prefix: &mut Vec<String>, out: &mut Vec<(Vec<String>, Option<String>)>) {
    match tree {
        UseTree::Path(path) => {
            prefix.push(path.ident.to_string());
            flatten(&path.tree, prefix, out);
            prefix.pop();
        }
        UseTree::Name(name) => {
            let ident = name.ident.to_string();
            if ident == "self" {
                out.push((prefix.clone(), prefix.last().cloned()));
            } else {
                let mut path = prefix.clone();
                path.push(ident.clone());
                out.push((path, Some(ident)));
            }
        }
        UseTree::Rename(rename) => {
            let mut path = prefix.clone();
            let ident = rename.ident.to_string();
            if ident != "self" {
                path.push(ident);
            }
            out.push((path, Some(rename.rename.to_string())));
        }
        UseTree::Glob(_) => out.push((prefix.clone(), None)),
        UseTree::Group(group) => {
            for tree in &group.items {
                flatten(tree, prefix, out);
            }
        }
    }
}

fn uses(item: &syn::ItemUse) -> Vec<(Vec<String>, Option<String>)> {
    let mut out = Vec::new();
    flatten(&item.tree, &mut Vec::new(), &mut out);
    out
}

/// Phase one: every module, what it defines and what it imports.
struct Collect<'a> {
    tree: &'a mut Tree,
    scope: Module,
}

impl Collect<'_> {
    fn define(&mut self, ident: &syn::Ident) {
        let names = self.tree.modules.entry(self.scope.clone()).or_default();
        names.defines.insert(ident.to_string());
    }
}

impl<'ast> Visit<'ast> for Collect<'_> {
    fn visit_item(&mut self, item: &'ast Item) {
        match item {
            Item::Mod(module) => {
                let name = module.ident.to_string().trim_start_matches("r#").to_owned();
                let mut child = self.scope.clone();
                child.push(name.clone());
                // A child module is a name a glob of its parent brings in.
                let names = self.tree.modules.entry(self.scope.clone()).or_default();
                names.defines.insert(name);
                self.tree.modules.entry(child.clone()).or_default();
                if module.content.is_some() {
                    let parent = std::mem::replace(&mut self.scope, child);
                    visit::visit_item(self, item);
                    self.scope = parent;
                }
                return;
            }
            Item::Use(item) => {
                let names = self.tree.modules.entry(self.scope.clone()).or_default();
                for (path, bound) in uses(item) {
                    match bound {
                        Some(name) => drop(names.binds.insert(name, path)),
                        None => names.globs.push(path),
                    }
                }
                return;
            }
            Item::Fn(i) => self.define(&i.sig.ident),
            Item::Struct(i) => self.define(&i.ident),
            Item::Enum(i) => self.define(&i.ident),
            Item::Union(i) => self.define(&i.ident),
            Item::Trait(i) => self.define(&i.ident),
            Item::TraitAlias(i) => self.define(&i.ident),
            Item::Type(i) => self.define(&i.ident),
            Item::Const(i) => self.define(&i.ident),
            Item::Static(i) => self.define(&i.ident),
            Item::Macro(i) => {
                if let Some(ident) = &i.ident {
                    self.define(ident);
                }
            }
            _ => {}
        }
        visit::visit_item(self, item);
    }
}

/// Phase two: every reference, resolved to its definer and lifted.
struct Refs<'a> {
    tree: &'a Tree,
    scope: Module,
    file: &'a str,
    edges: BTreeMap<Edge, String>,
}

impl Refs<'_> {
    fn reference(&mut self, segments: &[String]) {
        let Some(path) = self.tree.absolute(&self.scope, segments, HOPS) else {
            return;
        };
        let definer = self.tree.defining(&path, HOPS);
        let shared = self
            .scope
            .iter()
            .zip(&definer)
            .take_while(|(a, b)| a == b)
            .count();
        // One module, or one inside the other: the tree, not a dependency.
        if shared == self.scope.len() || shared == definer.len() {
            return;
        }
        let edge = (self.scope[..=shared].to_vec(), definer[..=shared].to_vec());
        let file = self.file;
        self.edges
            .entry(edge)
            .or_insert_with(|| format!("{file}: {}", segments.join("::")));
    }

    /// `crate::`, `super::` and `self::` paths in tokens no parser saw.
    fn tokens(&mut self, tokens: TokenStream) {
        let tokens: Vec<TokenTree> = tokens.into_iter().collect();
        let mut index = 0;
        while index < tokens.len() {
            match &tokens[index] {
                TokenTree::Group(group) => self.tokens(group.stream()),
                TokenTree::Punct(p) if p.as_char() == '$' => {
                    if let Some(TokenTree::Ident(ident)) = tokens.get(index + 1) {
                        if ident == "crate" {
                            index += 1;
                            let path = path_at(&tokens, index);
                            index += 2 * path.len().saturating_sub(1);
                            self.reference(&path);
                        }
                    }
                }
                TokenTree::Ident(ident)
                    if ["crate", "super", "self"].contains(&ident.to_string().as_str()) =>
                {
                    let path = path_at(&tokens, index);
                    index += 2 * path.len().saturating_sub(1);
                    if path.len() > 1 {
                        self.reference(&path);
                    }
                }
                _ => {}
            }
            index += 1;
        }
    }
}

/// The `a :: b :: c` path starting at `tokens[start]`, as its segments.
fn path_at(tokens: &[TokenTree], start: usize) -> Vec<String> {
    let colon =
        |t: Option<&TokenTree>| matches!(t, Some(TokenTree::Punct(p)) if p.as_char() == ':');
    let mut out = Vec::new();
    let mut index = start;
    while let Some(TokenTree::Ident(ident)) = tokens.get(index) {
        out.push(ident.to_string());
        if colon(tokens.get(index + 1)) && colon(tokens.get(index + 2)) {
            index += 3;
        } else {
            break;
        }
    }
    out
}

impl<'ast> Visit<'ast> for Refs<'_> {
    fn visit_item(&mut self, item: &'ast Item) {
        match item {
            Item::Mod(module) => {
                if module.content.is_some() {
                    let mut child = self.scope.clone();
                    child.push(module.ident.to_string().trim_start_matches("r#").to_owned());
                    let parent = std::mem::replace(&mut self.scope, child);
                    visit::visit_item(self, item);
                    self.scope = parent;
                }
            }
            Item::Use(item) => {
                for (path, _) in uses(item) {
                    self.reference(&path);
                }
            }
            _ => visit::visit_item(self, item),
        }
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        if path.segments.len() > 1 && path.leading_colon.is_none() {
            let segments: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
            self.reference(&segments);
        }
        visit::visit_path(self, path);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.tokens(mac.tokens.clone());
        visit::visit_macro(self, mac);
    }
}

/// Strongly connected components of more than one module, with the edges
/// inside each: modules that reach each other.
fn components(edges: &BTreeMap<Edge, String>) -> Vec<Cycle> {
    let mut next: BTreeMap<&Module, Vec<&Module>> = BTreeMap::new();
    for (from, to) in edges.keys() {
        next.entry(from).or_default().push(to);
    }
    let reach: BTreeMap<&Module, BTreeSet<&Module>> = next
        .keys()
        .map(|start| {
            let (mut seen, mut todo) = (BTreeSet::new(), vec![*start]);
            while let Some(module) = todo.pop() {
                let targets = next.get(module).into_iter().flatten();
                todo.extend(targets.filter(|target| seen.insert(**target)));
            }
            (*start, seen)
        })
        .collect();
    let back = |to: &Module, from: &Module| reach.get(to).is_some_and(|r| r.contains(from));
    let found: BTreeSet<Vec<&Module>> = reach
        .iter()
        .filter(|(module, seen)| seen.contains(*module))
        .map(|(module, seen)| seen.iter().copied().filter(|m| back(m, module)).collect())
        .collect();
    found
        .into_iter()
        .map(|members| Cycle {
            edges: edges
                .iter()
                .filter(|((a, b), _)| members.contains(&a) && members.contains(&b))
                .map(|(edge, witness)| (edge.clone(), witness.clone()))
                .collect(),
            modules: members.into_iter().cloned().collect(),
        })
        .collect()
}
