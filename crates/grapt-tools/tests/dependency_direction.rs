use std::{env, fs, path::Path, process::Command};

use serde_json::{json, Value};

const DOCUMENTS: &[&str] = &["flate2", "serde", "serde_json", "thiserror"];
const CODEMODE: &[&str] = &["grapt-types", "rquickjs"];
const LOCAL: &[&str] = &[
    "fs_at",
    "grapt-schema",
    "ignore",
    "nix",
    "regex",
    "ring",
    "same-file",
    "tokio",
];
const LSP: &[&str] = &["tokio", "url"];
const TOOLCHAIN: &[&str] = &["grapt-types", "sha2"];
const WEB: &[&str] = &[
    "htmd",
    "markup5ever_rcdom",
    "reqwest",
    "rustls",
    "rustls-platform-verifier",
    "tokio",
    "url",
];

fn admit(edge: &Value, types: &Path) -> bool {
    // Cargo has already resolved aliases and inherited workspace features.
    let name = edge["name"].as_str().unwrap_or_default();
    // Only local tools' no-follow opens reach the platform, one crate per family.
    if !edge["target"].is_null() {
        let platform = match name {
            "nix" => "cfg(unix)",
            "fs_at" => "cfg(windows)",
            _ => return false,
        };
        return edge["target"] == platform && edge["kind"].is_null() && edge["optional"] == true;
    }
    if edge["kind"] == "dev" {
        return matches!(name, "serde_json" | "tempfile" | "tokio" | "toml");
    }
    if !edge["kind"].is_null() {
        return false;
    }
    if DOCUMENTS.contains(&name) {
        return edge["optional"] == false;
    }
    if edge["optional"] != true {
        return false;
    }
    match name {
        "grapt-types" | "grapt-schema" => {
            edge["source"].is_null()
                && edge["req"] == "*"
                && edge["path"].as_str().map(Path::new)
                    == Some(types.with_file_name(name).as_path())
        }
        "rquickjs" => {
            edge["req"] == "=0.15.0"
                && edge["uses_default_features"] == false
                && edge["features"] == json!(["std"])
        }
        name => {
            CODEMODE.contains(&name)
                || LOCAL.contains(&name)
                || LSP.contains(&name)
                || TOOLCHAIN.contains(&name)
                || WEB.contains(&name)
        }
    }
}

#[test]
fn exact_production_edges_and_locked_runtime_family() -> Result<(), Box<dyn std::error::Error>> {
    let member = Path::new(env!("CARGO_MANIFEST_DIR"));
    let types = member.with_file_name("grapt-types");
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
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let metadata: Value = serde_json::from_slice(&output.stdout)?;
    let packages = metadata["packages"].as_array().ok_or("packages missing")?;
    let tools = packages
        .iter()
        .find(|row| row["name"] == "grapt-tools")
        .ok_or("tools missing")?;
    let dependencies = tools["dependencies"]
        .as_array()
        .ok_or("dependencies missing")?;
    for edge in dependencies {
        assert!(
            edge["rename"].is_null() && admit(edge, &types),
            "unadmitted dependency: {edge}"
        );
    }
    for name in DOCUMENTS {
        assert!(dependencies
            .iter()
            .any(|edge| edge["name"] == *name && edge["kind"].is_null()));
    }
    // Cargo requires every dep: entry to resolve to a declared dependency.
    let deps = |names: &[&str]| {
        names
            .iter()
            .map(|name| format!("dep:{name}"))
            .collect::<Vec<_>>()
    };
    let expected = json!({"codemode":deps(CODEMODE), "local":deps(LOCAL), "lsp":deps(LSP),
            "toolchain":deps(TOOLCHAIN), "web":deps(WEB)});
    assert_eq!(tools["features"], expected);
    let lock = fs::read_to_string(member.join("../../Cargo.lock"))?.parse::<toml::Table>()?;
    let locked = lock.get("package").and_then(toml::Value::as_array);
    for name in ["rquickjs", "rquickjs-core", "rquickjs-sys"] {
        let versions: Vec<_> = locked
            .ok_or("lock packages missing")?
            .iter()
            .filter(|p| p.get("name").and_then(toml::Value::as_str) == Some(name))
            .map(|p| p.get("version").and_then(toml::Value::as_str))
            .collect();
        assert_eq!(versions, [Some("0.15.0")], "runtime family pin {name}");
    }
    Ok(())
}

#[test]
fn aliases_target_tables_build_edges_and_non_workspace_grapt_cannot_evade_gate() {
    let types = Path::new("/workspace/crates/grapt-types");
    for edge in [
        json!({"name":"reqwest","rename":"x","optional":false}),
        json!({"name":"reqwest","rename":"grapt-alias","optional":false}),
        json!({"name":"grapt-evil","optional":true}),
        json!({"name":"grapt-types","optional":true,"source":"registry","req":"^1"}),
        json!({"name":"grapt-types","optional":true,"path":"/excluded/grapt-types","req":"*"}),
        json!({"name":"grapt-types","kind":"build","optional":true,"path":types,"req":"*"}),
        json!({"name":"tokio","optional":true,"target":"cfg(windows)"}),
        json!({"name":"nix","optional":true,"target":"cfg(windows)"}),
        json!({"name":"nix","optional":false,"target":"cfg(unix)"}),
        json!({"name":"fs_at","optional":true,"target":"cfg(unix)"}),
        json!({"name":"grapt-product","optional":true,"path":"/workspace/crates/grapt-product","req":"*"}),
        json!({"name":"grapt-schema","optional":true,"path":"/excluded/grapt-schema","req":"*"}),
        json!({"name":"rquickjs","rename":"js","optional":true,"req":"=0.15.0",
            "uses_default_features":false,"features":["std","loader"]}),
        json!({"name":"rquickjs","optional":true,"req":"=0.15.0",
            "uses_default_features":true,"features":["std"]}),
    ] {
        assert!(!admit(&edge, types), "unadmitted edge passed: {edge}");
    }
    let inherited = json!({"name":"rquickjs","rename":"js","optional":true,"req":"=0.15.0",
        "uses_default_features":false,"features":["std"]});
    assert!(admit(&inherited, types));
    for platform in [
        json!({"name":"nix","optional":true,"target":"cfg(unix)"}),
        json!({"name":"fs_at","optional":true,"target":"cfg(windows)"}),
    ] {
        assert!(admit(&platform, types), "platform edge refused: {platform}");
    }
}
