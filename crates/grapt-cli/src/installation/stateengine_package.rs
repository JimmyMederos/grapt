//! The separately licensed resource inventory joins the existing package copy.
use super::*;
use crate::installation::{error::PackageError, fingerprint::remaining_input, InstallationError};

const FILES: usize = 8193; // Includes the payload manifest itself.
const PAYLOAD_BYTES: u64 = 512 * 1024 * 1024;
const PAYLOAD_MANIFEST_BYTES: u64 = 2 * 1024 * 1024;

fn assets(value: &Value) -> Result<Option<&serde_json::Map<String, Value>>, InstallationError> {
    if value.is_null() || value.get("status").and_then(Value::as_str) == Some("not-included") {
        return Ok(None);
    }
    if value.get("status").and_then(Value::as_str) != Some("included") {
        return Err(PackageError::Package("StateEngine status is unsupported").into());
    }
    let assets = value
        .get("assets")
        .and_then(Value::as_object)
        .filter(|assets| !assets.is_empty() && assets.len() <= FILES)
        .ok_or(PackageError::StateEngine(
            "asset count is outside its bound",
        ))?;
    Ok(Some(assets))
}

pub(super) fn declared(value: &Value) -> Result<u64, InstallationError> {
    let Some(assets) = assets(value)? else {
        return Ok(0);
    };
    assets.values().try_fold(0_u64, |sum, asset| {
        let bytes = asset
            .get("bytes")
            .and_then(Value::as_u64)
            .filter(|bytes| *bytes <= ASSET_BYTES)
            .ok_or(PackageError::StateEngine("asset size exceeds its bound"))?;
        sum.checked_add(bytes)
            .filter(|sum| *sum <= PAYLOAD_BYTES)
            .ok_or(InstallationError::Package(PackageError::StateEngine(
                "payload exceeds its total byte bound",
            )))
    })
}

fn resource(value: &str) -> Result<PathBuf, InstallationError> {
    if value.contains(['\\', ':']) {
        return Err(PackageError::StateEngine("asset has an unsafe path").into());
    }
    let path = relative(value)?;
    if !path.starts_with("stateengine") || path.components().count() < 2 {
        return Err(PackageError::StateEngine("asset is outside its package directory").into());
    }
    Ok(path)
}

fn payload_resource(value: &Value) -> Result<PathBuf, InstallationError> {
    resource(&format!(
        "stateengine/{}",
        value
            .as_str()
            .ok_or(PackageError::StateEngine("payload path is absent"))?
    ))
}

pub(super) fn inventory(root: &Path) -> Result<BTreeSet<PathBuf>, InstallationError> {
    let mut pending = vec![(root.join("stateengine"), 0)];
    let mut files = BTreeSet::new();
    let mut entries = 0;
    while let Some((directory, depth)) = pending.pop() {
        if depth > 17 {
            return Err(
                PackageError::StateEngine("resource tree exceeds its nesting bound").into(),
            );
        }
        io::directory(&directory)?;
        for entry in std::fs::read_dir(directory)
            .map_err(PackageError::io("StateEngine directory cannot be read"))?
        {
            entries += 1;
            if entries > FILES * 2 {
                return Err(
                    PackageError::StateEngine("resource tree exceeds its entry bound").into(),
                );
            }
            let entry = entry.map_err(PackageError::io("StateEngine entry cannot be read"))?;
            let path = entry.path();
            let kind = entry
                .file_type()
                .map_err(PackageError::io("StateEngine type cannot be read"))?;
            if kind.is_dir() {
                pending.push((path, depth + 1));
            } else if kind.is_file() {
                files.insert(
                    path.strip_prefix(root)
                        .map_err(PackageError::StateEngineInventoryEscaped)?
                        .to_path_buf(),
                );
            } else {
                return Err(
                    PackageError::StateEngine("resource tree contains a nonregular entry").into(),
                );
            }
        }
    }
    Ok(files)
}

pub(super) fn verify(
    root: &Path,
    value: &Value,
    expected_publisher: Option<&str>,
    inputs: &mut Vec<Input>,
    reporter: Option<&progress::Reporter>,
) -> Result<Option<PathBuf>, InstallationError> {
    let Some(assets) = assets(value)? else {
        return Ok(None);
    };
    declared(value)?;
    let entry = resource(
        value
            .get("entry")
            .and_then(Value::as_str)
            .ok_or(PackageError::StateEngine("entry is absent"))?,
    )?;
    let (manifest_name, schema, native) = match (
        assets.contains_key("stateengine/native-payload.json"),
        assets.contains_key("stateengine/stateengine-payload.json"),
    ) {
        (true, false) => (
            "stateengine/native-payload.json",
            "stateengine.native-payload/v1",
            true,
        ),
        (false, true) => (
            "stateengine/stateengine-payload.json",
            "stateengine.se-payload.v1",
            false,
        ),
        _ => {
            return Err(
                PackageError::StateEngine("payload manifest is missing or ambiguous").into(),
            )
        }
    };
    let manifest_path = Path::new(manifest_name);
    let (raw, _stamp) = snapshot::read(&root.join(manifest_path), PAYLOAD_MANIFEST_BYTES)?;
    let digest = format!("{:x}", Sha256::digest(&raw));
    if value.get("manifest_sha256").and_then(Value::as_str) != Some(digest.as_str()) {
        return Err(PackageError::StateEngine("manifest differs from its attestation").into());
    }
    let payload: Value = serde_json::from_slice(&raw)
        .map_err(PackageError::decode("StateEngine payload manifest"))?;
    if payload.get("schema").and_then(Value::as_str) != Some(schema)
        || (native
            && (payload.get("runtime").and_then(Value::as_str) != Some("rust-embedded")
                || payload.get("node").is_some()))
        || payload.get("name").and_then(Value::as_str) != Some("stateengine")
        || payload.get("target").and_then(Value::as_str) != Some(TARGET)
        || value.get("target").and_then(Value::as_str) != Some(TARGET)
        || payload.get("version") != value.get("version")
        || payload.get("source_commit") != value.get("source_commit")
        || !value
            .get("source_commit")
            .and_then(Value::as_str)
            .is_some_and(commit)
        || payload_resource(
            payload
                .get("entry")
                .ok_or(PackageError::StateEngine("entry is absent"))?,
        )? != entry
    {
        return Err(PackageError::StateEngine("payload and package identities disagree").into());
    }
    let files = payload
        .get("files")
        .and_then(Value::as_object)
        .ok_or(PackageError::StateEngine("payload has no file inventory"))?;
    if files.len() + 1 != assets.len() || !assets.contains_key(&manifest_path.to_string_lossy()[..])
    {
        return Err(PackageError::StateEngine("payload and package inventories disagree").into());
    }
    let node = verify_required_resources(&payload, assets, &entry, manifest_path, native)?;
    let expected = assets
        .keys()
        .map(|name| resource(name))
        .collect::<Result<BTreeSet<_>, _>>()?;
    if inventory(root)? != expected {
        return Err(
            PackageError::StateEngine("resource tree contains unlisted or missing files").into(),
        );
    }
    PayloadInventory {
        assets,
        files,
        entry: &entry,
        manifest: manifest_path,
        node: (!native).then_some(node),
        expected_publisher,
    }
    .verify(root, inputs, reporter)?;
    Ok(Some(entry))
}

fn verify_required_resources(
    payload: &Value,
    assets: &serde_json::Map<String, Value>,
    entry: &Path,
    manifest_path: &Path,
    native: bool,
) -> Result<&'static Path, InstallationError> {
    let mut required = vec![entry.to_path_buf(), manifest_path.to_path_buf()];
    for field in ["license_path", "notices_path"] {
        required.push(payload_resource(
            payload
                .get(field)
                .ok_or(PackageError::StateEngine("legal notice is absent"))?,
        )?);
    }
    let node = if cfg!(windows) {
        Path::new("stateengine/node.exe")
    } else {
        Path::new("stateengine/node")
    };
    if !native {
        required.push(payload_resource(
            payload
                .get("node")
                .and_then(|node| node.get("license_path"))
                .ok_or(PackageError::StateEngine("Node license is absent"))?,
        )?);
        required.push(node.to_path_buf());
    }
    if required
        .iter()
        .any(|path| !assets.contains_key(&path.to_string_lossy()[..]))
    {
        return Err(PackageError::StateEngine(
            "runtime or legal notice is missing from its inventory",
        )
        .into());
    }
    Ok(node)
}

struct PayloadInventory<'a> {
    assets: &'a serde_json::Map<String, Value>,
    files: &'a serde_json::Map<String, Value>,
    entry: &'a Path,
    manifest: &'a Path,
    node: Option<&'a Path>,
    expected_publisher: Option<&'a str>,
}

impl PayloadInventory<'_> {
    fn verify(
        &self,
        root: &Path,
        inputs: &mut Vec<Input>,
        reporter: Option<&progress::Reporter>,
    ) -> Result<(), InstallationError> {
        for (name, asset) in self.assets {
            let path = resource(name)?;
            if path != self.manifest {
                let inner = name
                    .strip_prefix("stateengine/")
                    .ok_or(PackageError::StateEngine("resource prefix is malformed"))?;
                if self.files.get(inner) != Some(asset) {
                    return Err(PackageError::StateEngine(
                        "payload and package file attestations disagree",
                    )
                    .into());
                }
            }
            let sha = asset
                .get("sha256")
                .and_then(Value::as_str)
                .filter(|sha| hex(sha))
                .ok_or(PackageError::StateEngine("resource digest is malformed"))?;
            let bytes = asset
                .get("bytes")
                .and_then(Value::as_u64)
                .ok_or(PackageError::StateEngine("resource size is malformed"))?;
            if let Some(reporter) = reporter {
                reporter.file(inputs.len() + 2, 0, &path, bytes);
            }
            let (actual, counted, executable, _stamp) =
                fingerprint_reporting(&root.join(&path), ASSET_BYTES, reporter)?;
            if actual != sha
                || counted != bytes
                || (!cfg!(windows)
                    && (path == self.entry || self.node.is_some_and(|node| path == node))
                    && !executable)
            {
                return Err(PackageError::StateEngine(
                    "resource differs from its digest, size or executable mode",
                )
                .into());
            }
            verify_bundled_authenticode(
                root,
                &path,
                self.expected_publisher,
                sha,
                bytes,
                path == self.entry || self.node.is_some_and(|node| path == node),
            )?;
            inputs.push(Input {
                relative: path,
                bytes,
                sha256: actual,
                #[cfg(unix)]
                executable,
                identity: InputIdentity::Content,
            });
        }
        Ok(())
    }
}

pub(in crate::installation) fn prune(
    root: &Path,
    value: &Value,
    paths: &mut BTreeSet<PathBuf>,
) -> Result<(), InstallationError> {
    declared(value)?;
    let Some(assets) = assets(value)? else {
        return Ok(());
    };
    for (name, asset) in assets {
        let path = resource(name)?;
        let sha = asset
            .get("sha256")
            .and_then(Value::as_str)
            .filter(|sha| hex(sha))
            .ok_or(PackageError::PruneStateEngine("digest is malformed"))?;
        let bytes = asset
            .get("bytes")
            .and_then(Value::as_u64)
            .ok_or(PackageError::PruneStateEngine("size is malformed"))?;
        remaining_input(root, &path, ASSET_BYTES, Some(sha), Some(bytes))?;
        paths.insert(path);
    }
    Ok(())
}

pub(super) fn entry(root: &Path, value: &Value) -> Result<PathBuf, InstallationError> {
    let assets = assets(value)?.ok_or(PackageError::StateEngineNotIncluded)?;
    if value.get("target").and_then(Value::as_str) != Some(TARGET) {
        return Err(PackageError::BundledStateEngine("target is unsupported").into());
    }
    let path = resource(
        value
            .get("entry")
            .and_then(Value::as_str)
            .ok_or(PackageError::BundledStateEngine("entry is absent"))?,
    )?;
    if !assets.contains_key(&path.to_string_lossy()[..]) {
        return Err(PackageError::BundledStateEngine("entry is not an attested resource").into());
    }
    #[cfg(windows)]
    if path
        .extension()
        .is_none_or(|extension| !extension.to_string_lossy().eq_ignore_ascii_case("exe"))
    {
        return Err(PackageError::BundledStateEngine("requires a native Windows entry").into());
    }
    Ok(root.join(path))
}
