//! LAW-07: no new `Result<_, String>` in production code.
//!
//! A `String` error can only be printed: a caller cannot tell a refusal from
//! a timeout, nor match a new cause. Counts each `Result` type whose error is
//! `String`, in typed code and in macro bodies alike, per crate. A crate
//! absent from the ledger is held at zero.

use proc_macro2::{Spacing, TokenStream, TokenTree};
use syn::visit::{self, Visit};
use syn::{GenericArgument, PathArguments, Type};

use super::ledger::{Counts, Inventory};
use super::source_tree::Workspace;

pub(crate) const LEDGER: &str =
    "crates/grapt-types/tests/structural_laws/string-error-ratchet.json";
pub(crate) const COMMENT: &str = "Shrink-only counts of Result<_, String> in production code per crate. A crate not listed is held at zero. Lower an entry as errors become typed; never add or raise one.";
pub(crate) const REMEDY: &str =
    "return a typed error (an enum the caller can match) instead of a String";
const KEY: &str = "Result<_, String>";

pub(crate) fn inventory(workspace: &Workspace) -> Inventory {
    let mut out = Inventory::new();
    for member in &workspace.crates {
        let mut census = Census::default();
        for ast in member.files.iter().filter_map(|f| f.production.as_ref()) {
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

#[derive(Default)]
struct Census {
    count: usize,
}

impl<'ast> Visit<'ast> for Census {
    fn visit_type_path(&mut self, path: &'ast syn::TypePath) {
        if string_result(&path.path) {
            self.count += 1;
        }
        visit::visit_type_path(self, path);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.count += in_tokens(mac.tokens.clone());
        visit::visit_macro(self, mac);
    }
}

/// `Result<T, String>` by any path, `String` spelled bare or from `string`.
fn string_result(path: &syn::Path) -> bool {
    let Some(last) = path.segments.last() else {
        return false;
    };
    let PathArguments::AngleBracketed(args) = &last.arguments else {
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
    last.ident == "Result"
        && types.len() == 2
        && matches!(types[1], Type::Path(error) if is_string(&error.path))
}

fn is_string(path: &syn::Path) -> bool {
    let names: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
    let bare = path.segments.last().is_some_and(|s| s.arguments.is_empty());
    bare && match names.as_slice() {
        [only] => only == "String",
        [.., module, last] => module == "string" && last == "String",
        [] => false,
    }
}

/// `Result < .. , String >` in tokens no parser saw (macro bodies).
fn in_tokens(tokens: TokenStream) -> usize {
    let tokens: Vec<TokenTree> = tokens.into_iter().collect();
    let mut count = 0;
    for (index, token) in tokens.iter().enumerate() {
        match token {
            TokenTree::Group(group) => {
                count += in_tokens(group.stream());
            }
            TokenTree::Ident(ident)
                if ident == "Result" && string_argument(&tokens[index + 1..]) =>
            {
                count += 1;
            }
            _ => {}
        }
    }
    count
}

/// Whether `rest` opens `<`, and the last top-level argument before its
/// matching `>` is `String` or `..::string::String`.
fn string_argument(rest: &[TokenTree]) -> bool {
    let punct =
        |token: &TokenTree, c: char| matches!(token, TokenTree::Punct(p) if p.as_char() == c);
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
                return !generic
                    && match words.as_slice() {
                        [only] => only == "String",
                        [.., module, last] => module == "string" && last == "String",
                        [] => false,
                    };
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
