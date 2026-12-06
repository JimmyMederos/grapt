//! LAW-03: no new `#[allow(..)]` in production code.
//!
//! An `allow` silences a lint forever, even after its cause is gone. A
//! justified exception is an `#[expect(.., reason = "..")]`, which fails
//! the build once it is no longer needed, so an `expect` without a reason
//! and a lint level a macro variable supplies are counted as well. Counts `allow` and
//! `cfg_attr(.., allow(..))`, in real attributes and inside macro bodies,
//! per file and lint, plus `allow` levels in `[workspace.lints]` and lint
//! flags in `.cargo/config*`; member manifests must inherit the workspace
//! lints rather than set their own.

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::ToTokens;
use syn::visit::{self, Visit};

use super::ledger::{Counts, Inventory};
use super::source_tree::Workspace;

pub(crate) const LEDGER: &str = "crates/grapt-types/tests/structural_laws/allow-ratchet.json";
pub(crate) const REMEDY: &str =
    "fix the cause, or use #[expect(.., reason = \"..\")] approved in review";
pub(crate) const COMMENT: &str = "Shrink-only counts of #[allow(..)] lints in production code per file. Remove an entry as its allow is retired; never add or raise one. Use #[expect(.., reason = \"..\")] for a reviewed exception.";

pub(crate) fn inventory(workspace: &Workspace) -> Inventory {
    let mut out = Inventory::new();
    for file in workspace.crates.iter().flat_map(|c| &c.files) {
        let Some(ast) = &file.production else {
            continue;
        };
        let mut census = Census::default();
        census.visit_file(ast);
        if !census.counts.is_empty() {
            out.insert(file.path.clone(), census.counts);
        }
    }
    for (file, lint) in &workspace.config_allows {
        *out.entry(file.clone())
            .or_default()
            .entry(lint.clone())
            .or_default() += 1;
    }
    out
}

/// Members that override the workspace lint table can allow anything.
pub(crate) fn manifest_failures(workspace: &Workspace) -> Vec<String> {
    workspace
        .crates
        .iter()
        .filter(|c| !c.inherits_workspace_lints)
        .map(|c| {
            format!(
                "{}/Cargo.toml: [lints] must be exactly `workspace = true`",
                c.dir
            )
        })
        .collect()
}

#[derive(Default)]
pub(crate) struct Census {
    pub(crate) counts: Counts,
}

impl Census {
    fn record(&mut self, lints: Vec<String>) {
        for lint in lints {
            *self.counts.entry(lint).or_default() += 1;
        }
    }
}

impl<'ast> Visit<'ast> for Census {
    fn visit_attribute(&mut self, attr: &'ast syn::Attribute) {
        let tokens: Vec<TokenTree> = attr.meta.to_token_stream().into_iter().collect();
        self.record(suppressions(&tokens));
        visit::visit_attribute(self, attr);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        let mut lints = Vec::new();
        attributes_in_tokens(mac.tokens.clone(), &mut lints);
        self.record(lints);
        visit::visit_macro(self, mac);
    }
}

/// What one attribute's meta suppresses: each lint an `allow(..)` names, each
/// lint of an `expect(..)` without a non-empty `reason = ".."`, and an
/// attribute or lint level a macro variable supplies (`#[$m]`,
/// `#[$level(..)]`), which can expand to `allow`. `cfg_attr(pred, ..)` is
/// searched too.
fn suppressions(meta: &[TokenTree]) -> Vec<String> {
    match meta {
        [TokenTree::Punct(dollar), TokenTree::Ident(_)] if dollar.as_char() == '$' => {
            return vec![format!(
                "attribute from a macro variable: {}",
                compact(meta)
            )];
        }
        [TokenTree::Punct(dollar), TokenTree::Ident(_), TokenTree::Group(args), ..]
            if dollar.as_char() == '$' && args.delimiter() == Delimiter::Parenthesis =>
        {
            return vec![format!(
                "lint level from a macro variable: {}",
                compact(meta)
            )];
        }
        _ => {}
    }
    let (Some(TokenTree::Ident(head)), Some(TokenTree::Group(args))) = (meta.first(), meta.get(1))
    else {
        return Vec::new();
    };
    if args.delimiter() != Delimiter::Parenthesis {
        return Vec::new();
    }
    let parts = split_commas(args.stream());
    // `reason = ".."` documents the level; it names no lint.
    let lints = || {
        parts
            .iter()
            .map(|part| compact(part))
            .filter(|l| !l.is_empty() && !l.contains('='))
    };
    let reasoned = parts.iter().any(|part| match part.as_slice() {
        [TokenTree::Ident(key), TokenTree::Punct(eq), TokenTree::Literal(text)]
            if key == "reason" && eq.as_char() == '=' =>
        {
            syn::parse2::<syn::LitStr>(TokenTree::Literal(text.clone()).into())
                .is_ok_and(|reason| !reason.value().trim().is_empty())
        }
        _ => false,
    });
    if head == "allow" {
        lints().collect()
    } else if head == "expect" && !reasoned {
        lints()
            .map(|lint| format!("expect without reason: {lint}"))
            .collect()
    } else if head == "cfg_attr" {
        parts
            .iter()
            .skip(1)
            .flat_map(|part| suppressions(part))
            .collect()
    } else {
        Vec::new()
    }
}

/// `#[..]` and `#![..]` attributes written inside macro tokens.
fn attributes_in_tokens(tokens: TokenStream, out: &mut Vec<String>) {
    let tokens: Vec<TokenTree> = tokens.into_iter().collect();
    for (index, token) in tokens.iter().enumerate() {
        let TokenTree::Group(group) = token else {
            continue;
        };
        let after_hash = index
            .checked_sub(1)
            .and_then(|i| tokens.get(i))
            .is_some_and(
                |t| matches!(t, TokenTree::Punct(p) if p.as_char() == '#' || p.as_char() == '!'),
            );
        if group.delimiter() == Delimiter::Bracket && after_hash {
            let meta: Vec<TokenTree> = group.stream().into_iter().collect();
            out.extend(suppressions(&meta));
        }
        attributes_in_tokens(group.stream(), out);
    }
}

fn split_commas(stream: TokenStream) -> Vec<Vec<TokenTree>> {
    let mut parts = vec![Vec::new()];
    for token in stream {
        match &token {
            TokenTree::Punct(p) if p.as_char() == ',' => parts.push(Vec::new()),
            _ => {
                if let Some(last) = parts.last_mut() {
                    last.push(token);
                }
            }
        }
    }
    parts.retain(|part| !part.is_empty());
    parts
}

fn compact(tokens: &[TokenTree]) -> String {
    tokens
        .iter()
        .map(ToString::to_string)
        .collect::<String>()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect()
}
