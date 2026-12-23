//! Deletion recovery for a quarantined package: the bounded paths its own
//! manifest declares, admitted even when payloads are already gone. This never
//! admits a package for activation.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{
    fingerprint::remaining_input,
    inventory::{self, MANIFEST_BYTES},
    io,
    package::{
        commit, hex, relative, stateengine, Manifest, ARTIFACT_BYTES, ASSETS, ASSET_BYTES,
        GUIDE_BYTES, LEGACY_MANIFEST_SCHEMA, MANIFEST_SCHEMA, TARGET,
    },
};
use crate::installation::{error::PackageError, InstallationError};

// A quarantine may have missing payloads after an interrupted removal. Keep its
// manifest until the end, and admit only its bounded declared paths. This is
// deletion recovery, never a package that may be activated.
pub(super) fn prune_paths(
    root: &Path,
    expected: &str,
) -> Result<Option<BTreeSet<PathBuf>>, InstallationError> {
    let path = root.join("release-manifest.json");
    let bytes = match std::fs::symlink_metadata(&path) {
        Ok(_) => io::read(&path, MANIFEST_BYTES)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(PackageError::io("prune manifest is unreadable")(error).into()),
    };
    let manifest: Manifest =
        serde_json::from_slice(&bytes).map_err(PackageError::decode("prune manifest"))?;
    let unidentified = || PackageError::PruneManifest("does not identify this package");
    if !matches!(
        manifest.schema.as_str(),
        MANIFEST_SCHEMA | LEGACY_MANIFEST_SCHEMA
    ) || manifest.target != TARGET
        || manifest.engine_version != expected
        || !commit(expected)
        || !matches!(manifest.profile.as_str(), "debug" | "release")
    {
        return Err(unidentified().into());
    }
    let declared = inventory::declared(&[manifest
        .binaries
        .keys()
        .map(String::as_str)
        .collect::<BTreeSet<_>>()])
    .ok_or_else(unidentified)?;
    let aliases = inventory::compat_aliases(
        declared,
        &manifest.compat_aliases,
        &manifest.compat_aliases_removal,
    )
    .map_err(PackageError::UnknownPruneManifestAliases)?;
    let mut paths = BTreeSet::from([
        PathBuf::from("release-manifest.json"),
        PathBuf::from("QUICKSTART.md"),
    ]);
    let mut receipts = BTreeSet::new();
    for (name, entry) in &manifest.binaries {
        if entry.target != TARGET
            || entry.source_commit != expected
            || entry.profile != manifest.profile
            || !hex(&entry.sha256)
            || !hex(&entry.build_receipt_sha256)
            || entry.bytes == 0
            || entry.bytes > ARTIFACT_BYTES
        {
            return Err(PackageError::PruneManifest("has an invalid binary declaration").into());
        }
        let receipt = relative(&entry.build_receipt)?;
        if receipt.components().count() != 1
            || inventory::reserved(&entry.build_receipt)
            || ["release-manifest.json", "QUICKSTART.md"].contains(&entry.build_receipt.as_str())
        {
            return Err(PackageError::PruneManifest("has an invalid receipt path").into());
        }
        let binary = relative(name)?;
        remaining_input(
            root,
            &binary,
            ARTIFACT_BYTES,
            Some(&entry.sha256),
            Some(entry.bytes),
        )?;
        remaining_input(
            root,
            &receipt,
            MANIFEST_BYTES,
            Some(&entry.build_receipt_sha256),
            None,
        )?;
        paths.insert(binary);
        paths.insert(receipt.clone());
        receipts.insert(receipt);
    }
    if receipts.len() != 1 {
        return Err(PackageError::PruneManifest("must identify one build receipt").into());
    }
    // Materialized aliases go with their version; each may only hold its
    // target's attested bytes.
    for (alias, target) in aliases {
        let entry = manifest
            .binaries
            .get(*target)
            .ok_or(PackageError::PruneManifest(
                "has no compatibility alias target",
            ))?;
        let alias = relative(alias)?;
        remaining_input(
            root,
            &alias,
            ARTIFACT_BYTES,
            Some(&entry.sha256),
            Some(entry.bytes),
        )?;
        paths.insert(alias);
    }
    prune_plugin_paths(root, &manifest, &mut paths)?;
    stateengine::prune(root, &manifest.stateengine, &mut paths)?;
    remaining_input(root, Path::new("QUICKSTART.md"), GUIDE_BYTES, None, None)?;
    Ok(Some(paths))
}

fn prune_plugin_paths(
    root: &Path,
    manifest: &Manifest,
    paths: &mut BTreeSet<PathBuf>,
) -> Result<(), InstallationError> {
    match manifest
        .plugin_runtime
        .get("status")
        .and_then(Value::as_str)
    {
        Some("included") => {
            let assets = manifest
                .plugin_runtime
                .get("assets")
                .and_then(Value::as_object)
                .ok_or(PackageError::PruneManifest("has no plugin inventory"))?;
            if assets.len() > ASSETS {
                return Err(PackageError::PruneManifest("asset count exceeds its bound").into());
            }
            for (name, asset) in assets {
                let path = relative(name)?;
                if (!name.starts_with("plugin-runtime/") && !name.starts_with("plugin-bridge/"))
                    || asset
                        .get("bytes")
                        .and_then(Value::as_u64)
                        .is_none_or(|bytes| bytes > ASSET_BYTES)
                    || asset
                        .get("sha256")
                        .and_then(Value::as_str)
                        .is_none_or(|value| !hex(value))
                {
                    return Err(
                        PackageError::PruneManifest("has an invalid asset declaration").into(),
                    );
                }
                remaining_input(
                    root,
                    &path,
                    ASSET_BYTES,
                    asset.get("sha256").and_then(Value::as_str),
                    asset.get("bytes").and_then(Value::as_u64),
                )?;
                paths.insert(path);
            }
        }
        Some("not-included") => {}
        _ => return Err(PackageError::PruneManifest("has an unsupported plugin inventory").into()),
    }
    Ok(())
}
