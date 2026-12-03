//! The structural gate behind this crate's one architectural claim: its
//! resolved workspace closure never reaches the engine.
//!
//! The graph is Cargo's own resolution (`resolve.nodes` of `cargo metadata`),
//! not the declared tables, so renames, target-specific tables and registry
//! names patched onto a workspace crate all resolve to the package they build.
//! Every normal, build and dev edge of this crate is followed, then the normal
//! and build edges of each workspace crate it reaches.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::error::Error;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

const ROOT: &str = "grapt-client";

/// Engine and product crates a client must never build against.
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

/// Workspace edges per member: `(dependency, is_dev)`.
type Graph = BTreeMap<String, Vec<(String, bool)>>;

/// Resolve the workspace at `root` offline with every feature on, so an
/// optional edge counts. `--locked` keeps the law from ever rewriting the lock
/// it reads.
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

/// The resolved graph, restricted to edges between workspace members.
fn graph(metadata: &Value) -> Result<Graph, String> {
    let text = |value: &Value| {
        value
            .as_str()
            .map(str::to_owned)
            .ok_or("id is not a string")
    };
    let members = metadata["workspace_members"]
        .as_array()
        .ok_or("cargo metadata has no workspace_members")?
        .iter()
        .map(text)
        .collect::<Result<BTreeSet<_>, _>>()?;
    let mut names = BTreeMap::new();
    for package in metadata["packages"].as_array().ok_or("no packages array")? {
        names.insert(text(&package["id"])?, text(&package["name"])?);
    }
    let name = |id: &String| {
        names
            .get(id)
            .cloned()
            .ok_or(format!("unknown package {id}"))
    };
    let mut graph = Graph::new();
    let nodes = metadata["resolve"]["nodes"]
        .as_array()
        .ok_or("cargo metadata has no resolved graph")?;
    for node in nodes {
        let id = text(&node["id"])?;
        if !members.contains(&id) {
            continue;
        }
        let edges = graph.entry(name(&id)?).or_default();
        for dependency in node["deps"].as_array().ok_or("node deps is not an array")? {
            let target = text(&dependency["pkg"])?;
            if !members.contains(&target) {
                continue;
            }
            let kinds = dependency["dep_kinds"]
                .as_array()
                .ok_or("dependency has no dep_kinds")?;
            for kind in kinds {
                let dev = match kind["kind"].as_str() {
                    None | Some("build") => false,
                    Some("dev") => true,
                    Some(other) => return Err(format!("unknown dependency kind {other}")),
                };
                edges.push((name(&target)?, dev));
            }
        }
    }
    Ok(graph)
}

/// Each engine crate `root` reaches, with the edge path that reaches it.
fn engine_paths(graph: &Graph, root: &str) -> Result<Vec<String>, String> {
    if !graph.contains_key(root) {
        return Err(format!("{root} is not a workspace member"));
    }
    let mut reached = BTreeMap::from([(root.to_owned(), root.to_owned())]);
    let mut queue = VecDeque::from([root.to_owned()]);
    while let Some(name) = queue.pop_front() {
        let path = reached.get(&name).cloned().unwrap_or_default();
        for (target, dev) in graph.get(&name).into_iter().flatten() {
            // Dev edges count only on the crate whose tests build them.
            if (*dev && name != root) || reached.contains_key(target) {
                continue;
            }
            reached.insert(target.clone(), format!("{path} -> {target}"));
            queue.push_back(target.clone());
        }
    }
    Ok(ENGINE
        .iter()
        .filter_map(|engine| reached.get(*engine).cloned())
        .collect())
}

#[test]
fn the_client_never_reaches_the_engine() -> Result<(), Box<dyn Error>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let graph = graph(&metadata(&root, true)?)?;
    for engine in ENGINE {
        if !graph.contains_key(*engine) {
            return Err(format!("{engine} is no longer a workspace member; update ENGINE").into());
        }
    }
    let paths = engine_paths(&graph, ROOT)?;
    if paths.is_empty() {
        return Ok(());
    }
    Err(format!("{ROOT} reaches the engine:\n{}", paths.join("\n")).into())
}

fn synthetic(edges: &[(&str, &str, bool)]) -> Graph {
    let mut graph = Graph::new();
    for (from, to, dev) in edges {
        graph.entry((*to).to_owned()).or_default();
        graph
            .entry((*from).to_owned())
            .or_default()
            .push(((*to).to_owned(), *dev));
    }
    graph
}

#[test]
fn a_direct_engine_edge_is_caught() -> Result<(), String> {
    let graph = synthetic(&[(ROOT, "grapt-api", false), (ROOT, "grapt-store", true)]);
    assert_eq!(engine_paths(&graph, ROOT)?, ["grapt-client -> grapt-store"]);
    Ok(())
}

#[test]
fn a_transitive_engine_edge_is_caught_and_a_dependency_dev_edge_is_not() -> Result<(), String> {
    let graph = synthetic(&[
        (ROOT, "grapt-api", false),
        ("grapt-api", "grapt-runtime", true),
        (ROOT, "middle", true),
        ("middle", "grapt-session", false),
    ]);
    assert_eq!(
        engine_paths(&graph, ROOT)?,
        ["grapt-client -> middle -> grapt-session"]
    );
    Ok(())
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
fn patched_and_optional_engine_edges_are_caught() -> Result<(), Box<dyn Error>> {
    let scratch = engine_workspace("grapt-client-direction", ROOT, "[dev-dependencies]")?;
    let graph = graph(&metadata(&scratch.0, false)?)?;
    assert_eq!(
        engine_paths(&graph, ROOT)?,
        [
            "grapt-client -> grapt-store",
            "grapt-client -> grapt-session"
        ]
    );
    Ok(())
}
