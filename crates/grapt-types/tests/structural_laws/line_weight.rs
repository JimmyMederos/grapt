//! Line weight: lines holding a token other than a doc comment, plus the
//! lines of doc comments that are doctests, which run under `cargo test`.

use std::collections::BTreeSet;

use proc_macro2::{Delimiter, TokenStream, TokenTree};

/// Fence tags under which rustdoc compiles a block as a doctest.
const RUST_TAGS: [&str; 11] = [
    "rust",
    "no_run",
    "should_panic",
    "compile_fail",
    "test_harness",
    "standalone_crate",
    "edition2015",
    "edition2018",
    "edition2021",
    "edition2024",
    "allow_fail",
];

#[derive(Default)]
pub(crate) struct Lines {
    pub(crate) code: BTreeSet<usize>,
    pub(crate) doctest: BTreeSet<usize>,
    /// Inside a doc code fence: whether it is a doctest.
    fence: Option<bool>,
}

pub(crate) fn weigh(tokens: TokenStream) -> Lines {
    let mut lines = Lines::default();
    lines.walk(tokens);
    lines
}

impl Lines {
    fn walk(&mut self, tokens: TokenStream) {
        let tokens: Vec<TokenTree> = tokens.into_iter().collect();
        let mut index = 0;
        while index < tokens.len() {
            if let Some(skip) = doc_attribute_len(&tokens[index..]) {
                if let Some(TokenTree::Group(group)) = tokens.get(index + skip - 1) {
                    self.doc(group.stream());
                }
                index += skip;
                continue;
            }
            match &tokens[index] {
                TokenTree::Group(group) => {
                    self.code.insert(group.span_open().start().line);
                    self.code.insert(group.span_close().start().line);
                    self.walk(group.stream());
                }
                TokenTree::Literal(literal) => {
                    let span = literal.span();
                    self.code.extend(span.start().line..=span.end().line);
                }
                other => {
                    self.code.insert(other.span().start().line);
                }
            }
            index += 1;
        }
    }

    /// One doc attribute's text: track code fences across consecutive lines.
    fn doc(&mut self, attribute: TokenStream) {
        let Some(TokenTree::Literal(literal)) = attribute.into_iter().nth(2) else {
            return;
        };
        let first = literal.span().start().line;
        let Ok(text) = syn::parse2::<syn::LitStr>(TokenTree::Literal(literal).into()) else {
            return;
        };
        for (offset, line) in text.value().lines().enumerate() {
            let trimmed = line.trim();
            if let Some(info) = trimmed.strip_prefix("```") {
                self.fence = match self.fence {
                    Some(_) => None,
                    None => Some(
                        info.split(',')
                            .map(str::trim)
                            .all(|tag| tag.is_empty() || RUST_TAGS.contains(&tag)),
                    ),
                };
            } else if self.fence == Some(true) && !trimmed.is_empty() {
                self.doctest.insert(first + offset);
            }
        }
    }
}

/// Token count of a leading `# [doc = ..]` or `# ! [doc = ..]`, if any.
pub(crate) fn doc_attribute_len(tokens: &[TokenTree]) -> Option<usize> {
    let TokenTree::Punct(hash) = tokens.first()? else {
        return None;
    };
    if hash.as_char() != '#' {
        return None;
    }
    let bang = matches!(tokens.get(1), Some(TokenTree::Punct(p)) if p.as_char() == '!');
    let offset = 1 + usize::from(bang);
    let TokenTree::Group(group) = tokens.get(offset)? else {
        return None;
    };
    if group.delimiter() != Delimiter::Bracket {
        return None;
    }
    let mut inner = group.stream().into_iter();
    match (inner.next(), inner.next()) {
        (Some(TokenTree::Ident(ident)), Some(TokenTree::Punct(eq)))
            if ident == "doc" && eq.as_char() == '=' =>
        {
            Some(offset + 1)
        }
        _ => None,
    }
}
