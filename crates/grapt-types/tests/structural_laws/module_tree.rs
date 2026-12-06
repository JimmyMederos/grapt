//! The module tree a target compiles: `mod x;` declarations, inline
//! modules and `#[path]` attributes resolved as rustc resolves them, and
//! the role each file inherits from the targets and modules that reach it.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use proc_macro2::TokenStream;
use syn::{Attribute, Item, Meta};

use super::source_tree::Role;
use super::test_code::is_test_only;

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
}

impl Walker {
    pub(crate) fn walk(&mut self, path: &Path, role: Role, dir: ModuleDir) -> Result<(), String> {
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
        if self.reached.get(&path).is_some_and(|seen| *seen >= role) {
            return Ok(());
        }
        self.reached.insert(path.clone(), role);
        let mut children = Vec::new();
        collect_mods(&parsed.ast.items, role, &dir, &mut children)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        for (child, child_role, child_dir) in children {
            self.walk(&child, child_role, child_dir)?;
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

pub(crate) type Child = (PathBuf, Role, ModuleDir);

fn collect_mods(
    items: &[Item],
    role: Role,
    dir: &ModuleDir,
    out: &mut Vec<Child>,
) -> Result<(), String> {
    for item in items {
        let Item::Mod(module) = item else { continue };
        let child_role = if is_test_only(&module.attrs) {
            Role::Test
        } else {
            role
        };
        let name = module.ident.to_string();
        let name = name.trim_start_matches("r#");
        let path_attr = path_attribute(&module.attrs)?;
        match &module.content {
            Some((_, inner)) => {
                collect_mods(inner, child_role, &dir.inline(name, path_attr), out)?;
            }
            None => {
                let (file, child_dir) = dir.resolve(name, path_attr)?;
                out.push((file, child_role, child_dir));
            }
        }
    }
    Ok(())
}

fn path_attribute(attrs: &[Attribute]) -> Result<Option<String>, String> {
    let Some(attr) = attrs.iter().find(|a| a.path().is_ident("path")) else {
        return Ok(None);
    };
    match &attr.meta {
        Meta::NameValue(syn::MetaNameValue {
            value:
                syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(path),
                    ..
                }),
            ..
        }) => Ok(Some(path.value())),
        _ => Err("#[path] must be a string literal".to_owned()),
    }
}
