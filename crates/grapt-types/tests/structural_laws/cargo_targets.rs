//! What Cargo compiles: member manifests, their target roots by Cargo's
//! explicit tables and auto-discovery rules, workspace dependency edges,
//! and every place outside source files that can allow a lint.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use toml::Value;

use super::source_tree::Role;

pub(crate) struct Target {
    pub(crate) path: PathBuf,
    pub(crate) role: Role,
    /// The binary's name, for a binary target.
    pub(crate) bin: Option<String>,
}

pub(crate) fn read_toml(path: &Path) -> Result<Value, String> {
    let text = fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    toml::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))
}

pub(crate) fn package_name(dir: &str, manifest: &Value) -> Result<String, String> {
    manifest
        .get("package")
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("{dir}/Cargo.toml: package.name missing"))
}

pub(crate) fn inherits_workspace_lints(manifest: &Value) -> bool {
    manifest
        .get("lints")
        .and_then(|lints| lints.get("workspace"))
        .and_then(Value::as_bool)
        == Some(true)
}

/// Lints the root `[workspace.lints]` table sets to `allow`.
pub(crate) fn workspace_allows(workspace: &Value) -> Vec<String> {
    let tables = workspace
        .get("workspace")
        .and_then(|w| w.get("lints"))
        .and_then(Value::as_table);
    let mut out = Vec::new();
    for (tool, lints) in tables.into_iter().flatten() {
        for (lint, level) in lints.as_table().into_iter().flatten() {
            let level = level.get("level").unwrap_or(level);
            if level.as_str() == Some("allow") {
                let prefix = if tool == "rust" {
                    String::new()
                } else {
                    format!("{tool}::")
                };
                out.push(format!("{prefix}{lint}"));
            }
        }
    }
    out
}

/// `-A`, `--allow` and `--cap-lints` in `.cargo/config*` rustflags, which
/// would allow lints for every crate without a word in the source.
pub(crate) fn config_allows(root: &Path) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    for name in [".cargo/config.toml", ".cargo/config"] {
        let path = root.join(name);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("cannot read {name}: {error}")),
        };
        let flags = ["-A", "--allow", "--cap-lints"];
        for flag in flags.iter().filter(|flag| text.contains(**flag)) {
            out.push((name.to_owned(), format!("rustflags {flag}")));
        }
    }
    Ok(out)
}

pub(crate) fn dependencies(manifest: &Value, workspace: &Value) -> BTreeSet<String> {
    let mut tables: Vec<&Value> = manifest.get("dependencies").into_iter().collect();
    if let Some(targets) = manifest.get("target").and_then(Value::as_table) {
        tables.extend(targets.values().filter_map(|t| t.get("dependencies")));
    }
    let shared = workspace
        .get("workspace")
        .and_then(|w| w.get("dependencies"));
    let mut out = BTreeSet::new();
    for table in tables.into_iter().filter_map(Value::as_table) {
        for (key, spec) in table {
            let spec = if spec.get("workspace").and_then(Value::as_bool) == Some(true) {
                shared.and_then(|s| s.get(key)).unwrap_or(spec)
            } else {
                spec
            };
            if spec.get("path").is_some() {
                let package = spec.get("package").and_then(Value::as_str).unwrap_or(key);
                out.insert(package.to_owned());
            }
        }
    }
    out
}

/// Every target root with its role, from explicit tables and Cargo's
/// auto-discovery rules. A root that does not exist is an error.
pub(crate) fn targets(dir: &Path, name: &str, manifest: &Value) -> Result<Vec<Target>, String> {
    let package = manifest.get("package");
    let auto = |key: &str| package.and_then(|p| p.get(key)).and_then(Value::as_bool) != Some(false);
    let mut out = Vec::new();
    let lib = manifest
        .get("lib")
        .and_then(|l| l.get("path"))
        .and_then(Value::as_str)
        .map_or_else(|| dir.join("src/lib.rs"), |p| dir.join(p));
    if lib.is_file() {
        out.push(Target {
            path: lib,
            role: Role::Production,
            bin: None,
        });
    }
    match package.and_then(|p| p.get("build")) {
        Some(Value::String(path)) => out.push(Target {
            path: dir.join(path),
            role: Role::Build,
            bin: None,
        }),
        Some(Value::Boolean(false)) => {}
        _ if dir.join("build.rs").is_file() => {
            out.push(Target {
                path: dir.join("build.rs"),
                role: Role::Build,
                bin: None,
            });
        }
        _ => {}
    }
    let kinds = [
        ("bin", "src/bin", Role::Production, "autobins"),
        ("test", "tests", Role::Test, "autotests"),
        ("bench", "benches", Role::Test, "autobenches"),
        ("example", "examples", Role::Test, "autoexamples"),
    ];
    for (table, auto_dir, role, auto_key) in kinds {
        let is_bin = table == "bin";
        for entry in manifest
            .get(table)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let target = entry.get("name").and_then(Value::as_str).unwrap_or(name);
            let path = match entry.get("path").and_then(Value::as_str) {
                Some(path) => dir.join(path),
                None if is_bin && target == name => dir.join("src/main.rs"),
                None => default_root(&dir.join(auto_dir), target),
            };
            out.push(Target {
                path,
                role,
                bin: is_bin.then(|| target.to_owned()),
            });
        }
        if auto(auto_key) {
            if is_bin && dir.join("src/main.rs").is_file() {
                let path = dir.join("src/main.rs");
                out.push(Target {
                    path,
                    role,
                    bin: Some(name.to_owned()),
                });
            }
            for (path, stem) in discovered(&dir.join(auto_dir))? {
                out.push(Target {
                    path,
                    role,
                    bin: is_bin.then_some(stem),
                });
            }
        }
    }
    if let Some(missing) = out.iter().find(|t| !t.path.is_file()) {
        return Err(format!(
            "target root {} does not exist",
            missing.path.display()
        ));
    }
    Ok(out)
}

/// `<dir>/<name>.rs`, or `<dir>/<name>/main.rs` when only that exists.
fn default_root(dir: &Path, name: &str) -> PathBuf {
    let flat = dir.join(format!("{name}.rs"));
    let nested = dir.join(name).join("main.rs");
    if !flat.is_file() && nested.is_file() {
        nested
    } else {
        flat
    }
}

/// `<dir>/*.rs` and `<dir>/*/main.rs` with their target names, Cargo's
/// auto-discovery. Only a missing directory means no targets.
fn discovered(dir: &Path) -> Result<Vec<(PathBuf, String)>, String> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("cannot read {}: {error}", dir.display())),
    };
    let mut out = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|error| format!("{}: {error}", dir.display()))?
            .path();
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        if path.extension().is_some_and(|e| e == "rs") && path.is_file() {
            out.push((path, stem));
        } else if path.join("main.rs").is_file() {
            out.push((path.join("main.rs"), stem));
        }
    }
    out.sort();
    Ok(out)
}
