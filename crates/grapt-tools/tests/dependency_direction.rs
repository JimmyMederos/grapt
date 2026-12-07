use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use toml::Value;

// Each adapter can build on its own. Diagnostics need neither feature.
const CODEMODE: &[&str] = &[
    "grapt-types",
    "rquickjs",
    "serde",
    "serde_json",
    "thiserror",
];
const WEB: &[&str] = &[
    "htmd",
    "markup5ever_rcdom",
    "reqwest",
    "rustls",
    "rustls-platform-verifier",
    "thiserror",
    "tokio",
    "url",
];

fn feature_manifest() -> Value {
    Value::Table(
        [("codemode", CODEMODE), ("web", WEB)]
            .into_iter()
            .map(|(feature, dependencies)| {
                let dependencies = dependencies
                    .iter()
                    .map(|name| Value::String(format!("dep:{name}")))
                    .collect();
                (feature.to_owned(), Value::Array(dependencies))
            })
            .collect(),
    )
}

fn normalize_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| {
        let mut normalized = PathBuf::new();
        for component in path.components() {
            match component {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    normalized.pop();
                }
                other => normalized.push(other.as_os_str()),
            }
        }
        normalized
    })
}

fn workspace_member_dirs(root: &Path, workspace: &Value) -> BTreeMap<String, PathBuf> {
    let mut members = BTreeMap::new();
    let Some(entries) = workspace
        .get("workspace")
        .and_then(|value| value.get("members"))
        .and_then(Value::as_array)
    else {
        return members;
    };
    for entry in entries {
        let Some(rel) = entry.as_str() else {
            continue;
        };
        let member_dir = root.join(rel);
        let manifest_path = member_dir.join("Cargo.toml");
        let Ok(text) = std::fs::read_to_string(&manifest_path) else {
            continue;
        };
        let Ok(parsed) = toml::from_str::<Value>(&text) else {
            continue;
        };
        if let Some(name) = parsed
            .get("package")
            .and_then(|pkg| pkg.get("name"))
            .and_then(Value::as_str)
        {
            members.insert(name.to_owned(), normalize_path(&member_dir));
        }
    }
    members
}

fn is_workspace_member_dep(
    name: &str,
    spec: &Value,
    base_dir: &Path,
    workspace_members: &BTreeMap<String, PathBuf>,
) -> bool {
    let Some(expected_dir) = workspace_members.get(name) else {
        return false;
    };
    let Some(table) = spec.as_table() else {
        return false;
    };
    let Some(raw_path) = table.get("path").and_then(Value::as_str) else {
        return false;
    };
    !table.contains_key("version")
        && !table.contains_key("git")
        && !table.contains_key("registry")
        && normalize_path(&base_dir.join(raw_path)) == *expected_dir
}

fn resolved(key: &str, value: &Value, root: &Value) -> Result<(String, Value, bool), String> {
    let mut value = value.clone();
    let from_workspace = value.get("workspace").and_then(Value::as_bool) == Some(true);
    if from_workspace {
        let inherited = root
            .get("workspace")
            .and_then(|v| v.get("dependencies"))
            .and_then(|v| v.get(key))
            .ok_or("missing workspace dependency")?;
        let mut base = match inherited {
            Value::String(version) => {
                let mut table = toml::value::Table::new();
                table.insert("version".into(), Value::String(version.clone()));
                table
            }
            Value::Table(table) => table.clone(),
            _ => return Err("workspace dependency must be a string or table".into()),
        };
        let local = value.as_table().ok_or("dependency must be a table")?;
        for (field, value) in local {
            if field == "workspace" {
                continue;
            }
            if field == "optional" && value.as_bool() == Some(true) {
                base.insert(field.clone(), value.clone());
                continue;
            }
            if field != "features" {
                return Err("workspace override is not admitted".into());
            }
            let mut features = base
                .get("features")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            features.extend(
                value
                    .as_array()
                    .ok_or("malformed inherited features")?
                    .clone(),
            );
            base.insert("features".into(), Value::Array(features));
        }
        value = Value::Table(base);
    }
    let name = match value.get("package") {
        Some(Value::String(name)) => name.clone(),
        Some(_) => return Err("malformed package alias".into()),
        None => key.to_owned(),
    };
    Ok((name, value, from_workspace))
}

fn runtime_features(value: &Value) -> Result<(), String> {
    if value.get("version").and_then(Value::as_str) != Some("=0.13.0")
        || value.get("default-features").and_then(Value::as_bool) != Some(false)
    {
        return Err("QuickJS version/default features changed".into());
    }
    let features = value
        .get("features")
        .and_then(Value::as_array)
        .ok_or("missing runtime features")?;
    if features.len() != 1 || features[0].as_str() != Some("std") {
        return Err("QuickJS must remain std-only".into());
    }
    Ok(())
}

fn inspect(
    value: &Value,
    root: &Value,
    member_dir: &Path,
    workspace_root: &Path,
    workspace_members: &BTreeMap<String, PathBuf>,
    production: &mut BTreeSet<String>,
) -> Result<(), String> {
    let table = value.as_table().ok_or("manifest table missing")?;
    for (scope, entries) in table {
        if matches!(
            scope.as_str(),
            "dependencies" | "dev-dependencies" | "build-dependencies"
        ) {
            for (key, spec) in entries.as_table().ok_or("dependency table malformed")? {
                let (name, spec, from_workspace) = resolved(key, spec, root)?;
                let base_dir = if from_workspace {
                    workspace_root
                } else {
                    member_dir
                };
                let optional = spec.get("optional").and_then(Value::as_bool) == Some(true);
                match scope.as_str() {
                    // The exact workspace path is required even when a registry
                    // package uses the same name.
                    "dependencies"
                        if name == "grapt-types"
                            && optional
                            && is_workspace_member_dep(
                                &name,
                                &spec,
                                base_dir,
                                workspace_members,
                            ) =>
                    {
                        production.insert(name);
                    }
                    "dependencies"
                        if name != "grapt-types"
                            && optional
                            && (CODEMODE.contains(&name.as_str())
                                || WEB.contains(&name.as_str())) =>
                    {
                        if name == "rquickjs" {
                            runtime_features(&spec)?;
                        }
                        production.insert(name);
                    }
                    "dev-dependencies"
                        if matches!(name.as_str(), "tempfile" | "tokio" | "toml") => {}
                    _ => return Err(format!("unadmitted {scope} edge {name}")),
                }
            }
        } else if scope == "target" {
            for target in entries.as_table().ok_or("target table malformed")?.values() {
                inspect(
                    target,
                    root,
                    member_dir,
                    workspace_root,
                    workspace_members,
                    production,
                )?;
            }
        } else if scope == "features" && *entries != feature_manifest() {
            return Err("adapter features must enable only their own dependencies".into());
        }
    }
    Ok(())
}

fn parse(text: &str) -> Value {
    toml::from_str(text).unwrap_or_else(|error| panic!("manifest: {error}"))
}

#[test]
fn exact_production_edges_and_locked_runtime_family() {
    let member = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = member
        .parent()
        .and_then(Path::parent)
        .unwrap_or_else(|| panic!("workspace root missing"));
    let manifest = parse(
        &std::fs::read_to_string(member.join("Cargo.toml"))
            .unwrap_or_else(|error| panic!("member: {error}")),
    );
    let workspace = parse(
        &std::fs::read_to_string(root.join("Cargo.toml"))
            .unwrap_or_else(|error| panic!("workspace: {error}")),
    );
    let members = workspace_member_dirs(root, &workspace);
    let mut production = BTreeSet::new();
    inspect(
        &manifest,
        &workspace,
        member,
        root,
        &members,
        &mut production,
    )
    .unwrap_or_else(|error| panic!("dependency gate: {error}"));
    assert_eq!(
        production,
        CODEMODE
            .iter()
            .chain(WEB)
            .map(|name| (*name).to_owned())
            .collect()
    );
    assert_eq!(manifest.get("features"), Some(&feature_manifest()));
    let lock = parse(
        &std::fs::read_to_string(root.join("Cargo.lock"))
            .unwrap_or_else(|error| panic!("lock: {error}")),
    );
    let packages = lock
        .get("package")
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("lock packages missing"));
    for name in ["rquickjs", "rquickjs-core", "rquickjs-sys"] {
        let versions: Vec<_> = packages
            .iter()
            .filter(|p| p.get("name").and_then(Value::as_str) == Some(name))
            .map(|p| p.get("version").and_then(Value::as_str))
            .collect();
        assert_eq!(versions, vec![Some("0.13.0")], "runtime family pin {name}");
    }
}

#[test]
fn aliases_target_tables_build_edges_and_non_workspace_grapt_cannot_evade_gate() {
    let root = parse("[workspace.dependencies]\njs={package='rquickjs',version='=0.13.0',default-features=false,features=['std']}\n");
    let workspace_root = Path::new("/workspace");
    let member_dir = Path::new("/workspace/crates/grapt-tools");
    let members = BTreeMap::from([(
        "grapt-types".to_owned(),
        PathBuf::from("/workspace/crates/grapt-types"),
    )]);
    for text in [
        "[dependencies]\nx={package='reqwest',version='1'}",
        "[dependencies]\ngrapt-alias={package='reqwest',version='1'}",
        "[dependencies]\ngrapt-evil='1.0'",
        "[dependencies]\ngrapt-types='1.0'",
        "[dependencies]\ngrapt-types={path='../../excluded/grapt-types',optional=true}",
        "[build-dependencies]\ngrapt-types={path='../grapt-types'}",
        "[target.'cfg(windows)'.dependencies]\nx={package='tokio',version='1'}",
        "[dependencies]\njs={workspace=true,features=['loader'],optional=true}",
        "[dependencies]\nx={package='rquickjs',version='=0.13.0',features=['std'],optional=true}",
        "[features]\ncodemode=['dep:reqwest']",
        "[features]\nescape=['rquickjs/allocator']",
    ] {
        assert!(
            inspect(
                &parse(text),
                &root,
                member_dir,
                workspace_root,
                &members,
                &mut BTreeSet::new()
            )
            .is_err(),
            "mutant survived: {text}"
        );
    }
    let valid = parse("[dependencies]\njs={workspace=true,optional=true}\ngrapt-types={path='../grapt-types',optional=true}");
    let mut names = BTreeSet::new();
    inspect(
        &valid,
        &root,
        member_dir,
        workspace_root,
        &members,
        &mut names,
    )
    .unwrap_or_else(|error| panic!("valid alias: {error}"));
    assert!(names.contains("rquickjs"));
}
