//! What the shipped binaries build: the workspace crates their normal
//! dependency closure reaches and the Cargo features that closure enables.
//! A crate or feature outside it compiles only for tests and tooling, so the
//! code it gates is test support, not production weight.

use std::collections::{BTreeMap, BTreeSet};

use toml::Value;

/// The shipped binaries as `(package, binary)`. The release packager's own
/// list, `SHIPPED` in `scripts/release/shipped.py`, must name the same set.
pub(crate) const SHIPPED: [(&str, &str); 2] =
    [("grapt-app", "grapt"), ("grapt-release", "grapt-migrate")];

/// Enabled features by workspace package.
#[derive(Debug, Default)]
pub(crate) struct Shipped {
    pub(crate) features: BTreeMap<String, BTreeSet<String>>,
}

impl Shipped {
    pub(crate) fn ships(&self, package: &str) -> bool {
        self.features.contains_key(package)
    }

    /// Features `package` declares that no shipped build enables.
    pub(crate) fn unshipped(&self, package: &str, manifest: &Value) -> BTreeSet<String> {
        let enabled = self.features.get(package);
        declared(manifest)
            .into_iter()
            .filter(|feature| !enabled.is_some_and(|on| on.contains(feature)))
            .collect()
    }
}

/// Resolve the shipped closure over `manifests` (package name to manifest).
pub(crate) fn resolve(manifests: &BTreeMap<String, Value>, workspace: &Value) -> Shipped {
    let mut resolver = Resolver {
        manifests,
        workspace,
        shipped: Shipped::default(),
    };
    for (package, _) in SHIPPED {
        resolver.activate(package, true, &[]);
    }
    resolver.shipped
}

struct Resolver<'a> {
    manifests: &'a BTreeMap<String, Value>,
    workspace: &'a Value,
    shipped: Shipped,
}

impl Resolver<'_> {
    /// Build `package`, with its default features when `default`.
    fn activate(&mut self, package: &str, default: bool, features: &[String]) {
        let Some(manifest) = self.manifests.get(package) else {
            return;
        };
        let first = !self.shipped.ships(package);
        self.shipped.features.entry(package.to_owned()).or_default();
        if first {
            for (name, spec) in self.dependencies(manifest) {
                if !optional(&spec) {
                    self.follow(&name, &spec, &[]);
                }
            }
        }
        if default && declared(manifest).contains("default") {
            self.enable(package, "default");
        }
        for feature in features {
            self.enable(package, feature);
        }
    }

    fn enable(&mut self, package: &str, feature: &str) {
        let Some(manifest) = self.manifests.get(package) else {
            return;
        };
        let on = self.shipped.features.entry(package.to_owned()).or_default();
        if !on.insert(feature.to_owned()) {
            return;
        }
        let dependencies = self.dependencies(manifest);
        let entries: Vec<String> = manifest
            .get("features")
            .and_then(|f| f.get(feature))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        // A feature named after an optional dependency turns it on.
        let implicit = dependencies.iter().find(|(name, _)| name == feature);
        if let Some((name, spec)) = implicit {
            let (name, spec) = (name.clone(), spec.clone());
            self.follow(&name, &spec, &[]);
        }
        for entry in entries {
            if let Some(name) = entry.strip_prefix("dep:") {
                if let Some((name, spec)) = dependencies.iter().find(|(n, _)| n == name) {
                    let (name, spec) = (name.clone(), spec.clone());
                    self.follow(&name, &spec, &[]);
                }
            } else if let Some((name, sub)) = entry.split_once('/') {
                let weak = name.ends_with('?');
                let name = name.trim_end_matches('?');
                if let Some((name, spec)) = dependencies.iter().find(|(n, _)| n == name) {
                    let (name, spec) = (name.clone(), spec.clone());
                    let package_name = package_of(&name, &spec);
                    if weak && !self.shipped.ships(&package_name) {
                        continue;
                    }
                    self.follow(&name, &spec, &[sub.to_owned()]);
                } else {
                    self.enable(package, name);
                }
            } else {
                self.enable(package, &entry);
            }
        }
    }

    /// Build the workspace member a dependency entry names.
    fn follow(&mut self, name: &str, spec: &Value, extra: &[String]) {
        if spec.get("path").is_none() {
            return;
        }
        let default = spec.get("default-features").and_then(Value::as_bool) != Some(false);
        let mut features: Vec<String> = spec
            .get("features")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        features.extend(extra.iter().cloned());
        self.activate(&package_of(name, spec), default, &features);
    }

    /// Normal dependencies on every platform, workspace entries merged.
    fn dependencies(&self, manifest: &Value) -> Vec<(String, Value)> {
        let mut tables: Vec<&Value> = manifest.get("dependencies").into_iter().collect();
        if let Some(targets) = manifest.get("target").and_then(Value::as_table) {
            tables.extend(targets.values().filter_map(|t| t.get("dependencies")));
        }
        let shared = self
            .workspace
            .get("workspace")
            .and_then(|w| w.get("dependencies"));
        let mut out = Vec::new();
        for table in tables.into_iter().filter_map(Value::as_table) {
            for (key, spec) in table {
                out.push((key.clone(), merged(spec, shared.and_then(|s| s.get(key)))));
            }
        }
        out
    }
}

/// A `workspace = true` entry with the workspace's own spec under it.
fn merged(spec: &Value, shared: Option<&Value>) -> Value {
    let inherits = spec.get("workspace").and_then(Value::as_bool) == Some(true);
    let (Some(shared), true) = (shared, inherits) else {
        return spec.clone();
    };
    let mut out = match shared {
        Value::Table(table) => table.clone(),
        other => {
            let mut table = toml::map::Map::new();
            table.insert("version".to_owned(), other.clone());
            table
        }
    };
    if let Some(local) = spec.as_table() {
        for (key, value) in local {
            if key == "features" {
                let mut features = out
                    .get("features")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                features.extend(value.as_array().cloned().unwrap_or_default());
                out.insert(key.clone(), Value::Array(features));
            } else if key != "workspace" {
                out.insert(key.clone(), value.clone());
            }
        }
    }
    Value::Table(out)
}

fn optional(spec: &Value) -> bool {
    spec.get("optional").and_then(Value::as_bool) == Some(true)
}

fn package_of(name: &str, spec: &Value) -> String {
    spec.get("package")
        .and_then(Value::as_str)
        .unwrap_or(name)
        .to_owned()
}

fn declared(manifest: &Value) -> BTreeSet<String> {
    manifest
        .get("features")
        .and_then(Value::as_table)
        .map(|table| table.keys().cloned().collect())
        .unwrap_or_default()
}
