//! Native R packages keep the existing install, revert and prune boundaries.
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::{fixture as current_fixture, stage, transition, Dir, Package, Result, A, B};

#[cfg(target_os = "linux")]
const RECEIPT: &str = "build.json";
#[cfg(windows)]
const RECEIPT: &str = "build-receipt.json";
#[cfg(target_os = "linux")]
const OLD: &str = "secode-tui-r"; // grapt-rename: keep
#[cfg(windows)]
const OLD: &str = "secode-tui-r.exe"; // grapt-rename: keep
#[cfg(target_os = "linux")]
const NATIVE: &str = "grapt-tui";
#[cfg(windows)]
const NATIVE: &str = "grapt-tui.exe";

#[cfg(target_os = "linux")]
const LEGACY_ENGINED: &str = "secode-engined"; // grapt-rename: keep
#[cfg(windows)]
const LEGACY_ENGINED: &str = "secode-engined.exe"; // grapt-rename: keep
#[cfg(target_os = "linux")]
const LEGACY_CLI: &str = "secode"; // grapt-rename: keep
#[cfg(windows)]
const LEGACY_CLI: &str = "secode.exe"; // grapt-rename: keep

fn native_fixture(root: &Path, identity: &str) -> Result<PathBuf> {
    current_fixture(root, identity)
}

fn fixture(root: &Path, identity: &str) -> Result<PathBuf> {
    let package = current_fixture(root, identity)?;
    let legacy = |text: &str| {
        text.replace("grapt", "secode")
            .replace("secode-tui", "secode-tui-r")
    };
    for entry in std::fs::read_dir(&package)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "fixture name is not UTF-8")?;
        if name.starts_with("grapt") {
            std::fs::rename(entry.path(), package.join(legacy(&name)))?;
        }
    }
    // Pre-rename legacy packages shipped five `secode*` binaries including
    // `secode-engined`, while current `grapt*` packages ship four.
    std::fs::copy(package.join(LEGACY_CLI), package.join(LEGACY_ENGINED))?;
    let mut receipt_val: Value =
        serde_json::from_str(&legacy(&std::fs::read_to_string(package.join(RECEIPT))?))?;
    if let Some(produces) = receipt_val["commands"][0]["produces"].as_array_mut() {
        produces.push(json!(LEGACY_ENGINED));
    }
    if let Some(outputs) = receipt_val["outputs"].as_object_mut() {
        if let Some(sample) = outputs.get(LEGACY_CLI).cloned() {
            outputs.insert(LEGACY_ENGINED.into(), sample);
        }
    }
    let receipt = serde_json::to_string(&receipt_val)?;
    std::fs::write(package.join(RECEIPT), &receipt)?;
    let hash = format!("{:x}", Sha256::digest(receipt.as_bytes()));
    let text = legacy(&std::fs::read_to_string(
        package.join("release-manifest.json"),
    )?);
    let mut manifest: Value = serde_json::from_str(&text)?;
    if let Some(binaries) = manifest["binaries"].as_object_mut() {
        if let Some(sample) = binaries.get(LEGACY_CLI).cloned() {
            binaries.insert(LEGACY_ENGINED.into(), sample);
        }
        for binary in binaries.values_mut() {
            binary["build_receipt_sha256"] = json!(hash);
        }
    }
    if let Some(signing) = manifest["signing"].as_object_mut() {
        if let Some(sample) = signing.get(LEGACY_CLI).cloned() {
            signing.insert(LEGACY_ENGINED.into(), sample);
        }
    }
    if let Some(entry_points) = manifest["entry_points"].as_array_mut() {
        entry_points.push(json!(LEGACY_ENGINED));
    }
    std::fs::write(
        package.join("release-manifest.json"),
        serde_json::to_vec(&manifest)?,
    )?;
    Ok(package)
}

fn installation_prefix(root: &Path) -> Result<PathBuf> {
    let prefix = root.join("installation");
    std::fs::create_dir(&prefix)?;
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&prefix, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(prefix)
}

#[test]
fn native_frontend_upgrade_and_revert_preserve_verified_legacy_packages() -> Result {
    let root = Dir::new("install")?;
    let prefix = installation_prefix(&root.0)?;
    let old = verify_unsigned(&fixture(&root.0, A)?)?;
    let native = verify_unsigned(&native_fixture(&root.0, B)?)?;
    let _writer = stage::writer(&prefix)?;
    let old = stage::install(&prefix, &old)?;
    let native = stage::install(&prefix, &native)?;
    let _activation = grapt_service::installation::PrefixGuard::exclusive(&prefix)?;
    for package in [&old, &native, &old] {
        transition::activate_verified(&prefix, package)?;
        assert_eq!(
            transition::state(&prefix)?.ok_or("missing state")?.current,
            package.commit
        );
        verify_unsigned(&old.root)?;
        verify_unsigned(&native.root)?;
    }
    assert!(old.root.join(OLD).is_file());
    assert!(native.root.join(NATIVE).is_file());
    assert!(!native.root.join(OLD).exists());
    Ok(())
}

#[test]
fn interrupted_native_frontend_upgrade_keeps_recovery_and_revert() -> Result {
    for boundary in [
        transition::Boundary::Intent,
        transition::Boundary::Pointer,
        transition::Boundary::State,
    ] {
        let root = Dir::new("install")?;
        let prefix = installation_prefix(&root.0)?;
        let _writer = stage::writer(&prefix)?;
        stage::install(&prefix, &verify_unsigned(&fixture(&root.0, A)?)?)?;
        stage::install(&prefix, &verify_unsigned(&native_fixture(&root.0, B)?)?)?;
        let _activation = grapt_service::installation::PrefixGuard::exclusive(&prefix)?;
        transition::activate(&prefix, A)?;
        let stopped = transition::activate_with(&prefix, B, |seen| {
            if std::mem::discriminant(&seen) == std::mem::discriminant(&boundary) {
                Err(crate::installation::InstallationError::Interrupted(
                    std::io::Error::other("interrupted frontend upgrade"),
                ))
            } else {
                Ok(())
            }
        });
        assert!(stopped.is_err_and(|message| message.to_string() == "interrupted frontend upgrade"));
        transition::recover(&prefix)?;
        let expected = if matches!(boundary, transition::Boundary::Intent) {
            A
        } else {
            B
        };
        assert_eq!(
            transition::state(&prefix)?.ok_or("missing state")?.current,
            expected
        );
        transition::activate(&prefix, A)?;
        assert!(!prefix.join("transition.json").exists());
    }
    Ok(())
}

#[test]
fn native_frontend_prune_inventory_remains_bounded_to_each_package() -> Result {
    let root = Dir::new("install")?;
    for (package, identity, frontend) in [
        (fixture(&root.0, A)?, A, OLD),
        (native_fixture(&root.0, B)?, B, NATIVE),
    ] {
        let paths = super::super::prune_manifest::prune_paths(&package, identity)?
            .ok_or("missing prune inventory")?;
        assert!(paths.contains(Path::new(frontend)));
        assert!(!paths.contains(Path::new(if frontend == OLD { NATIVE } else { OLD })));
        std::fs::remove_file(package.join(frontend))?;
        assert!(super::super::prune_manifest::prune_paths(&package, identity)?.is_some());
    }
    Ok(())
}

#[test]
fn mixed_frontend_inventory_refuses_before_activation() -> Result {
    let root = Dir::new("install")?;
    let package = native_fixture(&root.0, A)?;
    let path = package.join("release-manifest.json");
    let mut manifest: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    manifest["binaries"][OLD] = manifest["binaries"][NATIVE].clone();
    std::fs::write(path, serde_json::to_vec(&manifest)?)?;
    assert!(verify_unsigned(&package).is_err_and(|message| {
        message.to_string() == "package does not declare the complete shipped binary set"
    }));
    assert!(!root.0.join("installation/current").exists());
    Ok(())
}

#[test]
fn five_binary_grapt_install_upgrades_to_four_binary_and_reverts_cleanly() -> Result {
    #[cfg(target_os = "linux")]
    const CURRENT_CLI: &str = "grapt";
    #[cfg(windows)]
    const CURRENT_CLI: &str = "grapt.exe";
    #[cfg(target_os = "linux")]
    const RETIRED_DAEMON: &str = "grapt-engined";
    #[cfg(windows)]
    const RETIRED_DAEMON: &str = "grapt-engined.exe";

    let root = Dir::new("install")?;
    let prefix = installation_prefix(&root.0)?;
    let five_bin_dir = native_fixture(&root.0, A)?;
    std::fs::copy(
        five_bin_dir.join(CURRENT_CLI),
        five_bin_dir.join(RETIRED_DAEMON),
    )?;
    let mut receipt_val: Value =
        serde_json::from_str(&std::fs::read_to_string(five_bin_dir.join(RECEIPT))?)?;
    if let Some(produces) = receipt_val["commands"][0]["produces"].as_array_mut() {
        produces.push(json!(RETIRED_DAEMON));
    }
    if let Some(outputs) = receipt_val["outputs"].as_object_mut() {
        if let Some(sample) = outputs.get(CURRENT_CLI).cloned() {
            outputs.insert(RETIRED_DAEMON.into(), sample);
        }
    }
    let receipt = serde_json::to_string(&receipt_val)?;
    std::fs::write(five_bin_dir.join(RECEIPT), &receipt)?;
    let hash = format!("{:x}", Sha256::digest(receipt.as_bytes()));
    let mut manifest: Value = serde_json::from_str(&std::fs::read_to_string(
        five_bin_dir.join("release-manifest.json"),
    )?)?;
    if let Some(binaries) = manifest["binaries"].as_object_mut() {
        if let Some(sample) = binaries.get(CURRENT_CLI).cloned() {
            binaries.insert(RETIRED_DAEMON.into(), sample);
        }
        for binary in binaries.values_mut() {
            binary["build_receipt_sha256"] = json!(hash);
        }
    }
    if let Some(signing) = manifest["signing"].as_object_mut() {
        if let Some(sample) = signing.get(CURRENT_CLI).cloned() {
            signing.insert(RETIRED_DAEMON.into(), sample);
        }
    }
    if let Some(entry_points) = manifest["entry_points"].as_array_mut() {
        entry_points.push(json!(RETIRED_DAEMON));
    }
    std::fs::write(
        five_bin_dir.join("release-manifest.json"),
        serde_json::to_vec(&manifest)?,
    )?;

    let old = verify_unsigned(&five_bin_dir)?;
    let current = verify_unsigned(&native_fixture(&root.0, B)?)?;
    let _writer = stage::writer(&prefix)?;
    let old = stage::install(&prefix, &old)?;
    let current = stage::install(&prefix, &current)?;
    let _activation = grapt_service::installation::PrefixGuard::exclusive(&prefix)?;
    for package in [&old, &current, &old] {
        transition::activate_verified(&prefix, package)?;
        assert_eq!(
            transition::state(&prefix)?.ok_or("missing state")?.current,
            package.commit
        );
        verify_unsigned(&old.root)?;
        verify_unsigned(&current.root)?;
    }
    assert!(old.root.join(RETIRED_DAEMON).exists());
    assert!(!current.root.join(RETIRED_DAEMON).exists());
    Ok(())
}

fn verify_unsigned(
    path: &std::path::Path,
) -> std::result::Result<Package, crate::installation::InstallationError> {
    Package::verify_with_policy(
        path,
        None,
        &crate::installation::publisher_policy::PublisherPolicy::allow_unsigned(),
    )
}
