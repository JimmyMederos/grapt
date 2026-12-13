//! The module tree a target compiles: `mod x;` declarations, inline
//! modules and `#[path]` attributes resolved as rustc resolves them, and
//! the role each file inherits from the targets and modules that reach it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use proc_macro2::TokenStream;
use quote::ToTokens;
use syn::punctuated::Punctuated;
use syn::{Attribute, Item, Meta, Token};

use super::source_tree::Role;
use super::test_code::{is_test_only, is_testkit};

/// Where a module's `mod x;` children live, as rustc computes it: the
/// directory plus, for a non-`mod.rs` file found by default lookup, the
/// file stem as one more relative component.
#[derive(Clone)]
pub(crate) struct ModuleDir {
    dir: PathBuf,
    relative: Option<String>,
}

impl ModuleDir {
    pub(crate) fn of_root(path: &Path) -> Self {
        Self {
            dir: path.parent().map(Path::to_path_buf).unwrap_or_default(),
            relative: None,
        }
    }

    fn inline(&self, name: &str, path_attr: Option<String>) -> Self {
        let mut dir = self.dir.clone();
        if let Some(rel) = &self.relative {
            dir.push(rel);
        }
        match path_attr {
            Some(path) => dir.push(path),
            None => dir.push(name),
        }
        Self {
            dir,
            relative: None,
        }
    }

    fn resolve(&self, name: &str, path_attr: Option<String>) -> Result<(PathBuf, Self), String> {
        if let Some(path) = path_attr {
            let file = self.dir.join(path);
            return Ok((file.clone(), Self::of_root(&file)));
        }
        let mut base = self.dir.clone();
        if let Some(rel) = &self.relative {
            base.push(rel);
        }
        let flat = base.join(format!("{name}.rs"));
        let nested = base.join(name).join("mod.rs");
        match (flat.is_file(), nested.is_file()) {
            (true, false) => Ok((
                flat,
                Self {
                    dir: base,
                    relative: Some(name.to_owned()),
                },
            )),
            (false, true) => Ok((
                nested,
                Self {
                    dir: base.join(name),
                    relative: None,
                },
            )),
            (true, true) => Err(format!(
                "module {name} is ambiguous under {}",
                base.display()
            )),
            (false, false) => Err(format!(
                "module {name} has no file under {}",
                base.display()
            )),
        }
    }
}

pub(crate) struct Parsed {
    pub(crate) tokens: TokenStream,
    pub(crate) ast: syn::File,
}

#[derive(Default)]
pub(crate) struct Walker {
    pub(crate) reached: BTreeMap<PathBuf, Role>,
    pub(crate) parsed: BTreeMap<PathBuf, Parsed>,
    /// Production `#[path]` values that climb out of their directory, by
    /// declaring file.
    pub(crate) upward: BTreeMap<PathBuf, Vec<String>>,
    /// This crate's features no shipped build enables.
    pub(crate) unshipped: BTreeSet<String>,
    /// Whether every path that reached a file was gated to test or an
    /// unshipped feature.
    pub(crate) testkit: BTreeMap<PathBuf, bool>,
    /// The target being walked, by its index among the crate's targets.
    pub(crate) target: usize,
    /// Each file's module path in each target that reaches it.
    pub(crate) modules: BTreeMap<PathBuf, Vec<(usize, Vec<String>)>>,
}

impl Walker {
    pub(crate) fn walk(
        &mut self,
        path: &Path,
        role: Role,
        dir: ModuleDir,
        (kit, module): (bool, Vec<String>),
    ) -> Result<(), String> {
        let path = normalize(path);
        if !self.parsed.contains_key(&path) {
            let parsed = parse(&path)?;
            self.parsed.insert(path.clone(), parsed);
        }
        let Some(parsed) = self.parsed.get(&path) else {
            return Err(format!("{} was not parsed", path.display()));
        };
        // `#![cfg(test)]` at the top of a file gates the whole file.
        let role = if is_test_only(&parsed.ast.attrs) {
            Role::Test
        } else {
            role
        };
        let kit = kit || is_testkit(&parsed.ast.attrs, &self.unshipped);
        let was_kit = self.testkit.get(&path).copied();
        let paths = self.modules.entry(path.clone()).or_default();
        let new_target = !paths.iter().any(|(target, _)| *target == self.target);
        if new_target {
            paths.push((self.target, module.clone()));
        }
        if self.reached.get(&path).is_some_and(|seen| *seen >= role)
            && (kit || was_kit == Some(false))
            && !new_target
        {
            return Ok(());
        }
        self.testkit
            .insert(path.clone(), kit && was_kit != Some(false));
        let role = self.reached.get(&path).map_or(role, |seen| role.max(*seen));
        self.reached.insert(path.clone(), role);
        let mut children = Vec::new();
        let mut upward = Vec::new();
        collect_mods(
            &parsed.ast.items,
            (role, kit),
            (&self.unshipped, &module),
            &dir,
            &mut children,
            &mut upward,
        )
        .map_err(|error| format!("{}: {error}", path.display()))?;
        if !upward.is_empty() {
            self.upward.insert(path.clone(), upward);
        }
        for (child, (child_role, child_kit), child_dir, child_module) in children {
            self.walk(&child, child_role, child_dir, (child_kit, child_module))?;
        }
        Ok(())
    }
}

pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

pub(crate) fn read_source(path: &Path) -> Result<String, String> {
    let text = fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    Ok(text
        .strip_prefix('\u{feff}')
        .map(str::to_owned)
        .unwrap_or(text))
}

pub(crate) fn parse(path: &Path) -> Result<Parsed, String> {
    let text = read_source(path)?;
    let tokens = TokenStream::from_str(&text)
        .map_err(|error| format!("cannot lex {}: {error}", path.display()))?;
    let ast = syn::parse2::<syn::File>(tokens.clone())
        .map_err(|error| format!("cannot parse {}: {error}", path.display()))?;
    Ok(Parsed { tokens, ast })
}

/// A child file, its role, whether only testkit gates reach it, and its
/// module path.
pub(crate) type Child = (PathBuf, (Role, bool), ModuleDir, Vec<String>);

fn collect_mods(
    items: &[Item],
    (role, kit): (Role, bool),
    (unshipped, module_path): (&BTreeSet<String>, &[String]),
    dir: &ModuleDir,
    out: &mut Vec<Child>,
    upward: &mut Vec<String>,
) -> Result<(), String> {
    for item in items {
        let Item::Mod(module) = item else { continue };
        let child_role = if is_test_only(&module.attrs) {
            Role::Test
        } else {
            role
        };
        let child_kit = kit || is_testkit(&module.attrs, unshipped);
        let ident = module.ident.to_string();
        let name = ident.trim_start_matches("r#");
        let mut child_module = module_path.to_vec();
        child_module.push(name.to_owned());
        let paths = path_attributes(&module.attrs)?;
        if child_role != Role::Test {
            let all = paths
                .plain
                .iter()
                .chain(paths.conditional.iter().map(|(_, p)| p));
            upward.extend(all.filter(|p| climbs(p)).cloned());
        }
        // Every directory or file some configuration compiles must resolve.
        // The default (no `cfg_attr` path) may be absent only when the
        // `cfg_attr` predicates cover every configuration (`p` and `not(p)`).
        let mut candidates: Vec<(Option<String>, bool)> = paths
            .conditional
            .iter()
            .map(|(_, path)| (Some(path.clone()), true))
            .collect();
        candidates.push((paths.plain.clone(), !paths.exhaustive()));
        for (path, required) in candidates {
            let found = match &module.content {
                Some((_, inner)) => {
                    let mut found = Vec::new();
                    let mut climbing = Vec::new();
                    let child_dir = dir.inline(name, path);
                    collect_mods(
                        inner,
                        (child_role, child_kit),
                        (unshipped, &child_module),
                        &child_dir,
                        &mut found,
                        &mut climbing,
                    )
                    .map(|()| (found, climbing))
                }
                None => dir.resolve(name, path).map(|(file, child_dir)| {
                    (
                        vec![(
                            file,
                            (child_role, child_kit),
                            child_dir,
                            child_module.clone(),
                        )],
                        Vec::new(),
                    )
                }),
            };
            match found {
                Ok((found, climbing)) => {
                    out.extend(found);
                    upward.extend(climbing);
                }
                Err(error) if required => return Err(error),
                Err(_) => {}
            }
        }
    }
    Ok(())
}

fn climbs(path: &str) -> bool {
    Path::new(path)
        .components()
        .any(|c| c == Component::ParentDir)
}

/// A module's `#[path]` attributes: the plain one, and each `path = ".."`
/// inside a `#[cfg_attr(pred, ..)]` with its predicate.
#[derive(Default)]
struct PathAttributes {
    plain: Option<String>,
    conditional: Vec<(String, String)>,
}

impl PathAttributes {
    /// Whether the `cfg_attr` predicates cover every configuration: one is
    /// `all()`, or both `p` and `not(p)` appear.
    fn exhaustive(&self) -> bool {
        self.conditional.iter().any(|(predicate, _)| {
            if predicate == "all()" {
                // `all()` with no predicates always holds.
                return true;
            }
            let negated = format!("not({predicate})");
            self.conditional.iter().any(|(other, _)| *other == negated)
        })
    }
}

fn path_attributes(attrs: &[Attribute]) -> Result<PathAttributes, String> {
    let mut out = PathAttributes::default();
    for attr in attrs {
        if attr.path().is_ident("path") {
            out.plain = Some(path_value(&attr.meta)?);
        } else if attr.path().is_ident("cfg_attr") {
            let args = attr
                .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                .map_err(|error| format!("unreadable cfg_attr: {error}"))?;
            let predicate = args
                .first()
                .map(|p| compact(&p.to_token_stream()))
                .unwrap_or_default();
            for meta in args.iter().skip(1).filter(|m| m.path().is_ident("path")) {
                out.conditional.push((predicate.clone(), path_value(meta)?));
            }
        }
    }
    Ok(out)
}

fn compact(tokens: &TokenStream) -> String {
    tokens
        .to_string()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect()
}

fn path_value(meta: &Meta) -> Result<String, String> {
    match meta {
        Meta::NameValue(syn::MetaNameValue {
            value:
                syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(path),
                    ..
                }),
            ..
        }) => Ok(path.value()),
        _ => Err("#[path] must be a string literal".to_owned()),
    }
}
