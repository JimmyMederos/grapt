//! Verification of the existing release package, before installation effects.

use crate::installation::{error::PackageError, InstallationError};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{
    fingerprint::{fingerprint, fingerprint_reporting},
    inventory::{self, Inventory, MANIFEST_BYTES},
    io, progress,
    snapshot::{self, Stamp},
};

#[path = "stateengine_package.rs"]
pub(super) mod stateengine;

pub(super) const MANIFEST_SCHEMA: &str = "grapt.release.package.v1";
pub(super) const LEGACY_MANIFEST_SCHEMA: &str = "secode.release.package.v1"; // grapt-rename: keep

pub(super) const ARTIFACT_BYTES: u64 = 512 * 1024 * 1024;
pub(super) const ASSET_BYTES: u64 = 160 * 1024 * 1024;
pub(super) const GUIDE_BYTES: u64 = 64 * 1024;
const PACKAGE_BYTES: u64 = 1024 * 1024 * 1024;
pub(super) const ASSETS: usize = 64;
#[cfg(target_os = "linux")]
pub(super) const TARGET: &str = "x86_64-unknown-linux-gnu";
#[cfg(windows)]
pub(super) const TARGET: &str = "x86_64-pc-windows-msvc";
#[cfg(target_os = "linux")]
const NODE: &str = "plugin-runtime/node";
#[cfg(windows)]
const NODE: &str = "plugin-runtime/node.exe";

/// The single known inventory this manifest declares in `binaries`,
/// `entry_points` and `signing` alike. Retained packages of every inventory
/// remain verifiable for upgrade, revert and prune; a mix is refused.
fn binary_inventory(manifest: &Manifest) -> Result<Inventory, InstallationError> {
    inventory::complete(
        manifest.binaries.keys(),
        &manifest.entry_points,
        manifest.signing.keys(),
    )
    .ok_or(InstallationError::Package(PackageError::Package(
        "does not declare the complete shipped binary set",
    )))
}

#[derive(Debug, Deserialize)]
pub(super) struct Attested {
    pub(super) target: String,
    pub(super) profile: String,
    pub(super) sha256: String,
    pub(super) bytes: u64,
    pub(super) source_commit: String,
    pub(super) build_receipt: String,
    pub(super) build_receipt_sha256: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct Manifest {
    pub(super) schema: String,
    pub(super) profile: String,
    pub(super) target: String,
    pub(super) engine_version: String,
    pub(super) binaries: BTreeMap<String, Attested>,
    pub(super) entry_points: Vec<String>,
    pub(super) signing: BTreeMap<String, Value>,
    publisher: Option<String>,
    pub(super) plugin_runtime: Value,
    #[serde(default)]
    pub(super) stateengine: Value,
    #[serde(default)]
    pub(super) compat_aliases: Value,
    #[serde(default)]
    pub(super) compat_aliases_removal: Value,
}

#[derive(Debug)]
enum InputIdentity {
    Retained(Stamp),
    Content,
}

#[derive(Debug)]
pub(super) struct Input {
    pub(super) relative: PathBuf,
    pub(super) bytes: u64,
    pub(super) sha256: String,
    #[cfg(unix)]
    pub(super) executable: bool,
    identity: InputIdentity,
}

pub(super) use super::publisher_policy::PublisherPolicy;

#[derive(Debug)]
pub(super) struct Package {
    pub(super) root: PathBuf,
    pub(super) commit: String,
    pub(super) inputs: Vec<Input>,
    pub(super) manifest: Vec<u8>,
    pub(super) stateengine_entry: Option<PathBuf>,
    /// The inventory this version declares; callers take names from it.
    pub(super) inventory: Inventory,
    #[cfg(windows)]
    pub(super) publisher: Option<String>,
    pub(super) policy: PublisherPolicy,
    aliases: &'static [(&'static str, &'static str)],
    root_stamp: Stamp,
    manifest_stamp: Stamp,
}

fn verify_declared_bounds(manifest: &Manifest, manifest_len: u64) -> Result<(), InstallationError> {
    // Reject excessive declared work before opening or hashing artifacts.
    let mut declared = MANIFEST_BYTES + GUIDE_BYTES + manifest_len;
    declared = declared
        .checked_add(stateengine::declared(&manifest.stateengine)?)
        .ok_or(PackageError::Package("byte count overflow"))?;
    for entry in manifest.binaries.values() {
        if entry.bytes == 0 || entry.bytes > ARTIFACT_BYTES {
            return Err(PackageError::Package("binary size is outside its bound").into());
        }
        declared = declared
            .checked_add(entry.bytes)
            .ok_or(PackageError::Package("byte count overflow"))?;
    }
    if let Some(assets) = manifest
        .plugin_runtime
        .get("assets")
        .and_then(Value::as_object)
    {
        if assets.len() > ASSETS {
            return Err(PackageError::Plugin("asset count exceeds its bound").into());
        }
        for asset in assets.values() {
            let length = asset
                .get("bytes")
                .and_then(Value::as_u64)
                .filter(|length| *length <= ASSET_BYTES)
                .ok_or(PackageError::Plugin("asset size exceeds its bound"))?;
            declared = declared
                .checked_add(length)
                .ok_or(PackageError::Package("byte count overflow"))?;
        }
    }
    if declared > PACKAGE_BYTES {
        return Err(PackageError::Package("exceeds its total byte bound").into());
    }
    Ok(())
}

fn verify_binary_signing<'a>(
    root: &Path,
    name: &str,
    entry: &Attested,
    manifest: &'a Manifest,
    policy: &'a PublisherPolicy,
    signing: &Value,
) -> Result<Option<&'a str>, InstallationError> {
    if let Some(publisher) = manifest.publisher.as_deref() {
        if publisher.trim().is_empty()
            || publisher.len() > 2048
            || signing.get("signed").and_then(Value::as_bool) != Some(true)
        {
            return Err(PackageError::Package("publisher or signing claim is malformed").into());
        }
        let expected = match policy.expected_publisher.as_deref() {
            Some(expected) => {
                if publisher != expected {
                    return Err(PackageError::DeclaredPublisherDiffersExpected.into());
                }
                expected
            }
            None if policy.allow_installed_publisher => publisher,
            None => return Err(PackageError::UnanchoredPublisher.into()),
        };
        #[cfg(windows)]
        {
            super::windows_signing::verify(&root.join(name), expected, &entry.sha256, entry.bytes)?;
            Ok(Some(expected))
        }
        #[cfg(not(windows))]
        {
            let _ = (root, name, entry, expected);
            Err(PackageError::Package("publisher verification requires Windows").into())
        }
    } else if signing.get("signed").and_then(Value::as_bool) != Some(false)
        || signing
            .get("reason")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
    {
        Err(PackageError::Package("signing claim cannot be verified").into())
    } else {
        if policy.expected_publisher.is_some() {
            return Err(PackageError::UnsignedPackageRefused.into());
        }
        #[cfg(windows)]
        if !policy.allow_unsigned {
            return Err(PackageError::UnsignedPackageRefused.into());
        }
        Ok(None)
    }
}

fn verify_binaries<'a>(
    root: &Path,
    manifest: &'a Manifest,
    policy: &'a PublisherPolicy,
    inputs: &mut Vec<Input>,
    reporter: Option<&progress::Reporter>,
) -> Result<(BTreeMap<PathBuf, String>, Option<&'a str>), InstallationError> {
    let mut receipts = BTreeMap::new();
    let mut verified_publisher: Option<&'a str> = None;
    for (name, entry) in &manifest.binaries {
        if entry.target != manifest.target
            || entry.profile != manifest.profile
            || entry.source_commit != manifest.engine_version
            || !hex(&entry.sha256)
            || !hex(&entry.build_receipt_sha256)
        {
            return Err(
                PackageError::Package("binaries disagree on build identity or digests").into(),
            );
        }
        verified_publisher =
            verify_binary_signing(root, name, entry, manifest, policy, &manifest.signing[name])?;
        if let Some(reporter) = reporter {
            reporter.file(inputs.len() + 2, 0, Path::new(name), entry.bytes);
        }
        let (sha, length, executable, stamp) =
            fingerprint_reporting(&root.join(name), ARTIFACT_BYTES, reporter)?;
        if !sha.eq_ignore_ascii_case(&entry.sha256) || length != entry.bytes || !executable {
            return Err(PackageError::Package(
                "binary differs from its digest, size or executable mode",
            )
            .into());
        }
        inputs.push(Input {
            relative: relative(name)?,
            bytes: length,
            sha256: sha,
            #[cfg(unix)]
            executable,
            identity: InputIdentity::Retained(stamp),
        });
        let receipt = relative(&entry.build_receipt)?;
        if receipt.components().count() != 1
            || inventory::reserved(&entry.build_receipt)
            || ["release-manifest.json", "QUICKSTART.md"].contains(&entry.build_receipt.as_str())
        {
            return Err(PackageError::Package("build receipt has an unsafe location").into());
        }
        if let Some(previous) = receipts.insert(receipt, entry.build_receipt_sha256.clone()) {
            if previous != entry.build_receipt_sha256 {
                return Err(PackageError::Package(
                    "binaries disagree on their build receipt digest",
                )
                .into());
            }
        }
    }
    Ok((receipts, verified_publisher))
}

pub(super) fn verify_bundled_authenticode(
    root: &Path,
    relative_path: &Path,
    expected_publisher: Option<&str>,
    sha: &str,
    bytes: u64,
    always_verify: bool,
) -> Result<(), InstallationError> {
    #[cfg(windows)]
    return super::windows_signing::verify_bundled(
        root,
        relative_path,
        expected_publisher,
        sha,
        bytes,
        always_verify,
    );
    #[cfg(not(windows))]
    {
        let _ = (
            root,
            relative_path,
            expected_publisher,
            sha,
            bytes,
            always_verify,
        );
        Ok(())
    }
}

fn verify_build_receipt(
    root: &Path,
    manifest: &Manifest,
    receipts: BTreeMap<PathBuf, String>,
    inputs: &mut Vec<Input>,
    reporter: Option<&progress::Reporter>,
) -> Result<(), InstallationError> {
    if receipts.len() != 1 {
        return Err(PackageError::Package("must carry one common build receipt").into());
    }
    for (path, attested) in receipts {
        if let Some(reporter) = reporter {
            reporter.file(inputs.len() + 2, 0, &path, 0);
        }
        let (receipt_bytes, stamp) = snapshot::read(&root.join(&path), MANIFEST_BYTES)?;
        if let Some(reporter) = reporter {
            reporter.bytes(receipt_bytes.len() as u64);
        }
        let sha = format!("{:x}", Sha256::digest(&receipt_bytes));
        let receipt: Value = serde_json::from_slice(&receipt_bytes)
            .map_err(PackageError::decode("package build receipt"))?;
        let supported_schema = matches!(
            receipt.get("schema").and_then(Value::as_str),
            Some(
                "secode.release.build.v1"
                    | "secode.release.linux-build.v1"
                    | "secode.daily-use.candidate-build.v1"
            )
        );
        if !supported_schema
            || receipt.get("profile").and_then(Value::as_str) != Some(manifest.profile.as_str())
            || !sha.eq_ignore_ascii_case(&attested)
            || receipt.get("source_commit").and_then(Value::as_str)
                != Some(manifest.engine_version.as_str())
            || receipt.get("target").and_then(Value::as_str) != Some(manifest.target.as_str())
            || receipt.get("tree_dirty").and_then(Value::as_bool) != Some(false)
        {
            return Err(PackageError::Package("build receipt does not attest these inputs").into());
        }
        for (name, binary) in &manifest.binaries {
            let accounted = receipt
                .get("commands")
                .and_then(Value::as_array)
                .is_some_and(|commands| {
                    commands.iter().any(|step| {
                        step.get("produces").is_some_and(|produces| {
                            produces.as_str() == Some(name.as_str())
                                || produces.as_array().is_some_and(|names| {
                                    names
                                        .iter()
                                        .any(|produced| produced.as_str() == Some(name.as_str()))
                                })
                        })
                    })
                });
            if !accounted {
                return Err(
                    PackageError::Package("receipt has no build command for a binary").into(),
                );
            }
            let output = receipt.get("outputs").and_then(|outputs| outputs.get(name));
            if output
                .and_then(|out| out.get("sha256"))
                .and_then(Value::as_str)
                != Some(binary.sha256.as_str())
                || output
                    .and_then(|out| out.get("bytes"))
                    .and_then(Value::as_u64)
                    != Some(binary.bytes)
            {
                return Err(
                    PackageError::Package("build receipt does not attest each binary").into(),
                );
            }
        }
        inputs.push(Input {
            relative: path,
            bytes: receipt_bytes.len() as u64,
            sha256: sha,
            #[cfg(unix)]
            executable: false,
            identity: InputIdentity::Retained(stamp),
        });
    }

    Ok(())
}

fn verify_plugins(
    root: &Path,
    manifest: &Manifest,
    expected_publisher: Option<&str>,
    inputs: &mut Vec<Input>,
    reporter: Option<&progress::Reporter>,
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
                .ok_or(PackageError::IncludedPluginRuntime(
                    "has no asset inventory",
                ))?;
            if assets.len() > ASSETS {
                return Err(
                    PackageError::Plugin("runtime asset count is outside its bound").into(),
                );
            }
            for required in [
                NODE,
                "plugin-runtime/LICENSE",
                "plugin-runtime/runtime.json",
                "plugin-bridge/index.mjs",
            ] {
                if !assets.contains_key(required) {
                    return Err(PackageError::IncludedPluginRuntime(
                        "is missing a required package asset",
                    )
                    .into());
                }
            }
            for (name, attested) in assets {
                let path = relative(name)?;
                if !name.starts_with("plugin-runtime/") && !name.starts_with("plugin-bridge/") {
                    return Err(PackageError::Plugin(
                        "runtime asset is outside its package directory",
                    )
                    .into());
                }
                let sha = attested
                    .get("sha256")
                    .and_then(Value::as_str)
                    .filter(|sha| hex(sha))
                    .ok_or(PackageError::Plugin("asset digest is malformed"))?;
                let length = attested
                    .get("bytes")
                    .and_then(Value::as_u64)
                    .ok_or(PackageError::Plugin("asset size is malformed"))?;
                let mut parent = root.to_path_buf();
                if let Some(parents) = path.parent() {
                    for component in parents.components() {
                        parent.push(component);
                        io::directory(&parent)?;
                    }
                }
                if let Some(reporter) = reporter {
                    reporter.file(inputs.len() + 2, 0, &path, length);
                }
                let (actual, counted, executable, stamp) =
                    fingerprint_reporting(&root.join(&path), ASSET_BYTES, reporter)?;
                if !actual.eq_ignore_ascii_case(sha)
                    || counted != length
                    || (name == NODE && !executable)
                {
                    return Err(
                        PackageError::Plugin("runtime asset differs from its attestation").into(),
                    );
                }
                verify_bundled_authenticode(
                    root,
                    &path,
                    expected_publisher,
                    sha,
                    length,
                    name == NODE,
                )?;
                inputs.push(Input {
                    relative: path,
                    bytes: counted,
                    sha256: actual,
                    #[cfg(unix)]
                    executable,
                    identity: InputIdentity::Retained(stamp),
                });
            }
        }
        Some("not-included") => {}
        _ => return Err(PackageError::Package("plugin-runtime status is unsupported").into()),
    }
    Ok(())
}

pub(super) fn commit(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

pub(super) fn relative(value: &str) -> Result<PathBuf, InstallationError> {
    let path = Path::new(value);
    if value.is_empty()
        || value.len() > 1024
        || value.chars().any(char::is_control)
        || value.contains('\\')
        || value
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        || !path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(PackageError::Package("input has an unsafe relative path").into());
    }
    let depth = if path.starts_with("stateengine") {
        18
    } else {
        8
    };
    if path.components().count() > depth {
        return Err(PackageError::Package("input path exceeds its nesting bound").into());
    }
    Ok(path.to_path_buf())
}

pub(super) fn hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl Package {
    #[cfg(test)]
    pub(super) fn verify(root: &Path) -> Result<Self, InstallationError> {
        Self::verify_with_policy(root, None, &PublisherPolicy::default_for_platform())
    }

    pub(super) fn verify_installed(
        root: &Path,
        reporter: Option<&progress::Reporter>,
    ) -> Result<Self, InstallationError> {
        Self::verify_with_policy(root, reporter, &PublisherPolicy::for_installed_version())
    }

    pub(super) fn verify_reporting_with_policy(
        root: &Path,
        enabled: bool,
        phase: &str,
        policy: &PublisherPolicy,
    ) -> Result<Self, InstallationError> {
        progress::during(enabled, phase, |reporter| {
            Self::verify_with_policy(root, Some(reporter), policy)
        })
    }

    pub(super) fn verify_with_policy(
        root: &Path,
        reporter: Option<&progress::Reporter>,
        policy: &PublisherPolicy,
    ) -> Result<Self, InstallationError> {
        let root_stamp = Stamp::directory(root)?;
        if let Some(reporter) = reporter {
            reporter.file(1, 0, Path::new("release-manifest.json"), 0);
        }
        let (bytes, manifest_stamp) =
            snapshot::read(&root.join("release-manifest.json"), MANIFEST_BYTES)?;
        if let Some(reporter) = reporter {
            reporter.bytes(bytes.len() as u64);
        }
        let manifest: Manifest = serde_json::from_slice(&bytes)
            .map_err(PackageError::decode("release-manifest.json"))?;
        if !matches!(manifest.profile.as_str(), "debug" | "release")
            || !matches!(
                manifest.schema.as_str(),
                MANIFEST_SCHEMA | LEGACY_MANIFEST_SCHEMA
            )
            || manifest.target != TARGET
            || !commit(&manifest.engine_version)
        {
            return Err(
                PackageError::Package("schema, platform or build identity is unsupported").into(),
            );
        }
        let inventory = binary_inventory(&manifest)?;
        let aliases = inventory::compat_aliases(
            inventory,
            &manifest.compat_aliases,
            &manifest.compat_aliases_removal,
        )?;

        verify_declared_bounds(&manifest, bytes.len() as u64)?;
        let mut inputs = Vec::new();
        let (receipts, expected_publisher) =
            verify_binaries(root, &manifest, policy, &mut inputs, reporter)?;
        verify_build_receipt(root, &manifest, receipts, &mut inputs, reporter)?;
        verify_plugins(root, &manifest, expected_publisher, &mut inputs, reporter)?;
        let stateengine_entry = stateengine::verify(
            root,
            &manifest.stateengine,
            expected_publisher,
            &mut inputs,
            reporter,
        )?;
        match std::fs::symlink_metadata(root.join("QUICKSTART.md")) {
            Ok(_) => {
                if let Some(reporter) = reporter {
                    reporter.file(inputs.len() + 2, 0, Path::new("QUICKSTART.md"), 0);
                }
                let (sha256, length, _executable, stamp) =
                    fingerprint_reporting(&root.join("QUICKSTART.md"), GUIDE_BYTES, reporter)?;
                inputs.push(Input {
                    relative: "QUICKSTART.md".into(),
                    bytes: length,
                    sha256,
                    #[cfg(unix)]
                    executable: _executable,
                    identity: InputIdentity::Retained(stamp),
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(PackageError::Io {
                    op: "package guide is unreadable",
                    source: error,
                }
                .into())
            }
        }
        let total = inputs
            .iter()
            .try_fold(bytes.len() as u64, |sum, input| {
                sum.checked_add(input.bytes)
            })
            .ok_or(PackageError::Package("byte count overflow"))?;
        if total > PACKAGE_BYTES {
            return Err(PackageError::Package("exceeds its total byte bound").into());
        }
        Ok(Self {
            root: root.to_path_buf(),
            commit: manifest.engine_version,
            inputs,
            manifest: bytes,
            stateengine_entry,
            inventory,
            #[cfg(windows)]
            publisher: manifest.publisher,
            policy: policy.clone(),
            aliases,
            root_stamp,
            manifest_stamp,
        })
    }

    /// The compatibility aliases (alias, target) this package declares.
    pub(super) fn compat_aliases(&self) -> &'static [(&'static str, &'static str)] {
        self.aliases
    }
    pub(super) fn recheck(&self, root: &Path) -> Result<(), InstallationError> {
        self.root_stamp.recheck(root)?;
        self.manifest_stamp
            .recheck(&root.join("release-manifest.json"))?;
        if self.stateengine_entry.is_some() {
            let expected = self
                .inputs
                .iter()
                .filter(|input| matches!(&input.identity, InputIdentity::Content))
                .map(|input| input.relative.clone())
                .collect();
            if stateengine::inventory(root)? != expected {
                return Err(
                    PackageError::VerifiedResource("inventory changed before activation").into(),
                );
            }
        }
        for input in &self.inputs {
            match &input.identity {
                InputIdentity::Retained(stamp) => stamp.recheck(&root.join(&input.relative))?,
                InputIdentity::Content => {
                    // Large resource trees retain content proofs, rather than
                    // one descriptor per file. Copying checks the same digest.
                    let (sha, bytes, _executable, _) =
                        fingerprint(&root.join(&input.relative), ASSET_BYTES)?;
                    #[cfg(unix)]
                    if _executable != input.executable {
                        return Err(PackageError::VerifiedResource(
                            "mode changed before activation",
                        )
                        .into());
                    }
                    if sha != input.sha256 || bytes != input.bytes {
                        return Err(
                            PackageError::VerifiedResource("changed before activation").into()
                        );
                    }
                }
            }
        }
        Ok(())
    }
}

pub(super) fn remaining_input(
    root: &Path,
    path: &Path,
    cap: u64,
    expected_sha: Option<&str>,
    expected_bytes: Option<u64>,
) -> Result<(), InstallationError> {
    let input = root.join(path);
    match std::fs::symlink_metadata(&input) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(PackageError::Io {
                op: "prune remaining input is unreadable",
                source: error,
            }
            .into())
        }
    }
    let (sha, bytes, _executable, stamp) = fingerprint(&input, cap)?;
    if expected_sha.is_some_and(|expected| !sha.eq_ignore_ascii_case(expected))
        || expected_bytes.is_some_and(|expected| bytes != expected)
    {
        return Err(
            PackageError::PruneRemainingInputDiffersManifest(super::display_path(&input)).into(),
        );
    }
    drop(stamp);
    Ok(())
}

pub(super) fn bundled_entry(root: &Path) -> Result<PathBuf, InstallationError> {
    let raw = io::read(&root.join("release-manifest.json"), MANIFEST_BYTES)?;
    let manifest: Manifest =
        serde_json::from_slice(&raw).map_err(PackageError::decode("installed package manifest"))?;
    stateengine::entry(root, &manifest.stateengine)
}
