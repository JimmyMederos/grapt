//! Workspace source census shared by the structural laws: every member
//! crate, each file its targets compile with its role, the production view
//! of each production file, and each file's line weight.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use proc_macro2::TokenStream;

use super::cargo_targets::{self, Target};
use super::line_weight::{weigh, Lines};
use super::module_tree::{normalize, read_source, ModuleDir, Parsed, Walker};
use super::shipped::Shipped;
use super::test_code::{strip, testkit_ranges};
use super::test_doubles::double_word;

/// Ordered so that the strongest classification wins when two targets
/// compile the same file.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Role {
    Test,
    Build,
    Production,
}

pub(crate) struct SourceFile {
    /// Repository-relative, `/`-separated.
    pub(crate) path: String,
    pub(crate) role: Role,
    /// The file with every test-only item removed; `None` for test files.
    pub(crate) production: Option<syn::File>,
    /// Weighed lines: code tokens plus doctest lines.
    pub(crate) code_lines: usize,
    /// The subset of `code_lines` that is test code.
    pub(crate) test_lines: usize,
    /// Production lines that only tests build: a crate or feature no
    /// shipped binary enables, or a file named as a test double.
    pub(crate) testkit_lines: usize,
    /// The file's module path in each production target that compiles it,
    /// as `(target, path)`; the target is `lib` or `bin <name>`.
    pub(crate) modules: Vec<(String, Vec<String>)>,
}

pub(crate) struct MemberCrate {
    pub(crate) name: String,
    pub(crate) dir: String,
    /// Workspace members this crate names as normal (non-dev) dependencies.
    pub(crate) dependencies: BTreeSet<String>,
    pub(crate) files: Vec<SourceFile>,
    /// `.rs` files under `src/` that no target compiles.
    pub(crate) orphans: Vec<String>,
    /// Production binaries as `(name, repository-relative root)`.
    pub(crate) bins: Vec<(String, String)>,
    pub(crate) inherits_workspace_lints: bool,
    /// Production `#[path]` values containing `..`, as `(declaring file, path)`.
    pub(crate) upward_paths: Vec<(String, String)>,
}

pub(crate) struct Workspace {
    pub(crate) crates: Vec<MemberCrate>,
    /// Lints allowed outside source files, as `(file, lint)`.
    pub(crate) config_allows: Vec<(String, String)>,
}

pub(crate) fn load(root: &Path) -> Result<Workspace, String> {
    let root = &normalize(root);
    let manifest = cargo_targets::read_toml(&root.join("Cargo.toml"))?;
    let members = manifest
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(toml::Value::as_array)
        .ok_or("Cargo.toml: workspace.members must be an array")?;
    let mut manifests = BTreeMap::new();
    let mut dirs = Vec::new();
    for member in members {
        let dir = member
            .as_str()
            .filter(|dir| !dir.contains('*'))
            .ok_or("Cargo.toml: workspace members must be literal paths")?;
        let member_manifest = cargo_targets::read_toml(&root.join(dir).join("Cargo.toml"))?;
        let name = cargo_targets::package_name(dir, &member_manifest)?;
        dirs.push((dir, name.clone()));
        manifests.insert(name, member_manifest);
    }
    let shipped = super::shipped::resolve(&manifests, &manifest);
    let mut crates = Vec::new();
    for (dir, name) in dirs {
        let member_manifest = manifests
            .get(&name)
            .ok_or_else(|| format!("{dir}: manifest was not read"))?;
        crates.push(load_member(
            root,
            dir,
            (&manifest, member_manifest),
            &shipped,
        )?);
    }
    let names: BTreeSet<String> = crates.iter().map(|c| c.name.clone()).collect();
    for member in &mut crates {
        member.dependencies.retain(|dep| names.contains(dep));
    }
    let mut config_allows = cargo_targets::config_allows(root)?;
    config_allows.extend(
        cargo_targets::workspace_allows(&manifest)
            .into_iter()
            .map(|lint| ("Cargo.toml".to_owned(), lint)),
    );
    Ok(Workspace {
        crates,
        config_allows,
    })
}

fn load_member(
    root: &Path,
    dir: &str,
    (workspace, manifest): (&toml::Value, &toml::Value),
    shipped: &Shipped,
) -> Result<MemberCrate, String> {
    let crate_dir = root.join(dir);
    let name = cargo_targets::package_name(dir, manifest)?;
    let targets = cargo_targets::targets(&crate_dir, &name, manifest)?;
    let mut walker = Walker {
        unshipped: shipped.unshipped(&name, manifest),
        ..Walker::default()
    };
    // A crate no shipped binary builds is test tooling throughout.
    let unshipped_crate = !shipped.ships(&name);
    for (index, target) in targets.iter().enumerate() {
        walker.target = index;
        walker.walk(
            &target.path,
            target.role,
            ModuleDir::of_root(&target.path),
            (unshipped_crate, Vec::new()),
        )?;
    }
    // Production targets by index: the library, then each binary.
    let labels: Vec<Option<String>> = targets
        .iter()
        .map(|target| match (&target.bin, target.role) {
            (Some(bin), Role::Production) => Some(format!("bin {bin}")),
            (None, Role::Production) => Some("lib".to_owned()),
            _ => None,
        })
        .collect();
    let bins = bins(root, &targets)?;
    let mut upward_paths = Vec::new();
    for (file, paths) in &walker.upward {
        let file = relative(root, file)?;
        upward_paths.extend(paths.iter().map(|path| (file.clone(), path.clone())));
    }
    let (files, orphans) = finish(walker, root, &crate_dir, &labels)?;
    Ok(MemberCrate {
        name,
        dir: dir.to_owned(),
        dependencies: cargo_targets::dependencies(manifest, workspace),
        files,
        orphans,
        bins,
        inherits_workspace_lints: cargo_targets::inherits_workspace_lints(manifest),
        upward_paths,
    })
}

fn bins(root: &Path, targets: &[Target]) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    for target in targets {
        if let Some(bin) = &target.bin {
            let entry = (bin.clone(), relative(root, &normalize(&target.path))?);
            if !out.contains(&entry) {
                out.push(entry);
            }
        }
    }
    Ok(out)
}

pub(crate) fn relative(root: &Path, path: &Path) -> Result<String, String> {
    path.strip_prefix(root)
        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
        .map_err(|_| format!("{} is outside the workspace", path.display()))
}

/// Classifies every reached file, then sorts the crate's other `.rs` files
/// into `src/` orphans and test assets (compile-fail cases, fixtures).
fn finish(
    mut walker: Walker,
    root: &Path,
    crate_dir: &Path,
    labels: &[Option<String>],
) -> Result<(Vec<SourceFile>, Vec<String>), String> {
    let mut files = Vec::new();
    let src = crate_dir.join("src");
    for (path, role) in &walker.reached {
        let parsed = walker
            .parsed
            .remove(path)
            .ok_or_else(|| format!("{} was reached but never parsed", path.display()))?;
        // A production file named as a test double is test support.
        let named_double = path.strip_prefix(&src).is_ok_and(|inner| {
            let inner = inner.to_string_lossy().replace('\\', "/");
            double_word(&inner.trim_end_matches(".rs").to_ascii_lowercase()).is_some()
        });
        let kit = walker.testkit.get(path).copied().unwrap_or(false) || named_double;
        let mut file = classify(
            relative(root, path)?,
            *role,
            parsed,
            (kit, &walker.unshipped),
        );
        file.modules = walker
            .modules
            .get(path)
            .into_iter()
            .flatten()
            .filter_map(|(target, module)| {
                let label = labels.get(*target).cloned().flatten()?;
                Some((label, module.clone()))
            })
            .collect();
        files.push(file);
    }
    let mut orphans = Vec::new();
    let mut all = Vec::new();
    collect_rust_files(crate_dir, &mut all)?;
    for path in all
        .into_iter()
        .filter(|p| !walker.reached.contains_key(&normalize(p)))
    {
        let rel = relative(root, &path)?;
        if path.starts_with(&src) {
            orphans.push(rel);
        } else {
            let lines = asset_lines(&path)?;
            files.push(SourceFile {
                path: rel,
                role: Role::Test,
                production: None,
                code_lines: lines,
                test_lines: lines,
                testkit_lines: 0,
                modules: Vec::new(),
            });
        }
    }
    Ok((files, orphans))
}

fn classify(
    path: String,
    role: Role,
    parsed: Parsed,
    (kit, unshipped): (bool, &BTreeSet<String>),
) -> SourceFile {
    let Lines { code, doctest, .. } = weigh(parsed.tokens);
    let total = code.len() + doctest.len();
    if role == Role::Test {
        return SourceFile {
            path,
            role,
            production: None,
            code_lines: total,
            test_lines: total,
            testkit_lines: 0,
            modules: Vec::new(),
        };
    }
    let mut ast = parsed.ast;
    let ranges = strip(&mut ast);
    let within = |ranges: &[(usize, usize)], line: &usize| {
        ranges.iter().any(|(lo, hi)| (lo..=hi).contains(&line))
    };
    let stripped = code.iter().filter(|line| within(&ranges, line)).count();
    let test_lines = stripped + doctest.len();
    let testkit_lines = if kit {
        total - test_lines
    } else {
        let gated = testkit_ranges(&ast, unshipped);
        code.iter()
            .filter(|line| !within(&ranges, line) && within(&gated, line))
            .count()
    };
    SourceFile {
        path,
        role,
        production: Some(ast),
        code_lines: total,
        test_lines,
        testkit_lines,
        modules: Vec::new(),
    }
}

/// A test asset no target compiles directly, weighed but never parsed.
fn asset_lines(path: &Path) -> Result<usize, String> {
    let text = read_source(path)?;
    Ok(match TokenStream::from_str(&text) {
        Ok(tokens) => {
            let lines = weigh(tokens);
            lines.code.len() + lines.doctest.len()
        }
        // A deliberately unlexable fixture still weighs its non-blank lines.
        Err(_) => text.lines().filter(|l| !l.trim().is_empty()).count(),
    })
}

fn collect_rust_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries =
        fs::read_dir(dir).map_err(|error| format!("cannot read {}: {error}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("{}: {error}", dir.display()))?;
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|error| format!("cannot stat {}: {error}", path.display()))?;
        if kind.is_symlink() {
            return Err(format!("source census refuses link {}", path.display()));
        }
        if kind.is_dir() && entry.file_name() != "target" {
            collect_rust_files(&path, out)?;
        } else if kind.is_file() && path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
    Ok(())
}
