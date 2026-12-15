//! The engine sits below the product: it may use only these edges, so a
//! dependency on the HTTP API, the product, a surface or StateEngine fails here.
use std::{env, path::Path, process::Command};

use serde_json::Value;

const LAYERS: &[&str] = &[
    "grapt-config",
    "grapt-connections",
    "grapt-provider",
    "grapt-runtime",
    "grapt-session",
    "grapt-store",
    "grapt-types",
];
const LIBRARIES: &[&str] = &[
    "ring",
    "rusqlite",
    "serde",
    "serde_json",
    "sha2",
    "thiserror",
    "tokio",
];
const DEV: &[&str] = &["base64", "tempfile", "tokio"];

fn admit(edge: &Value, crates: &Path) -> bool {
    let name = edge["name"].as_str().unwrap_or_default();
    if !edge["rename"].is_null() || !edge["target"].is_null() || edge["optional"] != false {
        return false;
    }
    match edge["kind"].as_str() {
        None if LAYERS.contains(&name) => {
            edge["path"].as_str().map(Path::new) == Some(crates.join(name).as_path())
        }
        None => LIBRARIES.contains(&name) && edge["source"].is_string(),
        Some("dev") => DEV.contains(&name) && edge["source"].is_string(),
        Some(_) => false,
    }
}

#[test]
fn the_engine_depends_only_on_lower_layers_and_plain_libraries(
) -> Result<(), Box<dyn std::error::Error>> {
    let member = Path::new(env!("CARGO_MANIFEST_DIR"));
    let crates = member.parent().ok_or("crates directory missing")?;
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
    let engine = metadata["packages"]
        .as_array()
        .and_then(|packages| packages.iter().find(|row| row["name"] == "grapt-engine"))
        .ok_or("grapt-engine missing from metadata")?;
    let edges = engine["dependencies"]
        .as_array()
        .ok_or("dependencies missing")?;
    for edge in edges {
        assert!(admit(edge, crates), "unadmitted dependency: {edge}");
    }
    let named = |name: &&str| edges.iter().any(|edge| edge["name"] == *name);
    assert!(LAYERS.iter().chain(LIBRARIES).chain(DEV).all(named));
    Ok(())
}

#[test]
fn a_product_http_or_renamed_edge_is_refused() {
    let crates = Path::new("/workspace/crates");
    for edge in [
        serde_json::json!({"name":"grapt-api","optional":false,"path":"/workspace/crates/grapt-api"}),
        serde_json::json!({"name":"grapt-product","optional":false,"path":"/workspace/crates/grapt-product"}),
        serde_json::json!({"name":"axum","optional":false,"source":"registry"}),
        serde_json::json!({"name":"grapt-types","optional":false,"path":"/elsewhere/grapt-types"}),
        serde_json::json!({"name":"serde","rename":"x","optional":false,"source":"registry"}),
        serde_json::json!({"name":"ring","kind":"build","optional":false,"source":"registry"}),
    ] {
        assert!(!admit(&edge, crates), "unadmitted edge passed: {edge}");
    }
}
