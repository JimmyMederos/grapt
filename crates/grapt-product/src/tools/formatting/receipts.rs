//! Original-to-final display receipts, independent of durable checkpoint ownership.
use super::*;
use std::io::Read;
pub(super) type Originals = BTreeMap<PathBuf, Result<Vec<u8>, ReceiptError>>;

impl Context<'_> {
    pub(super) fn preimages(&self, planned: &PlannedSteps) -> Originals {
        let mut originals = BTreeMap::new();
        let Ok(settings) = &self.settings else {
            return originals;
        };
        let mut remaining = 4 * 1024 * 1024;
        for (path, content) in planned.postimages(usize::MAX, &[]) {
            if content.is_none()
                || !settings
                    .0
                    .values()
                    .any(|entry| !entry.disabled && matches_extension(path, entry))
            {
                continue;
            }
            let original = (|| {
                let target = self.root.join(path);
                match std::fs::symlink_metadata(&target) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        return Ok(Vec::new())
                    }
                    Err(error) => return Err(ReceiptError::Metadata(error)),
                    Ok(_) => {}
                }
                let requested = path.to_str().ok_or(ReceiptError::PathNotUtf8)?;
                let target = paths::resolve_existing_typed(self.root, requested, true)
                    .map_err(ReceiptError::PathResolution)?;
                let mut bytes = Vec::new();
                coding::patch::open_stage(&target)
                    .map_err(ReceiptError::Open)?
                    .take((remaining as u64).min(FILE_EFFECT_MAX_BYTES) + 1)
                    .read_to_end(&mut bytes)
                    .map_err(ReceiptError::Read)?;
                if bytes.len() > remaining || bytes.len() as u64 > FILE_EFFECT_MAX_BYTES {
                    return Err(ReceiptError::PreimagesBound);
                }
                remaining -= bytes.len();
                Ok(bytes)
            })();
            originals.insert(path.to_path_buf(), original);
        }
        originals
    }
}

pub(super) fn metadata(
    path: &Path,
    original: Option<&Result<Vec<u8>, ReceiptError>>,
    after: &[u8],
) -> Value {
    let mut meta = match original {
        Some(Ok(before)) => {
            let path = path.to_string_lossy();
            coding::patch::diff_metadata(&path, Some(before), Some(after))
        }
        _ => json!({"relativePath":path,"patchOmitted":true,"countsAvailable":false,"diff":null,
            "omittedReason":original.and_then(|result| result.as_ref().err()).map(ToString::to_string).unwrap_or_else(|| "formatter diff preimage absent".into())}),
    };
    if let Some(object) = meta.as_object_mut() {
        object.insert("sha256".into(), coding::patch::sha256(after).into());
    }
    meta
}

pub(super) fn annotate(
    output: &[u8],
    feedback: Vec<Value>,
    images: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<Vec<u8>, ReceiptError> {
    let mut value: Value = serde_json::from_slice(output).map_err(ReceiptError::Json)?;
    if value.get("files").is_none() {
        value["files"] = json!([]);
    }
    let files = value["files"]
        .as_array_mut()
        .ok_or(ReceiptError::FilesNotArray)?;
    for file in feedback.iter().filter_map(|item| item.get("file")) {
        if let Some(existing) = files
            .iter_mut()
            .find(|existing| existing["relativePath"] == file["relativePath"])
        {
            *existing = file.clone();
        } else {
            files.push(file.clone());
        }
    }
    if let [(_, bytes)] = images.iter().collect::<Vec<_>>().as_slice() {
        for field in ["bytes", "afterBytes"] {
            if value.get(field).is_some() {
                value[field] = bytes.len().into();
            }
        }
        if value.get("sha256").is_some() {
            value["sha256"] = coding::patch::sha256(bytes).into();
        }
    }
    value["formatting"] = feedback.into();
    serde_json::to_vec(&value).map_err(ReceiptError::Json)
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ReceiptError {
    #[error("formatter diff path is not UTF-8")]
    PathNotUtf8,
    #[error("formatter diff preimages exceed byte bound")]
    PreimagesBound,
    #[error("file result files is not an array")]
    FilesNotArray,
    #[error("formatter diff preimage metadata unavailable")]
    Metadata(#[source] std::io::Error),
    #[error("formatter diff preimage open failed")]
    Open(#[source] std::io::Error),
    #[error("formatter diff preimage read failed")]
    Read(#[source] std::io::Error),
    #[error("{0}")]
    PathResolution(#[source] paths::ResolveError),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
}
