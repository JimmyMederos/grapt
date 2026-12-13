//! LAW-08: no new god files, god structs or mega-enums in production code,
//! and no scatter of micro files to dodge them.
//!
//! - A production file above `FILE_LINES` weighed production lines (tokens
//!   other than doc comments, test-only items removed).
//! - A struct above `STRUCT_FIELDS` fields, or an enum above `ENUM_VARIANTS`
//!   variants, written in code or in a macro body (`closed_object!`,
//!   `macro_rules!` templates).
//! - Per crate, the number of production files of `1..=MICRO_LINES` lines:
//!   shredding a large file into stubs raises it and is refused.
//!
//! Each recorded one may only shrink; a new one is refused. Items are named
//! by their path inside the file (modules, impls, traits, fns, any `#[cfg]`),
//! and two items that would share a name fail the census rather than hide.

use proc_macro2::{Delimiter, Spacing, TokenStream, TokenTree};
use quote::ToTokens;
use syn::visit::{self, Visit};
use syn::{Attribute, Fields, Item};

use super::ledger::{Counts, Inventory};
use super::source_tree::Workspace;

pub(crate) const FILE_LEDGER: &str =
    "crates/grapt-types/tests/structural_laws/god-file-ratchet.json";
pub(crate) const STRUCT_LEDGER: &str =
    "crates/grapt-types/tests/structural_laws/god-struct-ratchet.json";
pub(crate) const ENUM_LEDGER: &str =
    "crates/grapt-types/tests/structural_laws/mega-enum-ratchet.json";
pub(crate) const MICRO_LEDGER: &str =
    "crates/grapt-types/tests/structural_laws/micro-file-ratchet.json";
pub(crate) const FILE_COMMENT: &str = "Shrink-only weighed production lines of each production file above 700. Lower an entry as the file shrinks and remove it at or below 700; never add or raise one.";
pub(crate) const STRUCT_COMMENT: &str = "Shrink-only field counts of production structs above 25 fields. Lower an entry as fields move into parts that own their behaviour and remove it at or below 25; never add or raise one.";
pub(crate) const ENUM_COMMENT: &str = "Shrink-only variant counts of production enums above 60 variants. Lower an entry as repeated variants collapse into structured fields and remove it at or below 60; never add or raise one.";
pub(crate) const MICRO_COMMENT: &str = "Shrink-only count per crate of production files with 1 to 25 weighed lines. Lower an entry as stubs merge into the module they serve; never add or raise one.";
pub(crate) const FILE_REMEDY: &str = "split the file along a single responsibility, or shrink it, before it passes 700 lines; never scatter it into stub files";
pub(crate) const STRUCT_REMEDY: &str = "extract a part that owns behaviour and invariants (its own methods, its own checks); never a pass-through wrapper bag (UiPartA/UiPartB) that only moves fields";
pub(crate) const ENUM_REMEDY: &str = "collapse repeated IO/operation variants into structured fields (e.g. Io { op, path, source }); never slice one mega-enum into several smaller enums";
pub(crate) const MICRO_REMEDY: &str =
    "keep small pieces in the module they serve instead of a new stub file";
pub(crate) const FILE_LINES: usize = 700;
pub(crate) const STRUCT_FIELDS: usize = 25;
pub(crate) const ENUM_VARIANTS: usize = 60;
pub(crate) const MICRO_LINES: usize = 25;
const LINES_KEY: &str = "production lines";
const MICRO_KEY: &str = "files of 1 to 25 production lines";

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

/// Per crate, how many production files hold `1..=MICRO_LINES` lines.
pub(crate) fn micro_files(workspace: &Workspace) -> Inventory {
    let mut out = Inventory::new();
    for member in &workspace.crates {
        let micro = member
            .files
            .iter()
            .filter(|f| f.production.is_some())
            .filter(|f| (1..=MICRO_LINES).contains(&(f.code_lines - f.test_lines)))
            .count();
        if micro > 0 {
            out.insert(
                member.name.clone(),
                Counts::from([(MICRO_KEY.to_owned(), micro)]),
            );
        }
    }
    out
}

/// Every production struct and enum above its bound, as `(structs, enums)`;
/// an error names items whose names collide within one file.
pub(crate) fn items(workspace: &Workspace) -> Result<(Inventory, Inventory), String> {
    let (mut structs, mut enums) = (Inventory::new(), Inventory::new());
    let mut collisions = Vec::new();
    for file in workspace.crates.iter().flat_map(|c| &c.files) {
        let Some(ast) = &file.production else {
            continue;
        };
        let mut census = Census::default();
        census.visit_file(ast);
        collisions.extend(
            census
                .collisions
                .iter()
                .map(|key| format!("{}: two items named {key}", file.path)),
        );
        for (into, found) in [(&mut structs, census.structs), (&mut enums, census.enums)] {
            if !found.is_empty() {
                into.insert(file.path.clone(), found);
            }
        }
    }
    if collisions.is_empty() {
        Ok((structs, enums))
    } else {
        Err(collisions.join("\n"))
    }
}

#[derive(Default)]
struct Census {
    /// Modules, impls, traits and fns enclosing the item being visited.
    scope: Vec<String>,
    structs: Counts,
    enums: Counts,
    collisions: Vec<String>,
}

#[derive(Clone, Copy)]
enum Kind {
    Struct,
    Union,
    Enum,
}

impl Census {
    fn record(&mut self, kind: Kind, name: &str, attrs: &[Attribute], count: usize) {
        let (word, bound) = match kind {
            Kind::Struct => ("struct", STRUCT_FIELDS),
            Kind::Union => ("union", STRUCT_FIELDS),
            Kind::Enum => ("enum", ENUM_VARIANTS),
        };
        if count <= bound {
            return;
        }
        let mut path = self.scope.clone();
        path.push(name.to_owned());
        let mut key = format!("{word} {}", path.join("::"));
        for attr in attrs.iter().filter(|a| a.path().is_ident("cfg")) {
            key.push_str(&format!(" [{}]", compact(&attr.meta.to_token_stream())));
        }
        let into = match kind {
            Kind::Struct | Kind::Union => &mut self.structs,
            Kind::Enum => &mut self.enums,
        };
        if into.insert(key.clone(), count).is_some() {
            self.collisions.push(key);
        }
    }

    fn scoped(&mut self, name: String, visit: impl FnOnce(&mut Self)) {
        self.scope.push(name);
        visit(self);
        self.scope.pop();
    }

    /// Structs and enums written inside a macro's tokens.
    fn in_macro(&mut self, name: &str, tokens: TokenStream) {
        let tokens: Vec<TokenTree> = tokens.into_iter().collect();
        for (index, token) in tokens.iter().enumerate() {
            match token {
                TokenTree::Group(group) => self.in_macro(name, group.stream()),
                TokenTree::Ident(word) if word == "struct" || word == "enum" => {
                    let kind = if word == "struct" {
                        Kind::Struct
                    } else {
                        Kind::Enum
                    };
                    let Some(TokenTree::Ident(ident)) = tokens.get(index + 1) else {
                        continue;
                    };
                    if let Some(body) = body_after(&tokens[index + 2..]) {
                        let label = format!("{ident} in {name}!");
                        self.record(kind, &label, &[], entries(body));
                    }
                }
                _ => {}
            }
        }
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
                self.record(Kind::Struct, &s.ident.to_string(), &s.attrs, fields);
            }
            Item::Union(u) => {
                self.record(
                    Kind::Union,
                    &u.ident.to_string(),
                    &u.attrs,
                    u.fields.named.len(),
                );
            }
            Item::Enum(e) => {
                self.record(Kind::Enum, &e.ident.to_string(), &e.attrs, e.variants.len());
            }
            Item::Mod(m) => {
                return self.scoped(m.ident.to_string(), |s| visit::visit_item(s, item));
            }
            Item::Fn(f) => {
                return self.scoped(format!("{}()", f.sig.ident), |s| visit::visit_item(s, item));
            }
            Item::Impl(block) => {
                let mut name = String::from("impl ");
                if let Some((bang, path, _)) = &block.trait_ {
                    if bang.is_some() {
                        name.push('!');
                    }
                    name.push_str(&compact(&path.to_token_stream()));
                    name.push_str(" for ");
                }
                name.push_str(&compact(&block.self_ty.to_token_stream()));
                return self.scoped(name, |s| visit::visit_item(s, item));
            }
            Item::Trait(t) => {
                return self.scoped(format!("trait {}", t.ident), |s| visit::visit_item(s, item));
            }
            Item::Macro(m) => {
                let name = m
                    .mac
                    .path
                    .segments
                    .last()
                    .map_or_else(String::new, |s| s.ident.to_string());
                self.in_macro(&name, m.mac.tokens.clone());
            }
            _ => {}
        }
        visit::visit_item(self, item);
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        self.scoped(format!("{}()", item.sig.ident), |s| {
            visit::visit_impl_item_fn(s, item);
        });
    }

    fn visit_trait_item_fn(&mut self, item: &'ast syn::TraitItemFn) {
        self.scoped(format!("{}()", item.sig.ident), |s| {
            visit::visit_trait_item_fn(s, item);
        });
    }
}

/// The brace body after a macro item's name, unless a `;` ends it first.
fn body_after(rest: &[TokenTree]) -> Option<TokenStream> {
    for token in rest {
        match token {
            TokenTree::Group(group) if group.delimiter() == Delimiter::Brace => {
                return Some(group.stream());
            }
            TokenTree::Punct(p) if p.as_char() == ';' => return None,
            TokenTree::Ident(word) if word == "struct" || word == "enum" => return None,
            _ => {}
        }
    }
    None
}

/// Comma-separated entries of a body, commas inside `<..>` not counted.
fn entries(body: TokenStream) -> usize {
    let mut depth = 0usize;
    let mut count = 0;
    let mut open = false;
    let mut joint = false;
    for token in body {
        let arrow_end = joint;
        joint = matches!(&token, TokenTree::Punct(p)
            if matches!(p.as_char(), '-' | '=') && p.spacing() == Spacing::Joint);
        match &token {
            TokenTree::Punct(p) if p.as_char() == '<' => depth += 1,
            // The `>` of `->` or `=>` closes nothing.
            TokenTree::Punct(p) if p.as_char() == '>' && !arrow_end => {
                depth = depth.saturating_sub(1);
            }
            TokenTree::Punct(p) if p.as_char() == ',' && depth == 0 => {
                if open {
                    count += 1;
                }
                open = false;
                continue;
            }
            _ => {}
        }
        open = true;
    }
    count + usize::from(open)
}

fn compact(tokens: &TokenStream) -> String {
    tokens
        .to_string()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("")
}
