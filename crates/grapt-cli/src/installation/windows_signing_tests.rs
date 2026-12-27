//! Real Windows signatures enter through the release manifest and staging path.
use super::*;
use serde_json::Value;

fn signed_fixture(root: &Path) -> Result<(PathBuf, String)> {
    let system = std::env::var_os("SystemRoot").ok_or("SystemRoot is absent")?;
    let signed = PathBuf::from(system).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let publisher = super::super::windows_signing::read(&signed)?
        .signer
        .ok_or("system signature has no publisher")?;
    let bytes = std::fs::read(&signed)?;
    let sha = format!("{:x}", Sha256::digest(&bytes));
    let source = fixture(root, A)?;
    let receipt_path = source.join("build-receipt.json");
    let mut receipt: Value = serde_json::from_slice(&std::fs::read(&receipt_path)?)?;
    for name in NAMES {
        std::fs::write(source.join(name), &bytes)?;
        receipt["outputs"][name] = json!({"sha256":sha, "bytes":bytes.len()});
    }
    let raw = serde_json::to_vec(&receipt)?;
    std::fs::write(receipt_path, &raw)?;
    let receipt_sha = format!("{:x}", Sha256::digest(&raw));
    let manifest_path = source.join("release-manifest.json");
    let mut manifest: Value = serde_json::from_slice(&std::fs::read(&manifest_path)?)?;
    manifest["publisher"] = json!(publisher);
    for name in NAMES {
        manifest["binaries"][name]["sha256"] = json!(sha);
        manifest["binaries"][name]["bytes"] = json!(bytes.len());
        manifest["binaries"][name]["build_receipt_sha256"] = json!(receipt_sha);
        manifest["signing"][name] = json!({"signed":true, "state":"signed", "status":"Valid",
            "verifier":"Get-AuthenticodeSignature", "signer":publisher,
            "verified_sha256":sha, "verified_bytes":bytes.len()});
    }
    let payload = source.join("stateengine");
    std::fs::create_dir(&payload)?;
    std::fs::write(payload.join("se.exe"), &bytes)?;
    std::fs::write(payload.join("NOTICE.txt"), b"fixture legal notice")?;
    let mut files = serde_json::Map::new();
    for name in ["se.exe", "NOTICE.txt"] {
        let body = std::fs::read(payload.join(name))?;
        files.insert(
            name.into(),
            json!({"sha256":format!("{:x}", Sha256::digest(&body)), "bytes":body.len()}),
        );
    }
    let raw = serde_json::to_vec(&json!({
        "schema":"stateengine.native-payload/v1", "name":"stateengine",
        "runtime":"rust-embedded", "version":"0.1.15", "source_commit":A,
        "target":"x86_64-pc-windows-msvc", "entry":"se.exe",
        "license_path":"NOTICE.txt", "notices_path":"NOTICE.txt", "files":files,
    }))?;
    std::fs::write(payload.join("native-payload.json"), &raw)?;
    let digest = format!("{:x}", Sha256::digest(&raw));
    files.insert(
        "native-payload.json".into(),
        json!({"sha256":digest, "bytes":raw.len()}),
    );
    let assets: serde_json::Map<String, Value> = files
        .into_iter()
        .map(|(name, row)| (format!("stateengine/{name}"), row))
        .collect();
    manifest["stateengine"] = json!({
        "status":"included", "runtime":"rust-embedded", "version":"0.1.15",
        "source_commit":A, "target":"x86_64-pc-windows-msvc",
        "entry":"stateengine/se.exe", "manifest_sha256":digest, "assets":assets,
    });
    std::fs::write(manifest_path, serde_json::to_vec(&manifest)?)?;
    Ok((source, publisher))
}

#[test]
fn signed_packages_verify_through_literal_typographic_apostrophe_paths() -> Result {
    let root = Dir::new("install")?;
    for quote in ['\u{2018}', '\u{2019}', '\u{201a}', '\u{201b}'] {
        let quoted = root.0.join(format!("signed {quote} package"));
        std::fs::create_dir(&quoted)?;
        let (source, publisher) = signed_fixture(&quoted)?;
        let policy = super::super::package::PublisherPolicy::pinned(&publisher);
        Package::verify_with_policy(&source, None, &policy)?;
    }
    Ok(())
}

#[test]
fn signature_verification_never_substitutes_a_lossy_path_alias() -> Result {
    use std::os::windows::ffi::OsStringExt;
    let root = Dir::new("install")?;
    let alias = root.0.join("signed \u{fffd}");
    let mut opaque = std::ffi::OsString::from("signed ");
    opaque.push(std::ffi::OsString::from_wide(&[0xd800]));
    let original = root.0.join(opaque);
    std::fs::create_dir(&alias)?;
    std::fs::create_dir(&original)?;
    let (signed, publisher) = signed_fixture(&alias)?;
    let claim: Value =
        serde_json::from_slice(&std::fs::read(signed.join("release-manifest.json"))?)?;
    let unsigned = fixture(&original, A)?;
    let manifest_path = unsigned.join("release-manifest.json");
    let mut manifest: Value = serde_json::from_slice(&std::fs::read(&manifest_path)?)?;
    manifest["publisher"] = claim["publisher"].clone();
    for name in NAMES {
        manifest["signing"][name] = json!({"signed": true});
    }
    std::fs::write(manifest_path, serde_json::to_vec(&manifest)?)?;
    let policy = super::super::package::PublisherPolicy::pinned(&publisher);
    assert!(
        Package::verify_with_policy(&unsigned, None, &policy).is_err(),
        "the signed Unicode sibling must not attest the unsigned original"
    );
    Ok(())
}

#[test]
fn signed_packages_stage_and_activate_only_with_live_matching_signatures() -> Result {
    let root = Dir::new("install")?;
    let quoted = root.0.join("signed ' package");
    std::fs::create_dir(&quoted)?;
    let (source, publisher) = signed_fixture(&quoted)?;
    // Unanchored self-declared manifest.publisher MUST be refused.
    assert!(
        Package::verify(&source)
            .err()
            .is_some_and(|e| e.to_string().contains("not a trust root")),
        "unanchored self-declared publisher was accepted"
    );
    // Wrong expected publisher MUST be refused even though manifest matches binary.
    let wrong_policy =
        super::super::package::PublisherPolicy::pinned("CN=Unrelated Expected Publisher");
    assert!(
        Package::verify_with_policy(&source, None, &wrong_policy)
            .err()
            .is_some_and(|e| e
                .to_string()
                .contains("differs from the expected publisher")),
        "mismatched expected publisher was accepted"
    );
    let policy = super::super::package::PublisherPolicy::pinned(&publisher);
    let verified = Package::verify_with_policy(&source, None, &policy)?;
    let prefix = root.0.join("installation");
    std::fs::create_dir(&prefix)?;
    let installed = stage::install(&prefix, &verified)?;
    transition::activate_verified(&prefix, &installed)?;
    assert_eq!(windows_pointer::read(&prefix)?.as_deref(), Some(A));
    assert_eq!(
        installed.stateengine_entry.as_deref(),
        Some(Path::new("stateengine/se.exe"))
    );
    drop((installed, verified));
    let manifest_path = source.join("release-manifest.json");
    let original: Value = serde_json::from_slice(&std::fs::read(&manifest_path)?)?;
    for fault in ["publisher", "unsigned", "missing-publisher", "forged-bytes"] {
        let mut manifest = original.clone();
        match fault {
            "publisher" => manifest["publisher"] = json!("CN=Unrelated Fixture Publisher"),
            "unsigned" => manifest["signing"][NAMES[0]]["signed"] = json!(false),
            "missing-publisher" => manifest["publisher"] = Value::Null,
            "forged-bytes" => {
                let bytes = b"not a signed executable";
                std::fs::write(source.join(NAMES[0]), bytes)?;
                manifest["binaries"][NAMES[0]]["sha256"] =
                    json!(format!("{:x}", Sha256::digest(bytes)));
                manifest["binaries"][NAMES[0]]["bytes"] = json!(bytes.len());
            }
            _ => return Err("unknown signing fault".into()),
        }
        std::fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;
        let error = Package::verify_with_policy(&source, None, &policy)
            .err()
            .ok_or("invalid signing claim was accepted")?;
        let reason = match fault {
            "publisher" => "differs from the expected publisher",
            "unsigned" => "signing claim is malformed",
            "missing-publisher" => "signing claim cannot be verified",
            "forged-bytes" => "signature is not Valid",
            _ => return Err("unknown signing fault".into()),
        };
        assert!(error.to_string().contains(reason), "{fault}: {error}");
    }
    Ok(())
}

fn attach_plugin_runtime(
    source: &Path,
    node_bytes: &[u8],
    extra_bridge_assets: &[(&str, &[u8])],
) -> Result {
    let runtime_dir = source.join("plugin-runtime");
    let bridge_dir = source.join("plugin-bridge");
    std::fs::create_dir_all(&runtime_dir)?;
    std::fs::create_dir_all(&bridge_dir)?;
    std::fs::write(runtime_dir.join("node.exe"), node_bytes)?;
    std::fs::write(runtime_dir.join("LICENSE"), b"fixture node license")?;
    std::fs::write(runtime_dir.join("runtime.json"), b"{}")?;
    std::fs::write(bridge_dir.join("index.mjs"), b"export default {}")?;
    let mut assets = serde_json::Map::new();
    for rel in [
        "plugin-runtime/node.exe",
        "plugin-runtime/LICENSE",
        "plugin-runtime/runtime.json",
        "plugin-bridge/index.mjs",
    ] {
        let body = std::fs::read(source.join(rel))?;
        assets.insert(
            rel.into(),
            json!({"sha256": format!("{:x}", Sha256::digest(&body)), "bytes": body.len()}),
        );
    }
    for (rel, body) in extra_bridge_assets {
        let full = source.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&full, body)?;
        assets.insert(
            (*rel).into(),
            json!({"sha256": format!("{:x}", Sha256::digest(body)), "bytes": body.len()}),
        );
    }
    let manifest_path = source.join("release-manifest.json");
    let mut manifest: Value = serde_json::from_slice(&std::fs::read(&manifest_path)?)?;
    manifest["plugin_runtime"] = json!({"status": "included", "assets": assets});
    std::fs::write(manifest_path, serde_json::to_vec(&manifest)?)?;
    Ok(())
}

fn rewrite_stateengine_payload(source: &Path, se_bytes: &[u8], extra: &[(&str, &[u8])]) -> Result {
    let payload = source.join("stateengine");
    std::fs::write(payload.join("se.exe"), se_bytes)?;
    for (name, body) in extra {
        std::fs::write(payload.join(name), body)?;
    }
    let mut files = serde_json::Map::new();
    let mut names = vec!["se.exe", "NOTICE.txt"];
    names.extend(extra.iter().map(|(name, _)| *name));
    for name in names {
        let body = std::fs::read(payload.join(name))?;
        files.insert(
            name.into(),
            json!({"sha256": format!("{:x}", Sha256::digest(&body)), "bytes": body.len()}),
        );
    }
    let raw = serde_json::to_vec(&json!({
        "schema":"stateengine.native-payload/v1", "name":"stateengine",
        "runtime":"rust-embedded", "version":"0.1.15", "source_commit":A,
        "target":"x86_64-pc-windows-msvc", "entry":"se.exe",
        "license_path":"NOTICE.txt", "notices_path":"NOTICE.txt", "files":files,
    }))?;
    std::fs::write(payload.join("native-payload.json"), &raw)?;
    let digest = format!("{:x}", Sha256::digest(&raw));
    files.insert(
        "native-payload.json".into(),
        json!({"sha256": digest, "bytes": raw.len()}),
    );
    let assets: serde_json::Map<String, Value> = files
        .into_iter()
        .map(|(name, row)| (format!("stateengine/{name}"), row))
        .collect();
    let manifest_path = source.join("release-manifest.json");
    let mut manifest: Value = serde_json::from_slice(&std::fs::read(&manifest_path)?)?;
    manifest["stateengine"] = json!({
        "status":"included", "runtime":"rust-embedded", "version":"0.1.15",
        "source_commit":A, "target":"x86_64-pc-windows-msvc",
        "entry":"stateengine/se.exe", "manifest_sha256":digest, "assets":assets,
    });
    std::fs::write(manifest_path, serde_json::to_vec(&manifest)?)?;
    Ok(())
}

#[test]
fn bundled_stateengine_and_plugin_runtime_executables_require_matching_signatures() -> Result {
    let root = Dir::new("install")?;
    let system = std::env::var_os("SystemRoot").ok_or("SystemRoot is absent")?;
    let signed_bytes = std::fs::read(
        PathBuf::from(system).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"),
    )?;

    // Signed stateengine/se.exe + signed plugin-runtime/node.exe pass pinned PublisherPolicy.
    let valid_dir = root.0.join("valid-bundled");
    std::fs::create_dir(&valid_dir)?;
    let (source, publisher) = signed_fixture(&valid_dir)?;
    attach_plugin_runtime(&source, &signed_bytes, &[])?;
    let policy = super::super::package::PublisherPolicy::pinned(&publisher);
    Package::verify_with_policy(&source, None, &policy)?;

    // Unsigned stateengine/se.exe with matching manifest hashes MUST be refused.
    let unsigned_se_dir = root.0.join("unsigned-se");
    std::fs::create_dir(&unsigned_se_dir)?;
    let (source, _) = signed_fixture(&unsigned_se_dir)?;
    rewrite_stateengine_payload(&source, b"unsigned stateengine binary", &[])?;
    let err = Package::verify_with_policy(&source, None, &policy)
        .err()
        .ok_or("unsigned stateengine/se.exe was accepted")?;
    assert!(
        err.to_string().contains("signature is not Valid"),
        "unsigned se.exe: {err}"
    );

    // Unsigned DLL inside stateengine/ with matching hashes MUST be refused.
    let unsigned_se_dll_dir = root.0.join("unsigned-se-dll");
    std::fs::create_dir(&unsigned_se_dll_dir)?;
    let (source, _) = signed_fixture(&unsigned_se_dll_dir)?;
    rewrite_stateengine_payload(&source, &signed_bytes, &[("helper.dll", b"unsigned dll")])?;
    let err = Package::verify_with_policy(&source, None, &policy)
        .err()
        .ok_or("unsigned stateengine/helper.dll was accepted")?;
    assert!(
        err.to_string().contains("signature is not Valid"),
        "unsigned se dll: {err}"
    );

    // Unsigned plugin-runtime/node.exe with matching manifest hashes MUST be refused.
    let unsigned_node_dir = root.0.join("unsigned-node");
    std::fs::create_dir(&unsigned_node_dir)?;
    let (source, _) = signed_fixture(&unsigned_node_dir)?;
    attach_plugin_runtime(&source, b"unsigned node binary", &[])?;
    let err = Package::verify_with_policy(&source, None, &policy)
        .err()
        .ok_or("unsigned plugin-runtime/node.exe was accepted")?;
    assert!(
        err.to_string().contains("signature is not Valid"),
        "unsigned node.exe: {err}"
    );

    // Unsigned .ps1 or .dll inside plugin-bridge/ MUST be refused.
    let unsigned_bridge_ps1_dir = root.0.join("unsigned-bridge-ps1");
    std::fs::create_dir(&unsigned_bridge_ps1_dir)?;
    let (source, _) = signed_fixture(&unsigned_bridge_ps1_dir)?;
    attach_plugin_runtime(
        &source,
        &signed_bytes,
        &[("plugin-bridge/helper.PS1", b"Write-Host 'unsigned'")],
    )?;
    let err = Package::verify_with_policy(&source, None, &policy)
        .err()
        .ok_or("unsigned plugin-bridge/helper.PS1 was accepted")?;
    assert!(
        err.to_string().contains("signature is not Valid"),
        "unsigned bridge ps1: {err}"
    );

    // Unsigned native addon (.node), batch script (.cmd), or extra .mjs MUST be refused.
    for (label, extra_path, extra_bytes) in [
        (
            "node-addon",
            "plugin-runtime/addon.node",
            b"unsigned native addon".as_slice(),
        ),
        (
            "cmd-script",
            "plugin-bridge/helper.cmd",
            b"@echo off".as_slice(),
        ),
        (
            "extra-mjs",
            "plugin-bridge/evil.mjs",
            b"export default 1".as_slice(),
        ),
    ] {
        let dir = root.0.join(format!("unsigned-{label}"));
        std::fs::create_dir(&dir)?;
        let (source, _) = signed_fixture(&dir)?;
        attach_plugin_runtime(&source, &signed_bytes, &[(extra_path, extra_bytes)])?;
        let err = Package::verify_with_policy(&source, None, &policy)
            .err()
            .ok_or_else(|| format!("unsigned {extra_path} was accepted"))?;
        assert!(
            err.to_string().contains("signature is not Valid"),
            "unsigned {extra_path}: {err}"
        );
    }

    Ok(())
}
