//! grapt-extensions sits below grapt-product: its edges are exactly these, and
//! none reaches the server, API, CLI, StateEngine or HTTP layers.
use std::{env, path::Path, process::Command};

use serde_json::{json, Value};

const WORKSPACE: &[&str] = &[
    "grapt-config",
    "grapt-mcp",
    "grapt-permission",
    "grapt-platform",
    "grapt-plugin",
    "grapt-provider",
    "grapt-sandbox",
    "grapt-session",
    "grapt-store",
    "grapt-tools",
    "grapt-types",
];
const REGISTRY: &[&str] = &[
    "globset",
    "processkit",
    "ring",
    "same-file",
    "serde",
    "serde_json",
    "sha2",
    "thiserror",
    "tokio",
    "toml",
    "url",
    "yaml-rust2",
];
const DEV: &[&str] = &["rusqlite", "tempfile", "tokio"];
const PLATFORM: &[(&str, &str)] = &[
    ("fs_at", "cfg(windows)"),
    ("nix", "cfg(unix)"),
    ("winapi-util", "cfg(windows)"),
];

fn admit(edge: &Value, member: &Path) -> bool {
    let name = edge["name"].as_str().unwrap_or_default();
    let from_registry = edge["source"].is_string() && edge["path"].is_null();
    if !edge["rename"].is_null() {
        return false;
    }
    match (edge["kind"].as_str(), edge["target"].as_str()) {
        (Some("dev"), None) if WORKSPACE.contains(&name) => {
            edge["source"].is_null()
                && edge["path"].as_str().map(Path::new) == Some(&member.with_file_name(name))
        }
        (Some("dev"), None) => DEV.contains(&name) && from_registry,
        (None, None) if WORKSPACE.contains(&name) => {
            edge["source"].is_null()
                && edge["path"].as_str().map(Path::new) == Some(&member.with_file_name(name))
        }
        (None, None) => REGISTRY.contains(&name) && from_registry,
        (None, Some(target)) => PLATFORM.contains(&(name, target)) && from_registry,
        _ => false,
    }
}

#[test]
fn edges_are_exactly_the_layers_below_the_product() -> Result<(), Box<dyn std::error::Error>> {
    let member = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Command::new(cargo)
        .current_dir(member)
        .args([
            "metadata",
            "--format-version=1",
            "--offline",
            "--locked",
            "--no-deps",
        ])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: Value = serde_json::from_slice(&output.stdout)?;
    let packages = metadata["packages"].as_array().ok_or("packages missing")?;
    let package = packages
        .iter()
        .find(|row| row["name"] == "grapt-extensions")
        .ok_or("grapt-extensions missing")?;
    let edges = package["dependencies"]
        .as_array()
        .ok_or("dependencies missing")?;
    for edge in edges {
        assert!(admit(edge, member), "unadmitted dependency: {edge}");
    }
    for name in WORKSPACE.iter().chain(REGISTRY) {
        assert!(
            edges.iter().any(|edge| edge["name"] == *name),
            "{name} is no longer used"
        );
    }
    Ok(())
}

#[test]
fn upper_layers_aliases_and_foreign_copies_are_refused() {
    let member = Path::new("/workspace/crates/grapt-extensions");
    let local = |name: &str| member.with_file_name(name);
    for edge in [
        json!({"name": "grapt-product", "path": local("grapt-product")}),
        json!({"name": "grapt-api", "path": local("grapt-api")}),
        json!({"name": "grapt-service", "path": local("grapt-service")}),
        json!({"name": "grapt-stateengine-ipc", "path": local("grapt-stateengine-ipc")}),
        json!({"name": "axum", "source": "registry"}),
        json!({"name": "grapt-types", "path": "/elsewhere/grapt-types"}),
        json!({"name": "grapt-types", "source": "registry"}),
        json!({"name": "serde_json", "rename": "grapt_types", "source": "registry"}),
        json!({"name": "nix", "target": "cfg(windows)", "source": "registry"}),
        json!({"name": "grapt-types", "kind": "build", "path": local("grapt-types")}),
    ] {
        assert!(!admit(&edge, member), "unadmitted edge passed: {edge}");
    }
    assert!(admit(
        &json!({"name": "grapt-types", "path": local("grapt-types")}),
        member
    ));
}
