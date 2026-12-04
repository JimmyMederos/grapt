//! Workspace law: every crate's workspace dependencies are an exact, reviewed list.
//!
//! Cargo itself resolves the graph (`resolve.nodes` of `cargo metadata`, every
//! feature on), so renamed, workspace-inherited, target-specific, optional and
//! patched dependencies all appear as the package they build; no manifest
//! spelling can hide an edge. Adding a crate or
//! an edge is an edit to `crate-graph.json` that review sees, which keeps lower
//! crates from reaching upward. Every member must also inherit the workspace
//! lint set, which carries the structure limits.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

const GRAPH: &str = "tests/crate-graph.json";

#[derive(Debug, Default, PartialEq, Eq)]
struct Edges {
    deps: BTreeSet<String>,
    build: BTreeSet<String>,
    dev: BTreeSet<String>,
}

type Graph = BTreeMap<String, Edges>;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn packages(metadata: &Value) -> Result<&Vec<Value>, String> {
    metadata["packages"]
        .as_array()
        .ok_or_else(|| "cargo metadata has no packages array".to_owned())
}

fn text<'a>(value: &'a Value, label: &str) -> Result<&'a str, String> {
    value
        .as_str()
        .ok_or_else(|| format!("{label} is not a string"))
}

/// Cargo's resolution of the workspace at `root`, offline. Both graph laws
/// read `resolve.nodes`, so a registry name patched onto a workspace crate
/// resolves to the member it builds. Every feature is on, so an optional edge
/// counts; `--locked` keeps the law from rewriting the lock it reads.
fn metadata(root: &Path, locked: bool) -> Result<Value, Box<dyn Error>> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = Command::new(cargo);
    command.current_dir(root).args([
        "metadata",
        "--format-version",
        "1",
        "--offline",
        "--all-features",
    ]);
    if locked {
        command.arg("--locked");
    }
    let output = command.output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("cargo metadata failed: {stderr}").into());
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

/// The workspace member package ids.
fn members(metadata: &Value) -> Result<BTreeSet<String>, String> {
    metadata["workspace_members"]
        .as_array()
        .ok_or("cargo metadata has no workspace_members")?
        .iter()
        .map(|id| text(id, "workspace_members entry").map(str::to_owned))
        .collect()
}

/// The resolved graph, restricted to edges between workspace members. A
/// package outside the workspace that shares a member's name is refused, so a
/// path or patch cannot stand an impostor in for a reviewed crate. A dev edge
/// that is also a normal edge is recorded once, as normal.
fn resolved(metadata: &Value) -> Result<Graph, String> {
    let id = |value: &Value| text(value, "package id").map(str::to_owned);
    let members = members(metadata)?;
    let mut names = BTreeMap::new();
    for package in packages(metadata)? {
        names.insert(id(&package["id"])?, id(&package["name"])?);
    }
    let name = |id: &String| {
        names
            .get(id)
            .cloned()
            .ok_or(format!("unknown package {id}"))
    };
    let member_names = members
        .iter()
        .map(name)
        .collect::<Result<BTreeSet<_>, _>>()?;
    let nodes = metadata["resolve"]["nodes"]
        .as_array()
        .ok_or("cargo metadata has no resolved graph")?;
    let mut graph = Graph::new();
    for node in nodes {
        let node_id = id(&node["id"])?;
        if !members.contains(&node_id) {
            continue;
        }
        let edges = graph.entry(name(&node_id)?).or_default();
        for dependency in node["deps"].as_array().ok_or("node deps is not an array")? {
            let target = id(&dependency["pkg"])?;
            if !members.contains(&target) {
                let outside = name(&target)?;
                if member_names.contains(&outside) {
                    return Err(format!(
                        "{}: dependency {outside} shares a workspace member name but resolves \
                         outside the workspace member ({target})",
                        name(&node_id)?
                    ));
                }
                continue;
            }
            let kinds = dependency["dep_kinds"]
                .as_array()
                .ok_or("dependency has no dep_kinds")?;
            for kind in kinds {
                let set = match kind["kind"].as_str() {
                    None => &mut edges.deps,
                    Some("build") => &mut edges.build,
                    Some("dev") => &mut edges.dev,
                    Some(other) => return Err(format!("unknown dependency kind {other}")),
                };
                set.insert(name(&target)?);
            }
        }
        let deps = edges.deps.clone();
        edges.dev.retain(|name| !deps.contains(name));
    }
    Ok(graph)
}

fn listed(source: &str) -> Result<Graph, String> {
    let document: Value = serde_json::from_str(source).map_err(|e| format!("{GRAPH}: {e}"))?;
    let crates = document["crates"]
        .as_object()
        .ok_or_else(|| format!("{GRAPH}: crates must be an object"))?;
    let names = |value: &Value, label: &str| -> Result<BTreeSet<String>, String> {
        value
            .as_array()
            .ok_or_else(|| format!("{GRAPH}: {label} must be an array"))?
            .iter()
            .map(|name| text(name, label).map(str::to_owned))
            .collect()
    };
    crates
        .iter()
        .map(|(name, edges)| {
            let build = match edges.get("build") {
                Some(value) => names(value, &format!("{name}.build"))?,
                None => BTreeSet::new(),
            };
            Ok((
                name.clone(),
                Edges {
                    deps: names(&edges["deps"], &format!("{name}.deps"))?,
                    build,
                    dev: names(&edges["dev"], &format!("{name}.dev"))?,
                },
            ))
        })
        .collect()
}

fn differences(actual: &Graph, listed: &Graph) -> Vec<String> {
    let mut problems = Vec::new();
    for (name, now) in actual {
        let Some(allowed) = listed.get(name) else {
            problems.push(format!("{name}: new crate; add it to {GRAPH}"));
            continue;
        };
        for (kind, now, allowed) in [
            ("deps", &now.deps, &allowed.deps),
            ("build", &now.build, &allowed.build),
            ("dev", &now.dev, &allowed.dev),
        ] {
            for added in now.difference(allowed) {
                problems.push(format!(
                    "{name}: new {kind} edge to {added}; add it to {GRAPH} for review"
                ));
            }
            for gone in allowed.difference(now) {
                problems.push(format!(
                    "{name}: no longer uses {gone} ({kind}); remove it from {GRAPH}"
                ));
            }
        }
    }
    for name in listed.keys().filter(|name| !actual.contains_key(*name)) {
        problems.push(format!(
            "{name}: not a workspace member; remove it from {GRAPH}"
        ));
    }
    problems
}

#[test]
fn workspace_dependencies_match_the_reviewed_graph() -> Result<(), Box<dyn Error>> {
    let root = workspace_root();
    let source = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(GRAPH))?;
    let problems = differences(&resolved(&metadata(&root, true)?)?, &listed(&source)?);
    if problems.is_empty() {
        return Ok(());
    }
    Err(problems.join("\n").into())
}

/// Thin client and UI crates: they observe and drive the product only
/// through the versioned wire surface, embedded or remote.
const THIN_CLIENTS: &[&str] = &[
    "grapt-client-transport",
    "grapt-client",
    "grapt-tui",
    "grapt-cli",
];

/// Engine and product crates no thin client may build against.
const ENGINE: &[&str] = &[
    "grapt-product",
    "grapt-runtime",
    "grapt-store",
    "grapt-inbox",
    "grapt-session",
    "grapt-event",
    "grapt-mcp",
    "grapt-sandbox",
];

/// The one crate that assembles thin clients and the engine into a single
/// process. Nothing builds against it, and no other crate builds both.
const ASSEMBLY: &str = "grapt-app";

/// Every engine crate `client` builds against, with the path that reaches it.
/// The client's own normal, build and dev edges count; past the first hop only
/// normal and build edges do, since a dependency's dev edges never build here.
fn engine_paths(graph: &Graph, client: &str) -> Vec<String> {
    let reached = reached(graph, client, true);
    ENGINE
        .iter()
        .filter_map(|engine| reached.get(*engine).cloned())
        .collect()
}

/// Every crate `from` builds against, itself included, with the path that
/// reaches it. Its own dev edges count only `with_dev`.
fn reached(graph: &Graph, from: &str, with_dev: bool) -> BTreeMap<String, String> {
    let mut reached = BTreeMap::from([(from.to_owned(), from.to_owned())]);
    let mut queue = std::collections::VecDeque::from([from.to_owned()]);
    while let Some(name) = queue.pop_front() {
        let Some(edges) = graph.get(&name) else {
            continue;
        };
        let path = reached.get(&name).cloned().unwrap_or_default();
        let dev = if with_dev && name == from {
            Some(&edges.dev)
        } else {
            None
        };
        for target in edges
            .deps
            .iter()
            .chain(&edges.build)
            .chain(dev.into_iter().flatten())
        {
            if !reached.contains_key(target) {
                reached.insert(target.clone(), format!("{path} -> {target}"));
                queue.push_back(target.clone());
            }
        }
    }
    reached
}

/// Breaches of the assembly's place: a crate building against it, or another
/// crate whose product build joins a thin client with the engine. Tests may
/// still drive the product through a client.
fn assembly_violations(graph: &Graph) -> Vec<String> {
    let mut problems = Vec::new();
    if !graph.contains_key(ASSEMBLY) {
        problems.push(format!(
            "{ASSEMBLY}: not a workspace member; update the assembly law"
        ));
    }
    for (name, edges) in graph {
        let targets = edges.deps.iter().chain(&edges.build).chain(&edges.dev);
        if targets.into_iter().any(|target| target == ASSEMBLY) {
            problems.push(format!("{name}: builds against the assembly {ASSEMBLY}"));
        }
        if name == ASSEMBLY {
            continue;
        }
        let reached = reached(graph, name, false);
        let client = THIN_CLIENTS
            .iter()
            .find_map(|crate_name| reached.get(*crate_name));
        let engine = ENGINE
            .iter()
            .find_map(|crate_name| reached.get(*crate_name));
        if let (Some(client), Some(engine)) = (client, engine) {
            problems.push(format!(
                "only {ASSEMBLY} joins a client with the engine: {client} and {engine}"
            ));
        }
    }
    problems
}

/// Boundary breaches across `clients`. A name missing from the graph is a
/// breach too, so a rename cannot leave the law checking nothing.
fn boundary_violations(graph: &Graph, clients: &[&str]) -> Vec<String> {
    let mut problems: Vec<String> = clients
        .iter()
        .chain(ENGINE)
        .filter(|name| !graph.contains_key(**name))
        .map(|name| format!("{name}: not a workspace member; update the embedded-boundary law"))
        .collect();
    for client in clients {
        problems.extend(
            engine_paths(graph, client)
                .into_iter()
                .map(|path| format!("embedded boundary crossed: {path}")),
        );
    }
    problems
}

#[test]
fn thin_clients_never_reach_the_engine() -> Result<(), Box<dyn Error>> {
    let graph = resolved(&metadata(&workspace_root(), true)?)?;
    let problems = boundary_violations(&graph, THIN_CLIENTS);
    if problems.is_empty() {
        return Ok(());
    }
    Err(problems.join("\n").into())
}

#[test]
fn only_the_assembly_joins_clients_and_the_engine() -> Result<(), Box<dyn Error>> {
    let graph = resolved(&metadata(&workspace_root(), true)?)?;
    let problems = assembly_violations(&graph);
    if problems.is_empty() {
        return Ok(());
    }
    Err(problems.join("\n").into())
}

/// Features that build test doubles into a crate: `(crate, feature)`. Only a
/// dev-dependency may enable one, so no product build ever contains it.
const TEST_ONLY_FEATURES: &[(&str, &str)] = &[("grapt-client", "test-double")];

/// Every way a product build could enable a test-only feature: a normal or
/// build dependency naming it, a feature forwarding it, or its own crate's
/// default set.
fn test_only_feature_leaks(metadata: &Value) -> Result<Vec<String>, String> {
    let mut leaks = Vec::new();
    for package in packages(metadata)? {
        let name = text(&package["name"], "package name")?;
        for (owner, feature) in TEST_ONLY_FEATURES {
            let forwarded = [format!("{owner}/{feature}"), format!("{owner}?/{feature}")];
            for dependency in package["dependencies"].as_array().into_iter().flatten() {
                let dev = dependency["kind"].as_str() == Some("dev");
                let named = text(&dependency["name"], "dependency name")? == *owner;
                let enables = dependency["features"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|enabled| enabled.as_str() == Some(feature));
                if named && enables && !dev {
                    leaks.push(format!(
                        "{name}: a product dependency enables {owner}/{feature}"
                    ));
                }
            }
            let features = package["features"].as_object().into_iter().flatten();
            for (declared, enables) in features {
                let enables = enables.as_array().into_iter().flatten();
                let leaked = enables.filter_map(Value::as_str).any(|enabled| {
                    forwarded.iter().any(|forward| forward == enabled)
                        || (name == *owner && declared == "default" && enabled == *feature)
                });
                if leaked {
                    leaks.push(format!(
                        "{name}: feature {declared} enables {owner}/{feature}"
                    ));
                }
            }
        }
    }
    Ok(leaks)
}

#[test]
fn test_only_features_stay_out_of_product_builds() -> Result<(), Box<dyn Error>> {
    let leaks = test_only_feature_leaks(&metadata(&workspace_root(), true)?)?;
    if leaks.is_empty() {
        return Ok(());
    }
    Err(leaks.join("\n").into())
}

#[test]
fn a_product_edge_or_feature_enabling_a_test_double_fails_closed() -> Result<(), String> {
    let dependency = |kind: Value| serde_json::json!({"name": "grapt-client", "kind": kind, "features": ["test-double"]});
    let metadata = serde_json::json!({"packages": [
        {"name": "dev-only", "dependencies": [dependency(Value::from("dev"))], "features": {}},
        {"name": "product", "dependencies": [dependency(Value::Null)], "features": {}},
        {"name": "forwarding", "dependencies": [],
         "features": {"doubles": ["grapt-client/test-double"]}},
        {"name": "grapt-client", "dependencies": [],
         "features": {"default": ["test-double"], "test-double": []}},
    ]});
    assert_eq!(
        test_only_feature_leaks(&metadata)?,
        [
            "product: a product dependency enables grapt-client/test-double",
            "forwarding: feature doubles enables grapt-client/test-double",
            "grapt-client: feature default enables grapt-client/test-double",
        ]
    );
    Ok(())
}

#[test]
fn every_member_inherits_the_workspace_lints() -> Result<(), Box<dyn Error>> {
    let metadata = metadata(&workspace_root(), true)?;
    let members = members(&metadata)?;
    let mut missing = Vec::new();
    for package in packages(&metadata)? {
        if !members.contains(text(&package["id"], "package id")?) {
            continue;
        }
        let manifest = std::fs::read_to_string(text(&package["manifest_path"], "manifest_path")?)?;
        let parsed: toml::Value = toml::from_str(&manifest)?;
        let inherits = parsed
            .get("lints")
            .and_then(|lints| lints.get("workspace"))
            .and_then(toml::Value::as_bool);
        if inherits != Some(true) {
            missing.push(text(&package["name"], "package name")?.to_owned());
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    Err(format!("these crates must declare `[lints] workspace = true`: {missing:?}").into())
}

#[test]
fn new_edges_and_stale_entries_are_both_reported() {
    let set = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
    let actual = Graph::from([
        (
            "low".to_owned(),
            Edges {
                deps: set(&["high"]),
                build: set(&["high"]),
                dev: set(&[]),
            },
        ),
        ("high".to_owned(), Edges::default()),
    ]);
    let listed = Graph::from([
        (
            "low".to_owned(),
            Edges {
                deps: set(&[]),
                build: set(&[]),
                dev: set(&["gone"]),
            },
        ),
        ("high".to_owned(), Edges::default()),
        ("removed".to_owned(), Edges::default()),
    ]);
    let problems = differences(&actual, &listed);
    assert_eq!(problems.len(), 4, "{problems:?}");
    assert!(problems[0].contains("new deps edge to high"));
    assert!(problems[1].contains("new build edge to high"));
    assert!(problems[2].contains("no longer uses gone"));
    assert!(problems[3].contains("removed: not a workspace member"));
}

#[test]
fn out_of_workspace_path_crate_sharing_member_name_is_rejected() {
    let types = "path+file:///workspace/crates/grapt-types#0.1.0";
    let schema = "path+file:///workspace/crates/grapt-schema#0.1.0";
    let impostor = "path+file:///workspace/excluded/grapt-types#0.1.0";
    let metadata = serde_json::json!({
        "workspace_members": [types, schema],
        "packages": [
            {"id": types, "name": "grapt-types"},
            {"id": schema, "name": "grapt-schema"},
            {"id": impostor, "name": "grapt-types"}
        ],
        "resolve": {"nodes": [
            {"id": types, "deps": []},
            {"id": schema, "deps": [
                {"name": "grapt_types", "pkg": impostor, "dep_kinds": [{"kind": null, "target": null}]}
            ]},
            {"id": impostor, "deps": []}
        ]}
    });
    assert!(resolved(&metadata).is_err_and(|err| err.contains("outside the workspace member")));
}

fn engine_fixture(client: Edges, middle: Edges) -> Graph {
    let mut graph: Graph = ENGINE
        .iter()
        .map(|name| ((*name).to_owned(), Edges::default()))
        .collect();
    graph.insert("client".to_owned(), client);
    graph.insert("middle".to_owned(), middle);
    graph
}

#[test]
fn direct_and_transitive_engine_edges_fail_closed() {
    let set = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
    let direct = engine_fixture(
        Edges {
            build: set(&["grapt-store"]),
            ..Edges::default()
        },
        Edges::default(),
    );
    assert_eq!(
        boundary_violations(&direct, &["client"]),
        ["embedded boundary crossed: client -> grapt-store"]
    );
    let transitive = engine_fixture(
        Edges {
            dev: set(&["middle"]),
            ..Edges::default()
        },
        Edges {
            deps: set(&["grapt-session"]),
            dev: set(&["grapt-runtime"]),
            ..Edges::default()
        },
    );
    assert_eq!(
        boundary_violations(&transitive, &["client"]),
        ["embedded boundary crossed: client -> middle -> grapt-session"]
    );
    assert_eq!(
        boundary_violations(&transitive, &["renamed"]),
        ["renamed: not a workspace member; update the embedded-boundary law"]
    );
}

#[test]
fn a_second_assembly_or_a_dependent_of_it_fails_closed() {
    let set = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
    let mut graph = engine_fixture(
        Edges {
            deps: set(&["grapt-cli", "middle"]),
            ..Edges::default()
        },
        Edges {
            deps: set(&["grapt-product"]),
            dev: set(&[ASSEMBLY]),
            ..Edges::default()
        },
    );
    graph.insert("grapt-cli".to_owned(), Edges::default());
    assert_eq!(
        assembly_violations(&graph),
        [
            format!("{ASSEMBLY}: not a workspace member; update the assembly law"),
            format!(
                "only {ASSEMBLY} joins a client with the engine: client -> grapt-cli and client -> middle -> grapt-product"
            ),
            format!("middle: builds against the assembly {ASSEMBLY}"),
        ]
    );
}

/// A scratch directory this test created, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    /// Create a fresh directory exclusively. An existing path is never
    /// adopted, so the guard only ever removes what this test made.
    fn create(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let base = std::env::temp_dir();
        for attempt in 0..1000_u32 {
            let root = base.join(format!("{prefix}-{}-{attempt}", std::process::id()));
            match std::fs::create_dir(&root) {
                Ok(()) => return Ok(Self(root)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        }
        Err(format!("no free {prefix} scratch directory").into())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A real workspace whose `client` crate reaches `grapt-store` through a
/// registry name `[patch.crates-io]` points back at the member (declared in
/// `patched_table`), and `grapt-session` through a non-default optional edge.
fn engine_workspace(
    prefix: &str,
    client: &str,
    patched_table: &str,
) -> Result<Scratch, Box<dyn Error>> {
    let scratch = Scratch::create(prefix)?;
    let package = |name: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n")
    };
    let members = [
        (
            "",
            "[workspace]\nmembers = [\"client\", \"store\", \"session\"]\nresolver = \"2\"\n\n\
             [patch.crates-io]\ngrapt-store = { path = \"store\" }\n"
                .to_owned(),
        ),
        (
            "client",
            format!(
                "{}\n[dependencies]\nsession = {{ package = \"grapt-session\", path = \"../session\", optional = true }}\n\n\
                 {patched_table}\nstore = {{ package = \"grapt-store\", version = \"0.1\" }}\n",
                package(client)
            ),
        ),
        ("store", package("grapt-store")),
        ("session", package("grapt-session")),
    ];
    for (dir, manifest) in members {
        let member = scratch.0.join(dir);
        std::fs::create_dir_all(member.join("src"))?;
        if !dir.is_empty() {
            std::fs::write(member.join("src/lib.rs"), "")?;
        }
        std::fs::write(member.join("Cargo.toml"), manifest)?;
    }
    Ok(scratch)
}

#[test]
fn patched_and_optional_engine_edges_fail_closed() -> Result<(), Box<dyn Error>> {
    let scratch = engine_workspace(
        "grapt-boundary",
        "grapt-cli",
        "[target.'cfg(windows)'.dependencies]",
    )?;
    let graph = resolved(&metadata(&scratch.0, false)?)?;
    assert_eq!(
        engine_paths(&graph, "grapt-cli"),
        ["grapt-cli -> grapt-store", "grapt-cli -> grapt-session"]
    );
    Ok(())
}

#[test]
fn patched_and_optional_member_edges_are_unreviewed_edges() -> Result<(), Box<dyn Error>> {
    let scratch = engine_workspace("grapt-reviewed", "grapt-cli", "[build-dependencies]")?;
    let actual = resolved(&metadata(&scratch.0, false)?)?;
    let listed: Graph = ["grapt-cli", "grapt-store", "grapt-session"]
        .into_iter()
        .map(|name| (name.to_owned(), Edges::default()))
        .collect();
    let problems = differences(&actual, &listed);
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert!(problems[0].contains("grapt-cli: new deps edge to grapt-session"));
    assert!(problems[1].contains("grapt-cli: new build edge to grapt-store"));
    Ok(())
}
