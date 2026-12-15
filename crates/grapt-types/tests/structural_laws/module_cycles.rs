//! LAW-09: no new module dependency cycles, at any depth.
//!
//! For each production target (the library and each binary), every path in
//! production code is resolved to the module that defines what it names:
//! `use` trees (at module level and in fn bodies), qualified and unqualified
//! paths in types, expressions, patterns, bounds and visibilities, and paths
//! inside macro tokens. A name reached through a `use` binding or a glob
//! re-export resolves to its definer, so routing a reference through a
//! re-export or `use super::*;` does not hide it, and items defined inside
//! macro invocations are indexed in the module that invokes the macro.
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
        for (target, found) in cycles(member) {
            if found.is_empty() {
                continue;
            }
            let owner = if target == "lib" {
                member.name.clone()
            } else {
                format!("{} ({target})", member.name)
            };
            if explain.as_ref().is_some_and(|n| owner.contains(n.as_str())) {
                let fmt = |m: &Module| format!("crate::{}", m.join("::"));
                for c in &found {
                    let ms: Vec<_> = c.modules.iter().map(fmt).collect();
                    println!("{owner}: cycle of {}", ms.join(", "));
                    for ((a, b), w) in &c.edges {
                        println!("  {} -> {}  ({w})", fmt(a), fmt(b));
                    }
                }
            }
            let edges = found.iter().flat_map(|c| &c.edges);
            let named =
                edges.map(|((a, b), _)| (format!("{} -> {}", a.join("::"), b.join("::")), 1));
            out.insert(owner, named.collect());
        }
    }
    out
}

/// Every production target's cycles, by target label.
pub(crate) fn cycles(member: &MemberCrate) -> BTreeMap<String, Vec<Cycle>> {
    let mut targets: BTreeMap<&str, Vec<(&str, &syn::File, &Module)>> = BTreeMap::new();
    for file in &member.files {
        if let Some(ast) = &file.production {
            for (t, m) in &file.modules {
                targets.entry(t).or_default().push((&file.path, ast, m));
            }
        }
    }
    targets
        .into_iter()
        .map(|(t, f)| (t.to_owned(), target_cycles(&f)))
        .collect()
}

fn target_cycles(files: &[(&str, &syn::File, &Module)]) -> Vec<Cycle> {
    let (mut defs, mut tree) = (BTreeSet::new(), Tree::default());
    for (_, ast, _) in files {
        collect_def_macros(&ast.items, &mut defs);
    }
    for (_, ast, m) in files {
        tree.modules.entry((*m).clone()).or_default();
        Collect(&mut tree, &defs, (*m).clone()).visit_file(ast);
    }
    let mut refs = Refs(&tree, Vec::new(), "", BTreeMap::new());
    for (path, ast, m) in files {
        (refs.2, refs.1) = (path, (*m).clone());
        refs.visit_file(ast);
    }
    components(&refs.3)
}

fn punct(t: Option<&TokenTree>, ch: char) -> bool {
    matches!(t, Some(TokenTree::Punct(p)) if p.as_char() == ch)
}

fn item_kw(t: &TokenTree) -> bool {
    let kw = [
        "struct", "enum", "union", "trait", "type", "fn", "const", "static",
    ];
    matches!(t, TokenTree::Ident(id) if kw.contains(&id.to_string().as_str()))
}

/// Index `macro_rules!` names whose arms emit a top-level item from a metavariable.
fn collect_def_macros(items: &[Item], out: &mut BTreeSet<String>) {
    for item in items {
        match item {
            Item::Mod(m) => {
                if let Some((_, v)) = &m.content {
                    collect_def_macros(v, out);
                }
            }
            Item::Macro(m) => {
                let Some(id) = &m.ident else { continue };
                let emits = m.mac.tokens.clone().into_iter().any(|t| {
                    let TokenTree::Group(g) = t else { return false };
                    let bt: Vec<_> = g.stream().into_iter().collect();
                    bt.windows(2)
                        .any(|p| item_kw(&p[0]) && punct(Some(&p[1]), '$'))
                });
                if emits {
                    out.insert(id.to_string());
                }
            }
            _ => {}
        }
    }
}

/// Extract item names defined by a macro invocation at module level.
fn macro_defines(mac: &syn::Macro, defs: &BTreeSet<String>) -> Vec<String> {
    let skip = ["fn", "unsafe", "mut", "crate", "super", "self"];
    let ts: Vec<_> = mac.tokens.clone().into_iter().collect();
    let mut out = Vec::new();
    for w in ts.windows(2) {
        if let (k, TokenTree::Ident(n)) = (&w[0], &w[1]) {
            let s = n.to_string();
            if item_kw(k) && !skip.contains(&s.as_str()) {
                out.push(s);
            }
        }
    }
    let last = mac.path.segments.last();
    if out.is_empty() && last.is_some_and(|s| defs.contains(&s.ident.to_string())) {
        if let Some(i) = ts.iter().position(|t| matches!(t, TokenTree::Ident(_))) {
            let is_path = punct(ts.get(i + 1), ':') && punct(ts.get(i + 2), ':');
            if let (TokenTree::Ident(n), false) = (&ts[i], is_path) {
                out.push(n.to_string());
            }
        }
    }
    out
}

/// What one module declares and imports.
#[derive(Default)]
struct Names {
    defines: BTreeSet<String>,
    /// Imported name to the path it names, as written in this module.
    binds: BTreeMap<String, Vec<String>>,
    globs: Vec<Vec<String>>,
}

#[derive(Default)]
struct Tree {
    modules: BTreeMap<Module, Names>,
}

impl Tree {
    fn provides(
        &self,
        m: &[String],
        name: &str,
        mode: (bool, usize),
        seen: &mut BTreeSet<Module>,
    ) -> bool {
        let (am, hops) = mode;
        let Some(names) = (seen.insert(m.to_vec()))
            .then(|| self.modules.get(m))
            .flatten()
        else {
            return false;
        };
        let child = [m, &[name.to_owned()]].concat();
        let has_here = names.defines.contains(name) || names.binds.contains_key(name);
        if has_here || (am && self.modules.contains_key(&child)) {
            return true;
        }
        let Some(h) = hops.checked_sub(1) else {
            return false;
        };
        names.globs.iter().any(|g| {
            let Some(t) = self.absolute(m, g, true, h) else {
                return false;
            };
            self.provides(&t, name, (am, h), seen)
        })
    }

    fn via_glob(
        &self,
        scope: &[String],
        name: &str,
        opt: (bool, usize),
        vis: &BTreeSet<Module>,
    ) -> Option<Module> {
        self.modules.get(scope)?.globs.iter().find_map(|g| {
            let t = self.absolute(scope, g, true, opt.1)?;
            let mut seen = (!vis.contains(&t)).then(|| vis.clone())?;
            seen.insert(scope.to_vec());
            self.provides(&t, name, opt, &mut seen).then_some(t)
        })
    }

    /// `segs`, written in `scope`, as a path from the crate root; `None`
    /// when it names something outside the crate.
    fn absolute(&self, scope: &[String], segs: &[String], am: bool, hops: usize) -> Option<Module> {
        let (first, rest) = segs.split_first()?;
        match first.as_str() {
            "crate" | "$crate" => Some(rest.to_vec()),
            "self" => Some([scope, rest].concat()),
            "super" => {
                let ups = segs.iter().take_while(|s| *s == "super").count();
                Some([scope.get(..scope.len().checked_sub(ups)?)?, &segs[ups..]].concat())
            }
            "Self" => None,
            _ => {
                let child = [scope, std::slice::from_ref(first)].concat();
                if am && self.modules.contains_key(&child) {
                    return Some([scope, segs].concat());
                }
                let names = self.modules.get(scope)?;
                if let Some(bound) = names.binds.get(first) {
                    let t = self.absolute(scope, bound, true, hops.checked_sub(1)?)?;
                    return Some([t.as_slice(), rest].concat());
                }
                if names.defines.contains(first) {
                    return Some([scope, segs].concat());
                }
                let t =
                    self.via_glob(scope, first, (am, hops.checked_sub(1)?), &BTreeSet::new())?;
                Some([t.as_slice(), segs].concat())
            }
        }
    }

    /// The module that defines what `path` (from the crate root) names.
    fn defining(
        &self,
        path: &[String],
        am: bool,
        hops: usize,
        vis: &mut BTreeSet<Module>,
    ) -> Option<Module> {
        let mut m: Module = Vec::new();
        for (i, seg) in path.iter().enumerate() {
            let is_last = i + 1 == path.len();
            let next = [m.as_slice(), std::slice::from_ref(seg)].concat();
            if self.modules.contains_key(&next) && (am || !is_last) {
                m = next;
                continue;
            }
            let Some(names) = self.modules.get(&m) else {
                break;
            };
            if names.defines.contains(seg) {
                return Some(m);
            }
            let Some(h) = hops.checked_sub(1) else { break };
            if let Some(b) = names.binds.get(seg) {
                let Some(t) = self.absolute(&m, b, true, h) else {
                    return Some(m);
                };
                return self.defining(&[t.as_slice(), &path[i + 1..]].concat(), am, h, vis);
            }
            if let Some(t) = self.via_glob(&m, seg, (am || !is_last, h), vis) {
                vis.insert(m);
                return self.defining(&[t.as_slice(), &path[i..]].concat(), am, h, vis);
            }
            break;
        }
        am.then_some(m)
    }
}

/// Every `use` in `tree`, as `(path, bound name)`; a glob binds no name.
fn flatten(tree: &UseTree, prefix: &mut Vec<String>, out: &mut Vec<(Vec<String>, Option<String>)>) {
    match tree {
        UseTree::Path(p) => {
            prefix.push(p.ident.to_string());
            flatten(&p.tree, prefix, out);
            prefix.pop();
        }
        UseTree::Name(n) if n.ident == "self" => out.push((prefix.clone(), prefix.last().cloned())),
        UseTree::Name(n) => {
            let id = n.ident.to_string();
            out.push((
                [prefix.as_slice(), std::slice::from_ref(&id)].concat(),
                Some(id),
            ));
        }
        UseTree::Rename(r) => {
            let mut p = prefix.clone();
            if r.ident != "self" {
                p.push(r.ident.to_string());
            }
            out.push((p, Some(r.rename.to_string())));
        }
        UseTree::Glob(_) => out.push((prefix.clone(), None)),
        UseTree::Group(g) => g.items.iter().for_each(|t| flatten(t, prefix, out)),
    }
}

fn uses(item: &syn::ItemUse) -> Vec<(Vec<String>, Option<String>)> {
    let mut out = Vec::new();
    flatten(&item.tree, &mut Vec::new(), &mut out);
    out
}

/// Phase one: every module, what it defines and what it imports.
struct Collect<'a>(&'a mut Tree, &'a BTreeSet<String>, Module);

impl Collect<'_> {
    fn define(&mut self, name: String) {
        let entry = self.0.modules.entry(self.2.clone()).or_default();
        entry.defines.insert(name);
    }
}

impl<'ast> Visit<'ast> for Collect<'_> {
    fn visit_item(&mut self, item: &'ast Item) {
        match item {
            Item::Mod(m) => {
                let mut child = self.2.clone();
                child.push(m.ident.to_string().trim_start_matches("r#").to_owned());
                self.0.modules.entry(child.clone()).or_default();
                if m.content.is_some() {
                    let parent = std::mem::replace(&mut self.2, child);
                    visit::visit_item(self, item);
                    self.2 = parent;
                }
                return;
            }
            Item::Use(item) => {
                let names = self.0.modules.entry(self.2.clone()).or_default();
                for (path, bound) in uses(item) {
                    match bound {
                        Some(n) => drop(names.binds.insert(n, path)),
                        None => names.globs.push(path),
                    }
                }
                return;
            }
            Item::Fn(i) => self.define(i.sig.ident.to_string()),
            Item::Struct(i) => self.define(i.ident.to_string()),
            Item::Enum(i) => self.define(i.ident.to_string()),
            Item::Union(i) => self.define(i.ident.to_string()),
            Item::Trait(i) => self.define(i.ident.to_string()),
            Item::TraitAlias(i) => self.define(i.ident.to_string()),
            Item::Type(i) => self.define(i.ident.to_string()),
            Item::Const(i) => self.define(i.ident.to_string()),
            Item::Static(i) => self.define(i.ident.to_string()),
            Item::Macro(i) => match &i.ident {
                Some(id) => self.define(id.to_string()),
                None => {
                    for name in macro_defines(&i.mac, self.1) {
                        self.define(name);
                    }
                }
            },
            _ => {}
        }
        visit::visit_item(self, item);
    }

    fn visit_block(&mut self, _: &'ast syn::Block) {}
}

/// Phase two: every reference, resolved to its definer and lifted.
struct Refs<'a>(&'a Tree, Module, &'a str, BTreeMap<Edge, String>);

impl Refs<'_> {
    fn reference(&mut self, segs: &[String], from_use: bool) {
        let am = from_use || segs.len() > 1;
        let Some(path) = self.0.absolute(&self.1, segs, am, HOPS) else {
            return;
        };
        let Some(def) = self.0.defining(&path, am, HOPS, &mut BTreeSet::new()) else {
            return;
        };
        let zip = self.1.iter().zip(&def);
        let shared = zip.take_while(|(a, b)| a == b).count();
        if shared < self.1.len() && shared < def.len() {
            let edge = (self.1[..=shared].to_vec(), def[..=shared].to_vec());
            let witness = || format!("{}: {}", self.2, segs.join("::"));
            self.3.entry(edge).or_insert_with(witness);
        }
    }

    /// `crate::`, `super::`, `self::`, and macro-body paths no parser saw.
    fn tokens(&mut self, tokens: TokenStream, in_inv: bool) {
        let ts: Vec<_> = tokens.into_iter().collect();
        let mut i = 0;
        while i < ts.len() {
            match &ts[i] {
                TokenTree::Group(g) => self.tokens(g.stream(), in_inv),
                TokenTree::Punct(p) if p.as_char() == '$' => {
                    if matches!(ts.get(i + 1), Some(TokenTree::Ident(id)) if id == "crate") {
                        i += 1;
                        let path = path_at(&ts, i);
                        i += 3 * path.len().saturating_sub(1);
                        self.reference(&path, false);
                    }
                }
                TokenTree::Ident(id)
                    if in_inv || ["crate", "super", "self"].contains(&id.to_string().as_str()) =>
                {
                    let path = path_at(&ts, i);
                    i += 3 * path.len().saturating_sub(1);
                    let field = punct(ts.get(i + 1), ':') && !punct(ts.get(i + 2), ':');
                    if path.len() > 1 || (in_inv && !field) {
                        self.reference(&path, false);
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }
}

/// The `a :: b :: c` path starting at `tokens[start]`, as its segments.
fn path_at(tokens: &[TokenTree], start: usize) -> Vec<String> {
    let (mut out, mut i) = (Vec::new(), start);
    while let Some(TokenTree::Ident(ident)) = tokens.get(i) {
        out.push(ident.to_string());
        if punct(tokens.get(i + 1), ':') && punct(tokens.get(i + 2), ':') {
            i += 3;
        } else {
            break;
        }
    }
    out
}

impl<'ast> Visit<'ast> for Refs<'_> {
    fn visit_attribute(&mut self, _: &'ast syn::Attribute) {}

    fn visit_item(&mut self, item: &'ast Item) {
        match item {
            Item::Mod(m) if m.content.is_some() => {
                let mut child = self.1.clone();
                child.push(m.ident.to_string().trim_start_matches("r#").to_owned());
                let parent = std::mem::replace(&mut self.1, child);
                visit::visit_item(self, item);
                self.1 = parent;
            }
            Item::Mod(_) => {}
            Item::Use(item) => uses(item).iter().for_each(|(p, _)| self.reference(p, true)),
            Item::Macro(i) if i.ident.is_some() => self.tokens(i.mac.tokens.clone(), false),
            _ => visit::visit_item(self, item),
        }
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        if !path.segments.is_empty() && path.leading_colon.is_none() {
            let segs: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
            self.reference(&segs, false);
        }
        visit::visit_path(self, path);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.tokens(mac.tokens.clone(), true);
        visit::visit_macro(self, mac);
    }
}

/// Strongly connected components of more than one module, with the edges
/// inside each: modules that reach each other.
fn components(edges: &BTreeMap<Edge, String>) -> Vec<Cycle> {
    let mut next: BTreeMap<&Module, Vec<&Module>> = BTreeMap::new();
    for (a, b) in edges.keys() {
        next.entry(a).or_default().push(b);
    }
    let mut reach: BTreeMap<&Module, BTreeSet<&Module>> = BTreeMap::new();
    for &s in next.keys() {
        let (mut seen, mut todo) = (BTreeSet::new(), vec![s]);
        while let Some(m) = todo.pop() {
            if let Some(ts) = next.get(m) {
                todo.extend(ts.iter().copied().filter(|t| seen.insert(*t)));
            }
        }
        reach.insert(s, seen);
    }
    let back = |to: &Module, from: &Module| reach.get(to).is_some_and(|r| r.contains(from));
    let mut found: BTreeSet<Vec<&Module>> = BTreeSet::new();
    for (m, s) in &reach {
        if s.contains(m) {
            found.insert(s.iter().copied().filter(|t| back(t, m)).collect());
        }
    }
    found
        .into_iter()
        .map(|members| {
            let ce = edges
                .iter()
                .filter(|((a, b), _)| members.contains(&a) && members.contains(&b));
            Cycle {
                edges: ce.map(|(e, w)| (e.clone(), w.clone())).collect(),
                modules: members.into_iter().cloned().collect(),
            }
        })
        .collect()
}
