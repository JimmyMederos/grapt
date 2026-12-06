//! LAW-05: production code must be reachable from a shipped binary.
//!
//! Starting from `fn main` of each shipped binary, liveness flows through
//! every identifier a live item names, resolved by name within the naming
//! crate and its normal dependencies. A trait impl is live once its type
//! and trait are; an inherent method once it is named and its type is live. Matching by name over-approximates liveness, so anything
//! reported is named by no live production code, only by tests or by other
//! dead code. Also reported: crates outside the shipped binaries' dependency
//! closure and `src/` files no target compiles. `const _` compile-time assertions
//! are not roots: checking a type at compile time does not ship it.

use std::collections::{BTreeSet, HashMap};

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::ToTokens;
use syn::visit::{self, Visit};
use syn::{ImplItem, Item, Type, UseTree};

use super::ledger::Inventory;
use super::line_weight::doc_attribute_len;
use super::source_tree::{MemberCrate, Role, Workspace};

pub(crate) const LEDGER: &str =
    "crates/grapt-types/tests/structural_laws/reachability-ratchet.json";
pub(crate) const COMMENT: &str = "Shrink-only production items named by no live code reachable from a shipped binary's fn main, crates outside the shipped dependency closure, and src/ files no target compiles. Delete or wire an entry and remove it; never add one.";
/// The shipped binaries as `(package, binary)`. The release packager's own
/// list, `SHIPPED` in `scripts/release/shipped.py`, must name the same set.
pub(crate) const SHIPPED: [(&str, &str); 2] =
    [("grapt-app", "grapt"), ("grapt-release", "grapt-migrate")];
pub(crate) const REMEDY: &str =
    "wire it into shipped code or delete it; GRAPT_LAW_EXPLAIN=<label> shows why";
pub(crate) const PACKAGER: &str = "scripts/release/shipped.py";

/// `(package, bin)` pairs in the packager's `SHIPPED` table, in order.
pub(crate) fn packaged(source: &str) -> Vec<(String, String)> {
    let table = source
        .split_once("SHIPPED:")
        .and_then(|(_, rest)| rest.split_once("\n}\n"))
        .map_or("", |(table, _)| table);
    let value = |line: &str, key: &str| {
        let rest = line.trim().strip_prefix(&format!("\"{key}\": \""))?;
        rest.split_once('"').map(|(value, _)| value.to_owned())
    };
    let mut out = Vec::new();
    let mut package = None;
    for line in table.lines() {
        if let Some(name) = value(line, "package") {
            package = Some(name);
        } else if let (Some(bin), Some(name)) = (value(line, "bin"), package.take()) {
            out.push((name, bin));
        }
    }
    out
}

#[derive(Default)]
struct Refs {
    idents: BTreeSet<String>,
    /// Words of string literals inside attributes, which may name an item
    /// (`default = "path::to_fn"`) or a module (`#[serde(with = "module")]`).
    attribute_words: BTreeSet<String>,
}

struct Node {
    krate: usize,
    file: String,
    /// Names other items use to reach this one.
    names: Vec<String>,
    /// Enclosing module names, reachable through attribute words.
    modules: Vec<String>,
    label: String,
    refs: Refs,
    /// For a trait impl: names that must all be live first.
    guard: Option<Vec<String>>,
    /// For an inherent impl item: its `Self` type, which must be live too.
    owner: Option<String>,
    root: bool,
    reported: bool,
}

impl Node {
    /// Drops references that are only a local binding or a field name.
    fn shadow(&mut self, locals: &BTreeSet<String>) {
        self.refs.idents.retain(|ident| !locals.contains(ident));
    }
}

/// Names that are only local bindings or field names in an item: a local
/// `parse` or a field `len` names no function. A binding still counts when
/// the item also calls the name (`parse(..)`, `x.parse()`, `a::parse`); a
/// field name still counts when the item also uses it as a value
/// (`.and_then(parse)`).
#[derive(Default)]
struct Locals {
    bindings: BTreeSet<String>,
    fields: BTreeSet<String>,
    values: BTreeSet<String>,
    called: BTreeSet<String>,
}

fn locals(visit: impl FnOnce(&mut Locals)) -> BTreeSet<String> {
    let mut found = Locals::default();
    visit(&mut found);
    let Locals {
        mut bindings,
        mut fields,
        values,
        called,
    } = found;
    bindings.retain(|name| !called.contains(name));
    fields.retain(|name| !called.contains(name) && !values.contains(name));
    bindings.extend(fields);
    bindings
}

fn segment_names(path: &syn::Path) -> impl Iterator<Item = String> + '_ {
    path.segments.iter().map(|s| unraw(&s.ident.to_string()))
}

impl<'ast> Visit<'ast> for Locals {
    fn visit_pat_ident(&mut self, pat: &'ast syn::PatIdent) {
        // `MAX => ..` and `Empty => ..` parse as bindings but name a const
        // or a variant; only a snake_case name is a fresh binding.
        let name = unraw(&pat.ident.to_string());
        if name.starts_with(|c: char| c.is_lowercase() || c == '_') {
            self.bindings.insert(name);
        }
        visit::visit_pat_ident(self, pat);
    }

    fn visit_field(&mut self, field: &'ast syn::Field) {
        if let Some(ident) = &field.ident {
            self.fields.insert(unraw(&ident.to_string()));
        }
        visit::visit_field(self, field);
    }

    fn visit_member(&mut self, member: &'ast syn::Member) {
        if let syn::Member::Named(ident) = member {
            self.fields.insert(unraw(&ident.to_string()));
        }
    }

    fn visit_expr_path(&mut self, path: &'ast syn::ExprPath) {
        self.values.extend(segment_names(&path.path));
        visit::visit_expr_path(self, path);
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let syn::Expr::Path(path) = &*call.func {
            self.called.extend(segment_names(&path.path));
        }
        visit::visit_expr_call(self, call);
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        self.called.insert(unraw(&call.method.to_string()));
        visit::visit_expr_method_call(self, call);
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        if path.segments.len() > 1 {
            self.called.extend(segment_names(path));
        }
        visit::visit_path(self, path);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        // Macro arguments may call anything; keep every name they mention.
        let mut refs = Refs::default();
        identifiers(mac.tokens.clone(), false, &mut refs);
        self.called.extend(refs.idents);
        visit::visit_macro(self, mac);
    }
}

struct Graph {
    nodes: Vec<Node>,
    scopes: Vec<u64>,
    /// Crate- and file-level findings that need no propagation.
    fixed: Inventory,
}

fn graph(workspace: &Workspace, shipped: &[(&str, &str)]) -> Result<Graph, String> {
    let scopes = dependency_scopes(workspace)?;
    let mut closure = 0;
    let mut roots = Vec::new();
    for (package, bin) in shipped {
        let member = workspace.crates.iter().position(|c| c.name == *package);
        let found = member.and_then(|i| {
            let root = workspace.crates[i]
                .bins
                .iter()
                .find(|(name, _)| name == bin)?;
            Some((i, root.1.clone()))
        });
        let (member, root) = found
            .ok_or_else(|| format!("shipped binary {bin} is not a {package} binary target"))?;
        closure |= scopes[member];
        roots.push(root);
    }
    let mut fixed = Inventory::new();
    let mut nodes = Vec::new();
    for (index, member) in workspace.crates.iter().enumerate() {
        for orphan in &member.orphans {
            fixed
                .entry(orphan.clone())
                .or_default()
                .insert("file no target compiles".to_owned(), 1);
        }
        if closure & (1 << index) == 0 {
            fixed
                .entry(member.dir.clone())
                .or_default()
                .insert("crate outside the shipped dependency closure".to_owned(), 1);
            continue;
        }
        collect_crate(index, member, &roots, &mut nodes);
    }
    Ok(Graph {
        nodes,
        scopes,
        fixed,
    })
}

pub(crate) fn inventory(
    workspace: &Workspace,
    shipped: &[(&str, &str)],
) -> Result<Inventory, String> {
    let Graph {
        nodes,
        scopes,
        mut fixed,
    } = graph(workspace, shipped)?;
    let reached = propagate(&nodes, &scopes);
    for (node, by) in nodes.iter().zip(reached) {
        if node.reported && by.is_none() {
            *fixed
                .entry(node.file.clone())
                .or_default()
                .entry(node.label.clone())
                .or_default() += 1;
        }
    }
    Ok(fixed)
}

/// For every item whose label contains `needle`: the chain of items that
/// makes it live, back to a root, or that it is dead.
pub(crate) fn explain(workspace: &Workspace, needle: &str) -> Result<Vec<String>, String> {
    let Graph { nodes, scopes, .. } = graph(workspace, &SHIPPED)?;
    let reached = propagate(&nodes, &scopes);
    let mut out = Vec::new();
    for (index, node) in nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| n.label.contains(needle))
    {
        let mut chain = vec![format!("{} {}", node.file, node.label)];
        let mut at = reached[index];
        while let Some(Reach::By(from)) = at {
            chain.push(format!("{} {}", nodes[from].file, nodes[from].label));
            at = reached[from];
        }
        if at.is_none() {
            chain.push("dead".to_owned());
        }
        out.push(chain.join("\n    <- "));
    }
    Ok(out)
}

/// Bit `j` of entry `i` is set when crate `i` can name crate `j`'s items.
fn dependency_scopes(workspace: &Workspace) -> Result<Vec<u64>, String> {
    if workspace.crates.len() > 64 {
        return Err("reachability supports at most 64 workspace members".to_owned());
    }
    let index: HashMap<&str, usize> = workspace
        .crates
        .iter()
        .enumerate()
        .map(|(i, c)| (c.name.as_str(), i))
        .collect();
    let mut scopes: Vec<u64> = (0..workspace.crates.len()).map(|i| 1 << i).collect();
    loop {
        let mut changed = false;
        for (i, member) in workspace.crates.iter().enumerate() {
            for dep in &member.dependencies {
                let j = index[dep.as_str()];
                let widened = scopes[i] | scopes[j];
                changed |= widened != scopes[i];
                scopes[i] = widened;
            }
        }
        if !changed {
            return Ok(scopes);
        }
    }
}

#[derive(Clone, Copy)]
enum Reach {
    Root,
    By(usize),
}

fn index_by<'a>(
    nodes: &'a [Node],
    keys: impl Fn(&'a Node) -> &'a [String],
) -> HashMap<&'a str, Vec<usize>> {
    let mut out: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, node) in nodes.iter().enumerate() {
        for key in keys(node) {
            out.entry(key.as_str()).or_default().push(index);
        }
    }
    out
}

fn propagate(nodes: &[Node], scopes: &[u64]) -> Vec<Option<Reach>> {
    let by_name = index_by(nodes, |n| &n.names);
    let by_module = index_by(nodes, |n| &n.modules);
    let visible = |from: usize, to: usize| scopes[nodes[from].krate] & (1 << nodes[to].krate) != 0;
    let mut reached: Vec<Option<Reach>> = nodes
        .iter()
        .map(|n| n.root.then_some(Reach::Root))
        .collect();
    // Named by live code but waiting on its `Self` type.
    let mut named: Vec<Option<usize>> = vec![None; nodes.len()];
    let mut queue: Vec<usize> = (0..nodes.len()).filter(|&i| nodes[i].root).collect();
    // A required name is met by a visible live item, or vacuously when no
    // visible item has that name (a foreign trait or type).
    let met = |reached: &[Option<Reach>], at: usize, name: &str| -> Option<Option<usize>> {
        let candidates = by_name.get(name).map_or(&[][..], Vec::as_slice);
        match candidates
            .iter()
            .find(|&&m| reached[m].is_some() && visible(at, m))
        {
            Some(&m) => Some(Some(m)),
            None if !candidates.iter().any(|&m| visible(at, m)) => Some(None),
            None => None,
        }
    };
    loop {
        while let Some(index) = queue.pop() {
            let refs = &nodes[index].refs;
            let words = refs.idents.iter().chain(&refs.attribute_words);
            let targets = words
                .flat_map(|name| by_name.get(name.as_str()).into_iter().flatten())
                .chain(
                    refs.attribute_words
                        .iter()
                        .flat_map(|w| by_module.get(w.as_str()).into_iter().flatten()),
                );
            for &target in targets {
                if reached[target].is_some()
                    || nodes[target].guard.is_some()
                    || !visible(index, target)
                {
                    continue;
                }
                if nodes[target].owner.is_some() {
                    named[target].get_or_insert(index);
                } else {
                    reached[target] = Some(Reach::By(index));
                    queue.push(target);
                }
            }
        }
        for (index, node) in nodes.iter().enumerate() {
            if reached[index].is_some() {
                continue;
            }
            let by = match (&node.guard, &node.owner, named[index]) {
                (Some(guard), _, _) => {
                    let found: Option<Vec<Option<usize>>> = guard
                        .iter()
                        .map(|name| met(&reached, index, name))
                        .collect();
                    found.map(|w| {
                        w.into_iter()
                            .flatten()
                            .next()
                            .map_or(Reach::Root, Reach::By)
                    })
                }
                (None, Some(owner), Some(by)) => met(&reached, index, owner).map(|_| Reach::By(by)),
                _ => None,
            };
            if by.is_some() {
                reached[index] = by;
                queue.push(index);
            }
        }
        if queue.is_empty() {
            return reached;
        }
    }
}

fn collect_crate(
    krate: usize,
    member: &MemberCrate,
    shipped_roots: &[String],
    nodes: &mut Vec<Node>,
) {
    for file in member.files.iter().filter(|f| f.role == Role::Production) {
        let Some(ast) = &file.production else {
            continue;
        };
        let main_root = member
            .bins
            .iter()
            .any(|(_, root)| *root == file.path)
            .then(|| shipped_roots.contains(&file.path));
        let modules = file_module(&file.path).into_iter().collect();
        let mut sink = Sink {
            krate,
            file: &file.path,
            modules,
            nodes,
        };
        sink.items(&ast.items, "", main_root);
    }
}

/// `a/b.rs` and `a/b/mod.rs` are module `b`; crate roots have no name.
fn file_module(path: &str) -> Option<String> {
    let mut parts = path.rsplit('/');
    let file = parts.next()?.strip_suffix(".rs")?;
    match file {
        "mod" => parts.next().map(str::to_owned),
        "lib" | "main" => None,
        other => Some(other.to_owned()),
    }
}

struct Sink<'a> {
    krate: usize,
    file: &'a str,
    modules: Vec<String>,
    nodes: &'a mut Vec<Node>,
}

impl Sink<'_> {
    fn push(&mut self, names: Vec<String>, label: String, tokens: TokenStream) -> &mut Node {
        let mut refs = Refs::default();
        identifiers(tokens, false, &mut refs);
        let index = self.nodes.len();
        self.nodes.push(Node {
            krate: self.krate,
            file: self.file.to_owned(),
            names,
            modules: self.modules.clone(),
            label,
            refs,
            guard: None,
            owner: None,
            root: false,
            reported: true,
        });
        &mut self.nodes[index]
    }

    /// `main_root` is `Some(shipped)` in a binary's root file.
    fn items(&mut self, items: &[Item], scope: &str, main_root: Option<bool>) {
        for item in items {
            self.item(item, scope, main_root);
        }
    }

    fn item(&mut self, item: &Item, scope: &str, main_root: Option<bool>) {
        let tokens = item.to_token_stream();
        let (kind, ident) = match item {
            Item::Fn(i) => ("fn", &i.sig.ident),
            Item::Struct(i) => ("struct", &i.ident),
            Item::Enum(i) => ("enum", &i.ident),
            Item::Union(i) => ("union", &i.ident),
            Item::Trait(i) => ("trait", &i.ident),
            Item::TraitAlias(i) => ("trait", &i.ident),
            Item::Type(i) => ("type", &i.ident),
            Item::Const(i) if i.ident == "_" => return,
            Item::Const(i) => ("const", &i.ident),
            Item::Static(i) => ("static", &i.ident),
            Item::Macro(i) => match &i.ident {
                Some(ident) => ("macro", ident),
                None => return self.invocation(tokens, &format!("{scope}macro invocation")),
            },
            Item::Verbatim(_) => {
                return self.invocation(tokens, &format!("{scope}macro invocation"))
            }
            Item::Mod(module) => {
                if let Some((_, inner)) = &module.content {
                    self.modules.push(module.ident.to_string());
                    self.items(inner, &format!("{scope}mod {}::", module.ident), None);
                    self.modules.pop();
                }
                return;
            }
            Item::Impl(block) => return self.impl_block(block, scope),
            Item::Use(using) => return self.renames(&using.tree),
            Item::ForeignMod(block) => {
                for foreign in &block.items {
                    self.invocation(foreign.to_token_stream(), &format!("{scope}extern block"));
                }
                return;
            }
            _ => return,
        };
        let name = unraw(&ident.to_string());
        let label = format!("{scope}{kind} {name}");
        let entry = main_root.filter(|_| kind == "fn" && name == "main" && scope.is_empty());
        // Nothing calls an entry point by name (`#[tokio::main]` is an ident).
        let names = if entry.is_some() {
            Vec::new()
        } else {
            vec![name]
        };
        let exported = has_attr(item, &["no_mangle", "export_name"]);
        let node = self.push(names, label, tokens);
        node.root = entry == Some(true) || exported;
        node.shadow(&locals(|l| l.visit_item(item)));
    }

    /// Generated items: the names introduced after an item keyword, or any
    /// identifier when the invocation shows none.
    fn invocation(&mut self, tokens: TokenStream, label: &str) {
        let mut names = BTreeSet::new();
        declared_names(tokens.clone(), &mut names);
        if names.is_empty() {
            let mut refs = Refs::default();
            identifiers(tokens.clone(), false, &mut refs);
            names = refs.idents;
        }
        self.push(names.into_iter().collect(), label.to_owned(), tokens);
    }

    fn impl_block(&mut self, block: &syn::ItemImpl, scope: &str) {
        let self_ty = normalized(&block.self_ty);
        let Some((_, trait_path, _)) = &block.trait_ else {
            let (generics, ty) = (&block.generics, &block.self_ty);
            let header = quote::quote!(#generics #ty);
            for item in &block.items {
                let mut tokens = item.to_token_stream();
                tokens.extend(header.clone());
                let (kind, name) = match item {
                    ImplItem::Fn(f) => ("fn", &f.sig.ident),
                    ImplItem::Const(c) => ("const", &c.ident),
                    ImplItem::Type(t) => ("type", &t.ident),
                    _ => {
                        self.invocation(
                            tokens,
                            &format!("{scope}impl {self_ty}::macro invocation"),
                        );
                        continue;
                    }
                };
                let name = unraw(&name.to_string());
                let label = format!("{scope}impl {self_ty}::{kind} {name}");
                let node = self.push(vec![name], label, tokens);
                node.owner = primary_ident(&block.self_ty);
                node.shadow(&locals(|l| l.visit_impl_item(item)));
            }
            return;
        };
        let trait_name = trait_path.segments.last().map(|s| s.ident.to_string());
        let guard = trait_name
            .into_iter()
            .chain(primary_ident(&block.self_ty))
            .collect();
        let label = format!("{scope}impl {} for {self_ty}", normalized(trait_path));
        let node = self.push(Vec::new(), label, block.to_token_stream());
        node.guard = Some(guard);
        node.shadow(&locals(|l| l.visit_item_impl(block)));
    }

    /// `use a::b as c;` makes `c` a second name for `b`.
    fn renames(&mut self, tree: &UseTree) {
        match tree {
            UseTree::Path(path) => self.renames(&path.tree),
            UseTree::Group(group) => group.items.iter().for_each(|t| self.renames(t)),
            UseTree::Rename(rename) if rename.rename != "_" => {
                let names = vec![unraw(&rename.rename.to_string())];
                let label = format!("use as {}", rename.rename);
                self.push(names, label, rename.ident.to_token_stream())
                    .reported = false;
            }
            _ => {}
        }
    }
}

fn unraw(ident: &str) -> String {
    ident.trim_start_matches("r#").to_owned()
}

/// Identifiers that follow an item keyword anywhere in `tokens`.
fn declared_names(tokens: TokenStream, out: &mut BTreeSet<String>) {
    const KEYWORDS: [&str; 9] = [
        "struct", "enum", "union", "type", "fn", "const", "static", "trait", "mod",
    ];
    let mut after_keyword = false;
    for token in tokens {
        match &token {
            TokenTree::Ident(ident) => {
                let text = ident.to_string();
                if after_keyword && text != "_" {
                    out.insert(unraw(&text));
                }
                after_keyword = KEYWORDS.contains(&text.as_str());
            }
            TokenTree::Group(group) => {
                declared_names(group.stream(), out);
                after_keyword = false;
            }
            TokenTree::Punct(_) | TokenTree::Literal(_) => after_keyword = false,
        }
    }
}

fn has_attr(item: &Item, names: &[&str]) -> bool {
    super::test_code::item_attrs(item)
        .iter()
        .any(|attr| names.iter().any(|name| attr.path().is_ident(name)))
}

fn normalized(tokens: &impl ToTokens) -> String {
    tokens.to_token_stream().to_string()
}

fn primary_ident(ty: &Type) -> Option<String> {
    match ty {
        Type::Path(path) => path.path.segments.last().map(|s| s.ident.to_string()),
        Type::Reference(reference) => primary_ident(&reference.elem),
        Type::Paren(inner) => primary_ident(&inner.elem),
        Type::Group(inner) => primary_ident(&inner.elem),
        _ => None,
    }
}

/// Attribute keys whose string value names code (serde and friends).
const PATH_KEYS: [&str; 9] = [
    "with",
    "default",
    "serialize_with",
    "deserialize_with",
    "skip_serializing_if",
    "from",
    "try_from",
    "into",
    "remote",
];

/// Every identifier in `tokens`, skipping doc comments, plus identifiers a
/// string literal names: inline format arguments (`"{LIMIT}"`, `"{x:?}"`)
/// and, under a code-naming attribute key, every word
/// (`#[serde(with = "module")]`, `default = "path::to_fn"`).
fn identifiers(tokens: TokenStream, in_attribute: bool, out: &mut Refs) {
    let tokens: Vec<TokenTree> = tokens.into_iter().collect();
    let mut index = 0;
    while index < tokens.len() {
        if let Some(skip) = doc_attribute_len(&tokens[index..]) {
            index += skip;
            continue;
        }
        match &tokens[index] {
            TokenTree::Ident(ident) => {
                out.idents.insert(unraw(&ident.to_string()));
            }
            TokenTree::Group(group) => {
                let attribute = group.delimiter() == Delimiter::Bracket
                    && index.checked_sub(1).is_some_and(|i| {
                        matches!(&tokens[i], TokenTree::Punct(p) if p.as_char() == '#' || p.as_char() == '!')
                    });
                identifiers(group.stream(), in_attribute || attribute, out);
            }
            TokenTree::Literal(literal) if !in_attribute => {
                format_arguments(&literal.to_string(), &mut out.idents);
            }
            TokenTree::Literal(literal) if binds_path(&tokens[..index]) => {
                let text = literal.to_string();
                out.attribute_words.extend(
                    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
                        .filter(|word| {
                            word.chars()
                                .next()
                                .is_some_and(|c| c.is_alphabetic() || c == '_')
                        })
                        .map(str::to_owned),
                );
            }
            _ => {}
        }
        index += 1;
    }
}

/// Identifiers captured inline by a format string: `{name}` or `{name:..}`.
fn format_arguments(literal: &str, out: &mut BTreeSet<String>) {
    for piece in literal.split('{').skip(1) {
        let name: String = piece
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        let next = piece[name.len()..].chars().next();
        let starts_ident = name
            .chars()
            .next()
            .is_some_and(|c| c.is_alphabetic() || c == '_');
        if starts_ident && matches!(next, Some('}' | ':')) {
            out.insert(name);
        }
    }
}

/// Whether the tokens before a literal end in `<path key> =`.
fn binds_path(before: &[TokenTree]) -> bool {
    match before {
        [.., TokenTree::Ident(key), TokenTree::Punct(eq)] => {
            eq.as_char() == '=' && PATH_KEYS.iter().any(|k| key == k)
        }
        _ => false,
    }
}
