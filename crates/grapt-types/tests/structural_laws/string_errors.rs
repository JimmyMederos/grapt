//! LAW-07: no new `Result<_, String>` in production code.
//!
//! A `String` error can only be printed: a caller cannot tell a refusal from
//! a timeout, nor match a new cause. Per crate, counts every path that names
//! `Result<_, String>` (a type, an expression or a turbofish such as
//! `Result::<(), String>::Ok`), in typed code and in macro bodies alike;
//! every `type X = String` alias, and each `Result<_, X>` through one; and
//! every `type Error = String` or `type Err = String` in an impl. A crate
//! absent from the ledger is held at zero.
//!
//! Not counted: `&str`, `Box<str>` and `Cow<str>` errors. Production holds
//! about two hundred of them today, nearly all fixed `&'static str` reasons;
//! they are a separate, larger cleanup and would bury this law's zeros.

use std::collections::BTreeSet;

use proc_macro2::{Spacing, TokenStream, TokenTree};
use syn::visit::{self, Visit};
use syn::{GenericArgument, ImplItem, Item, PathArguments, Type};

use super::ledger::{Counts, Inventory};
use super::source_tree::Workspace;

pub(crate) const LEDGER: &str =
    "crates/grapt-types/tests/structural_laws/string-error-ratchet.json";
pub(crate) const COMMENT: &str = "Shrink-only counts of Result<_, String> in production code per crate, with String aliases and type Error = String. A crate not listed is held at zero. Lower an entry as errors become typed; never add or raise one.";
pub(crate) const REMEDY: &str =
    "return a typed error (an enum the caller can match) instead of a String";
const KEY: &str = "Result<_, String>";

pub(crate) fn inventory(workspace: &Workspace) -> Inventory {
    let mut out = Inventory::new();
    for member in &workspace.crates {
        let files: Vec<&syn::File> = member
            .files
            .iter()
            .filter_map(|f| f.production.as_ref())
            .collect();
        // Aliases first, so a use before its alias's file is still seen.
        let mut aliases = Aliases::default();
        for ast in &files {
            aliases.visit_file(ast);
        }
        let mut census = Census {
            aliases: aliases.names,
            count: aliases.count,
        };
        for ast in &files {
            census.visit_file(ast);
        }
        if census.count > 0 {
            out.insert(
                member.name.clone(),
                Counts::from([(KEY.to_owned(), census.count)]),
            );
        }
    }
    out
}

/// `type X = String` anywhere, and `type Error = String` in impls.
#[derive(Default)]
struct Aliases {
    names: BTreeSet<String>,
    count: usize,
}

impl<'ast> Visit<'ast> for Aliases {
    fn visit_item(&mut self, item: &'ast Item) {
        if let Item::Type(alias) = item {
            if is_string_type(&alias.ty, &BTreeSet::new()) {
                self.names.insert(alias.ident.to_string());
                self.count += 1;
            }
        }
        visit::visit_item(self, item);
    }

    fn visit_impl_item(&mut self, item: &'ast ImplItem) {
        if let ImplItem::Type(assoc) = item {
            if is_string_type(&assoc.ty, &self.names) {
                self.count += 1;
            }
        }
        visit::visit_impl_item(self, item);
    }
}

struct Census {
    aliases: BTreeSet<String>,
    count: usize,
}

impl<'ast> Visit<'ast> for Census {
    fn visit_path(&mut self, path: &'ast syn::Path) {
        self.count += path
            .segments
            .iter()
            .filter(|segment| string_result(segment, &self.aliases))
            .count();
        visit::visit_path(self, path);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.count += in_tokens(mac.tokens.clone(), &self.aliases);
        visit::visit_macro(self, mac);
    }
}

/// A `Result` segment whose second type argument is `String` or an alias.
fn string_result(segment: &syn::PathSegment, aliases: &BTreeSet<String>) -> bool {
    let PathArguments::AngleBracketed(args) = &segment.arguments else {
        return false;
    };
    let types: Vec<&Type> = args
        .args
        .iter()
        .filter_map(|arg| match arg {
            GenericArgument::Type(ty) => Some(ty),
            _ => None,
        })
        .collect();
    segment.ident == "Result" && types.len() == 2 && is_string_type(types[1], aliases)
}

fn is_string_type(ty: &Type, aliases: &BTreeSet<String>) -> bool {
    matches!(ty, Type::Path(path) if path.qself.is_none() && is_string(&path.path, aliases))
}

/// `String`, `..::string::String`, or a bare alias of it.
fn is_string(path: &syn::Path, aliases: &BTreeSet<String>) -> bool {
    let names: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
    let bare = path.segments.last().is_some_and(|s| s.arguments.is_empty());
    bare && string_words(&names, aliases)
}

fn string_words(names: &[String], aliases: &BTreeSet<String>) -> bool {
    match names {
        [only] => only == "String" || aliases.contains(only),
        [.., module, last] => module == "string" && last == "String",
        [] => false,
    }
}

/// `Result < .. , String >` in tokens no parser saw (macro bodies).
fn in_tokens(tokens: TokenStream, aliases: &BTreeSet<String>) -> usize {
    let tokens: Vec<TokenTree> = tokens.into_iter().collect();
    let mut count = 0;
    for (index, token) in tokens.iter().enumerate() {
        match token {
            TokenTree::Group(group) => {
                count += in_tokens(group.stream(), aliases);
            }
            TokenTree::Ident(ident)
                if ident == "Result" && string_argument(&tokens[index + 1..], aliases) =>
            {
                count += 1;
            }
            _ => {}
        }
    }
    count
}

/// Whether `rest` opens `<` (or a turbofish `::<`), and the last top-level
/// argument before its matching `>` is `String`, `..::string::String` or an
/// alias of it.
fn string_argument(rest: &[TokenTree], aliases: &BTreeSet<String>) -> bool {
    let punct =
        |token: &TokenTree, c: char| matches!(token, TokenTree::Punct(p) if p.as_char() == c);
    let turbofish = rest.len() > 2 && punct(&rest[0], ':') && punct(&rest[1], ':');
    let rest = if turbofish { &rest[2..] } else { rest };
    if !rest.first().is_some_and(|t| punct(t, '<')) {
        return false;
    }
    let mut depth = 0usize;
    let mut last_argument: Vec<&TokenTree> = Vec::new();
    let mut arrow = false;
    for token in rest {
        // The `>` of `->` closes nothing.
        let closes = punct(token, '>') && !arrow;
        arrow = matches!(token, TokenTree::Punct(p) if p.as_char() == '-' && p.spacing() == Spacing::Joint);
        if punct(token, '<') {
            depth += 1;
            if depth == 1 {
                continue;
            }
        } else if closes {
            depth -= 1;
            if depth == 0 {
                let words: Vec<String> = last_argument
                    .iter()
                    .filter_map(|t| match t {
                        TokenTree::Ident(i) => Some(i.to_string()),
                        _ => None,
                    })
                    .collect();
                let generic = last_argument.iter().any(|t| punct(t, '<'));
                return !generic && string_words(&words, aliases);
            }
        } else if depth == 1 && punct(token, ',') {
            last_argument.clear();
            continue;
        }
        if depth >= 1 {
            last_argument.push(token);
        }
    }
    false
}
