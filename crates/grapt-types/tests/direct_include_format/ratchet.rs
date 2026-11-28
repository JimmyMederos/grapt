//! Token-level check of the zero-site policy and its recorded baseline.

use std::collections::BTreeMap;
use std::error::Error;
use std::path::Path;

use syn::buffer::Cursor;
use syn::ext::IdentExt;
use syn::parse::ParseStream;

use super::{bounded_diagnostic, inventory, read_bounded, workspace_root, MAX_FILE_BYTES};

const RATCHET: &str = "crates/grapt-types/tests/include-ratchet.json";

struct IncludeTokenScan {
    count: usize,
}

fn is_local_use(cursor: Cursor<'_>) -> bool {
    cursor
        .ident()
        .is_some_and(|(name, _)| name == "crate" || name == "self" || name == "super")
}

fn starts_path_separator(cursor: Cursor<'_>) -> bool {
    cursor
        .punct()
        .filter(|(first, _)| first.as_char() == ':')
        .and_then(|(_, next)| next.punct())
        .is_some_and(|(second, _)| second.as_char() == ':')
}

fn scan_use_tokens(
    mut cursor: Cursor<'_>,
    stop: Option<char>,
    inspect: bool,
) -> (bool, Cursor<'_>) {
    let mut found = false;
    let mut after_as = false;
    loop {
        if let Some((name, next)) = cursor.ident() {
            if inspect && !after_as && name.unraw() == "include" && !starts_path_separator(next) {
                found = true;
            }
            after_as = name == "as";
            cursor = next;
            continue;
        }
        after_as = false;

        if let Some((punct, next)) = cursor.punct() {
            if stop == Some(punct.as_char()) {
                break;
            }
            // A metavariable name is opaque, while a repetition group is scanned.
            cursor = if punct.as_char() == '$' {
                next.ident().map_or(next, |(_, after)| after)
            } else {
                next
            };
        } else if let Some((group, _, _, next)) = cursor.any_group() {
            if inspect {
                found |= scan_use_tokens(group, None, true).0;
            }
            cursor = next;
        } else if let Some((_, next)) = cursor.token_tree() {
            cursor = next;
        } else {
            break;
        }
    }
    (found, cursor)
}

fn scan_use_branches(mut cursor: Cursor<'_>) -> bool {
    let mut found = false;
    while !cursor.eof() {
        let (branch, end) = scan_use_tokens(cursor, Some(','), !is_local_use(cursor));
        found |= branch;
        let Some((_, next)) = end.punct() else {
            break;
        };
        cursor = next;
    }
    found
}

fn use_imports_include(input: ParseStream<'_>) -> syn::Result<bool> {
    let statement = input.fork();
    let _use: syn::Token![use] = statement.parse()?;
    if statement.peek(syn::Token![<]) {
        return Ok(false);
    }
    let inspect = !is_local_use(statement.cursor());
    let group_has_include = if statement.peek(syn::token::Brace) {
        let group;
        syn::braced!(group in statement);
        // Each branch of a leading group chooses its own root.
        scan_use_branches(group.cursor())
    } else {
        false
    };
    let (rest_has_include, end) = scan_use_tokens(statement.cursor(), Some(';'), inspect);
    Ok(!end.eof() && (group_has_include || rest_has_include))
}

impl syn::parse::Parse for IncludeTokenScan {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut count = 0usize;
        let mut prev_was_include = false;
        while !input.is_empty() {
            if input.peek(syn::Token![use]) && use_imports_include(input)? {
                count = count.saturating_add(1);
            }
            if prev_was_include && input.peek(syn::Token![!]) {
                let _bang: syn::Token![!] = input.parse()?;
                if input.peek(syn::token::Paren)
                    || input.peek(syn::token::Bracket)
                    || input.peek(syn::token::Brace)
                {
                    count = count.saturating_add(1);
                }
                prev_was_include = false;
                continue;
            }
            if input.peek(syn::token::Paren) {
                let inner;
                syn::parenthesized!(inner in input);
                count = count.saturating_add(inner.parse::<Self>()?.count);
                prev_was_include = false;
            } else if input.peek(syn::token::Bracket) {
                let inner;
                syn::bracketed!(inner in input);
                count = count.saturating_add(inner.parse::<Self>()?.count);
                prev_was_include = false;
            } else if input.peek(syn::token::Brace) {
                let inner;
                syn::braced!(inner in input);
                count = count.saturating_add(inner.parse::<Self>()?.count);
                prev_was_include = false;
            } else if let Ok(ident) = input.parse::<syn::Ident>() {
                prev_was_include = ident.unraw() == "include";
            } else {
                input.step(|cursor| match cursor.token_tree() {
                    Some((_, next)) => Ok(((), next)),
                    None => Err(cursor.error("unexpected end of token stream")),
                })?;
                prev_was_include = false;
            }
        }
        Ok(Self { count })
    }
}

fn scan_includes(files: &BTreeMap<String, Vec<u8>>) -> Result<BTreeMap<String, usize>, String> {
    let mut found = BTreeMap::new();
    for (path, bytes) in files {
        let src = std::str::from_utf8(bytes)
            .map_err(|_| format!("{path}: Rust file is not valid UTF-8"))?;
        let scan: IncludeTokenScan = syn::parse_str(src)
            .map_err(|error| format!("{path}: failed to tokenize Rust source: {error}"))?;
        if scan.count > 0 {
            found.insert(path.clone(), scan.count);
        }
    }
    Ok(found)
}

fn ensure_ratchet_empty(root: &Path) -> Result<(), String> {
    let bytes = read_bounded(&root.join(RATCHET), MAX_FILE_BYTES)?;
    let document: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|error| format!("{RATCHET}: {error}"))?;
    let carriers = document["carriers"]
        .as_object()
        .ok_or_else(|| format!("{RATCHET}: carriers must be an object"))?;
    if !carriers.is_empty() {
        return Err(format!(
            "{RATCHET}: carriers must remain empty; zero include!() sites are permitted in workspace Rust files"
        ));
    }
    Ok(())
}

#[test]
fn workspace_contains_no_direct_include_sites() -> Result<(), Box<dyn Error>> {
    let root = workspace_root();
    ensure_ratchet_empty(&root)?;
    let inventory = inventory(&root)?;
    let found = scan_includes(&inventory.files)?;
    if found.is_empty() {
        return Ok(());
    }
    let problems: Vec<String> = found
        .into_iter()
        .map(|(carrier, count)| {
            format!("{carrier}: {count} include!() invocation(s) or imports; use a submodule with a real interface")
        })
        .collect();
    Err(bounded_diagnostic(
        "include! ban: ",
        &problems.iter().map(String::as_str).collect::<Vec<_>>(),
    )?
    .into())
}

#[test]
fn token_scanner_catches_includes_across_lifetimes_unicode_escapes_and_groups(
) -> Result<(), Box<dyn Error>> {
    // A real invocation in an integration test is counted, while comments and
    // strings in source files do not contribute a site.
    let mut files = BTreeMap::new();
    files.insert(
        "crates/example/src/clean.rs".to_owned(),
        b"// include!(\"ignored.rs\");\nconst S: &str = \"include!(\\\"ignored.rs\\\");\";\nfn f() { let _ = ['\\u{a________________}', '\"']; }\n".to_vec(),
    );
    files.insert(
        "crates/example/tests/suite.rs".to_owned(),
        b"include!(\"helper.rs\");\n".to_vec(),
    );
    assert_eq!(
        scan_includes(&files)?,
        BTreeMap::from([("crates/example/tests/suite.rs".to_owned(), 1)])
    );

    // Two lifetimes on one line cannot hide include!().
    let mut same_line_lifetimes = BTreeMap::new();
    same_line_lifetimes.insert(
        "crates/example/src/lib.rs".to_owned(),
        b"fn f<'a>() { include!(\"part.rs\"); let _: &'a str = \"\"; }\n".to_vec(),
    );
    assert_eq!(
        scan_includes(&same_line_lifetimes)?.get("crates/example/src/lib.rs"),
        Some(&1)
    );

    // Long Unicode escape followed by quote char literal cannot hide include!().
    let mut unicode_escape = BTreeMap::new();
    unicode_escape.insert(
        "crates/example/src/lib.rs".to_owned(),
        b"fn f() { let _ = ['\\u{a________________}','\"']; include!(\"part.rs\"); }\n".to_vec(),
    );
    assert_eq!(
        scan_includes(&unicode_escape)?.get("crates/example/src/lib.rs"),
        Some(&1)
    );

    // Macro definitions and nested groups are also traversed.
    let mut inside_macro = BTreeMap::new();
    inside_macro.insert(
        "crates/example/src/lib.rs".to_owned(),
        b"macro_rules! m { () => { include!(\"part.rs\"); }; }\n".to_vec(),
    );
    assert_eq!(
        scan_includes(&inside_macro)?.get("crates/example/src/lib.rs"),
        Some(&1)
    );

    // Raw identifier `r#include!` is also caught.
    let mut raw_ident = BTreeMap::new();
    raw_ident.insert(
        "scripts/example.rs".to_owned(),
        b"r#include!(\"part.rs\");\n".to_vec(),
    );
    assert_eq!(
        scan_includes(&raw_ident)?.get("scripts/example.rs"),
        Some(&1)
    );
    Ok(())
}

#[test]
fn token_scanner_catches_imported_include() -> Result<(), Box<dyn Error>> {
    let path = "crates/example/tests/suite.rs";
    for source in [
        b"use std::include as stitch; stitch!(\"part.rs\");".as_slice(),
        b"pub use ::core::{r#include as stitch};",
        b"use {::std::include as stitch};",
        b"mod nested { use std::{include as stitch}; }",
        b"pub use std::include;",
        b"use include as stitch;",
        b"extern crate core as sys; use sys::include;",
        b"use {crate::helper::include as local, std::include as stitch};",
    ] {
        let sources = BTreeMap::from([(path.to_owned(), source.to_vec())]);
        assert_eq!(
            scan_includes(&sources)?,
            BTreeMap::from([(path.to_owned(), 1)]),
            "source: {}",
            std::str::from_utf8(source)?
        );
    }

    let other_uses = BTreeMap::from([(
        path.to_owned(),
        b"// use std::include as stitch;
const S: &str = \"use std::include as stitch;\";
use crate::include::Nested;
fn pointer() { let _ = include as fn(); }"
            .to_vec(),
    )]);
    assert!(scan_includes(&other_uses)?.is_empty());
    Ok(())
}

#[test]
fn token_scanner_catches_a_metavariable_include_alias() -> Result<(), Box<dyn Error>> {
    let path = "crates/example/tests/macro.rs";
    let files = BTreeMap::from([(
        path.to_owned(),
        br#"macro_rules! load {
            ($alias:ident) => {
                use core::include as $alias;
                $alias!("part.rs");
            };
        }
        macro_rules! load_with_imports {
            ($alias:ident, $item:ident $(, $more:ident)*) => {
                use core::{$item, include as $alias $(, $more)*};
                $alias!("part.rs");
            };
        }
        macro_rules! load_after_imports {
            ($alias:ident; $($items:tt)*) => {
                use core::{$($items)*, include as $alias};
                $alias!("part.rs");
            };
        }"#
        .to_vec(),
    )]);
    assert_eq!(
        scan_includes(&files)?,
        BTreeMap::from([(path.to_owned(), 3)])
    );
    Ok(())
}

#[test]
fn token_scanner_accepts_local_include_imports() -> Result<(), Box<dyn Error>> {
    let path = "crates/example/src/local.rs";
    for source in [
        b"use super::include;".as_slice(),
        b"use crate::helper::include as helper_include;",
        b"use self::include;",
        b"use crate::helper::core::{include as local_core_include};",
        b"use {crate::helper::include, self::helper::include as current, super::include as parent};",
        b"use some_crate::include::helper;",
        b"use some_crate::helper as include;",
        b"trait Capture { fn output<include>() -> impl Sized + use<Self, include>; }",
        br#"macro_rules! rename { ($include:ident) => { use some_crate::helper as $include; }; }"#,
    ] {
        let files = BTreeMap::from([(path.to_owned(), source.to_vec())]);
        assert!(
            scan_includes(&files)?.is_empty(),
            "source: {}",
            std::str::from_utf8(source)?
        );
    }
    Ok(())
}
