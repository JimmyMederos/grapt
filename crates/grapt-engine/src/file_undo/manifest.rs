//! Immutable checkpoint manifests use the existing artifact store.
use super::error::FileUndoError;
use super::origin::Origin;
use grapt_store::artifact::{
    ArtifactKind, ArtifactStore, CaptureBound, FilesystemArtifactStore, ReadBudget, Sensitivity,
};
use grapt_types::{ArtifactId, ArtifactRef, CaptureDisposition, MessageId, WorkspaceCheckpointId};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

pub(super) const MAX_FILES: usize = 32;
pub const MAX_FILE_BYTES: u64 = 1_048_576;
pub const MAX_MANIFEST_BYTES: u64 = 128 * 1024;

#[derive(Clone)]
pub struct FileState {
    pub path: PathBuf,
    pub content: Option<ArtifactRef>,
    pub hash: Option<String>,
    pub mode: u32,
}

impl core::fmt::Debug for FileState {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // Captured hashes and lengths describe secret-bearing before-images.
        formatter
            .debug_struct("FileState")
            .field("path", &self.path)
            .field("present", &self.content.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub struct Manifest {
    pub root: PathBuf,
    pub input: MessageId,
    pub origin: Option<Origin>,
    pub files: Vec<FileState>,
    // None is a capture. A restore target binds the exact post-patch states;
    // the immutable target identity therefore also binds its preconditions.
    pub expected: Option<Vec<FileState>>,
}

impl core::fmt::Debug for Manifest {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("Manifest")
            .field("root", &self.root)
            .field("input", &self.input)
            .field("files", &self.files.len())
            .field("has_expected", &self.expected.is_some())
            .finish_non_exhaustive()
    }
}

pub(super) fn validate_relative(relative: &Path) -> Result<(), FileUndoError> {
    checked_path(None, relative).map(|_| ())
}

pub(super) fn safe_path(root: &Path, relative: &Path) -> Result<PathBuf, FileUndoError> {
    checked_path(Some(root), relative)
}

fn checked_path(root: Option<&Path>, relative: &Path) -> Result<PathBuf, FileUndoError> {
    if relative.as_os_str().is_empty() || relative.as_os_str().len() > 4096 {
        return Err(FileUndoError::Undo("path is empty or too long"));
    }
    let mut path = root.map(Path::to_path_buf).unwrap_or_default();
    let mut depth = 0usize;
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(FileUndoError::Undo("path escapes the workspace"));
        };
        if name.to_str().is_none_or(|name| {
            [
                grapt_types::profile_names::Spelling::Current.project_dir(),
                grapt_types::profile_names::Spelling::Legacy.project_dir(),
            ]
            .iter()
            .any(|project| name.eq_ignore_ascii_case(project))
                || matches!(
                    name.to_ascii_lowercase().as_str(),
                    ".git" | ".stateengine" | ".codex" | "agents.md" | "claude.md"
                )
        }) {
            return Err(FileUndoError::Undo("path names protected control metadata"));
        }
        depth += 1;
        if depth > 32 {
            return Err(FileUndoError::Undo("path exceeds its depth bound"));
        }
        path.push(name);
        if root.is_none() {
            continue;
        }
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if linked(&metadata) => {
                return Err(FileUndoError::Undo("refuses links and reparse points"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(FileUndoError::Unreadable {
                    what: "path",
                    source: error,
                })
            }
        }
    }
    Ok(path)
}

pub(super) fn linked(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_type().is_symlink() || metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

pub fn hash(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn read_file(root: &Path, relative: &Path) -> Result<Option<(Vec<u8>, u32)>, FileUndoError> {
    use std::io::Read;
    let path = safe_path(root, relative)?;
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(FileUndoError::Unreadable {
                what: "file",
                source: error,
            })
        }
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err(FileUndoError::Undo(
                "capture refuses files with multiple hard links",
            ));
        }
    }
    if !metadata.is_file() || linked(&metadata) || metadata.len() > MAX_FILE_BYTES {
        return Err(FileUndoError::Undo(
            "supports regular unlinked files up to 1 MiB",
        ));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    std::fs::File::open(&path)?
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(FileUndoError::Undo("file grew beyond its bound"));
    }
    // The effect path rechecks this hash immediately before its own writes.
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o777
    };
    #[cfg(not(unix))]
    let mode = u32::from(metadata.permissions().readonly());
    Ok(Some((bytes, mode)))
}

pub fn capture_files(
    store: &FilesystemArtifactStore,
    root: PathBuf,
    input: MessageId,
    paths: &[PathBuf],
) -> Result<Manifest, FileUndoError> {
    if paths.is_empty() || paths.len() > MAX_FILES {
        return Err(FileUndoError::Undo("capture requires 1–32 paths"));
    }
    let mut seen = BTreeSet::new();
    let mut files = Vec::with_capacity(paths.len());
    for path in paths {
        let key = if cfg!(windows) {
            PathBuf::from(
                path.to_str()
                    .ok_or(FileUndoError::Undo("path is not UTF-8"))?
                    .to_lowercase(),
            )
        } else {
            path.clone()
        };
        if !seen.insert(key) {
            return Err(FileUndoError::Undo("capture repeats a path"));
        }
        let (content, hash, mode) = match read_file(&root, path)? {
            None => (None, None, 0),
            Some((bytes, mode)) => {
                let digest = hash(&bytes);
                (
                    Some(capture(store, &bytes, MAX_FILE_BYTES)?),
                    Some(digest),
                    mode,
                )
            }
        };
        files.push(FileState {
            path: path.clone(),
            content,
            hash,
            mode,
        });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(Manifest {
        root,
        input,
        origin: None,
        files,
        expected: None,
    })
}

pub fn capture(
    store: &FilesystemArtifactStore,
    bytes: &[u8],
    limit: u64,
) -> Result<ArtifactRef, FileUndoError> {
    let bound =
        CaptureBound::new(limit, 8192).ok_or(FileUndoError::Invalid("checkpoint capture bound"))?;
    let captured = store.capture(
        bytes,
        bound,
        ArtifactKind::CapturedOutput,
        Sensitivity::SecretBearing,
    )?;
    if !captured.disposition().is_complete() {
        return Err(FileUndoError::Checkpoint("capture was truncated"));
    }
    Ok(captured.reference().clone())
}

fn file_json(file: &FileState) -> Value {
    json!({"path":file.path, "content":file.content.as_ref().map(|reference| json!({"id":reference.id().as_str(), "length":reference.length(), "digest":reference.digest().as_str()})),"sha256":file.hash,"mode":file.mode})
}

pub fn save(
    store: &FilesystemArtifactStore,
    manifest: &Manifest,
) -> Result<WorkspaceCheckpointId, FileUndoError> {
    let bytes = encoded(manifest)?;
    WorkspaceCheckpointId::new(capture(store, &bytes, MAX_MANIFEST_BYTES)?.id().as_str())
        .ok_or(FileUndoError::Checkpoint("identity is invalid"))
}

/// The identity [`save`] gives this manifest, without storing it.
pub(super) fn identity(
    store: &FilesystemArtifactStore,
    manifest: &Manifest,
) -> Result<String, FileUndoError> {
    store
        .identify(
            &encoded(manifest)?,
            ArtifactKind::CapturedOutput,
            Sensitivity::SecretBearing,
        )
        .map(|id| id.as_str().to_owned())
        .ok_or(FileUndoError::Checkpoint("identity is invalid"))
}

/// The redo target of an undo target: the same files and origin, with each
/// file's before- and after-image swapped.
pub fn inverse(undo: Manifest) -> Result<Manifest, FileUndoError> {
    let after = undo.expected.ok_or(FileUndoError::Undo(
        "target has no post-patch preconditions",
    ))?;
    Ok(Manifest {
        root: undo.root,
        input: undo.input,
        origin: undo.origin,
        files: after,
        expected: Some(undo.files),
    })
}

pub fn encoded(manifest: &Manifest) -> Result<Vec<u8>, FileUndoError> {
    let bytes = serde_json::to_vec(
        &json!({"version":1,"root":manifest.root,"input":manifest.input.as_str(),
        "origin":manifest.origin.as_ref().map(Origin::encode).transpose()?,
        "files":manifest.files.iter().map(file_json).collect::<Vec<_>>(),
        "expected":manifest.expected.as_ref().map(|files| files.iter().map(file_json).collect::<Vec<_>>())}),
    )?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(FileUndoError::Checkpoint("manifest exceeds its bound"));
    }
    Ok(bytes)
}

pub fn fetch(
    store: &FilesystemArtifactStore,
    reference: &ArtifactRef,
    limit: u64,
) -> Result<Vec<u8>, FileUndoError> {
    if reference.length() > limit {
        return Err(FileUndoError::Checkpoint("payload exceeds its bound"));
    }
    let metadata = store.stat(reference.id())?;
    if metadata.reference() != *reference
        || metadata.disposition() != CaptureDisposition::Complete
        || !metadata.sensitivity().is_secret_bearing()
    {
        return Err(FileUndoError::Checkpoint(
            "artifact metadata differs from its capture",
        ));
    }
    let budget =
        ReadBudget::new(limit.max(1)).ok_or(FileUndoError::Invalid("checkpoint read bound"))?;
    let mut bytes = Vec::with_capacity(reference.length() as usize);
    let mut offset = 0;
    for _ in 0..256 {
        let page = store.fetch(reference, offset, budget)?;
        if (bytes.len() as u64).saturating_add(page.bytes().len() as u64) > limit {
            return Err(FileUndoError::Checkpoint("read exceeded its bound"));
        }
        bytes.extend_from_slice(page.bytes());
        match page.next_offset() {
            Some(next) if next > offset => offset = next,
            Some(_) => return Err(FileUndoError::Checkpoint("paging did not advance")),
            None => return Ok(bytes),
        }
    }
    Err(FileUndoError::Checkpoint("exceeded its page bound"))
}

pub fn load(
    store: &FilesystemArtifactStore,
    checkpoint: &WorkspaceCheckpointId,
) -> Result<Manifest, FileUndoError> {
    let id = ArtifactId::new(checkpoint.as_str())
        .ok_or(FileUndoError::Invalid("checkpoint artifact identity"))?;
    let reference = store.stat(&id)?.reference();
    let bytes = fetch(store, &reference, MAX_MANIFEST_BYTES)?;
    let value: Value = serde_json::from_slice(&bytes)?;
    let object = value
        .as_object()
        .filter(|object| object.len() == 6)
        .ok_or(FileUndoError::Invalid("checkpoint manifest object"))?;
    if object.get("version").and_then(Value::as_u64) != Some(1) {
        return Err(FileUndoError::Unsupported("checkpoint manifest"));
    }
    let root = object
        .get("root")
        .and_then(Value::as_str)
        .filter(|value| value.len() <= 4096)
        .map(PathBuf::from)
        .ok_or(FileUndoError::Invalid("checkpoint root"))?;
    if !root.is_absolute() {
        return Err(FileUndoError::Checkpoint("root is not absolute"));
    }
    let input = object
        .get("input")
        .and_then(Value::as_str)
        .filter(|value| value.len() <= 512)
        .ok_or(FileUndoError::Checkpoint("input is missing or oversized"))?
        .parse::<MessageId>()?;
    let origin = match object.get("origin") {
        Some(Value::Null) => None,
        Some(value) => Some(Origin::decode(value)?),
        None => return Err(FileUndoError::Checkpoint("origin field is missing")),
    };
    if origin
        .as_ref()
        .is_some_and(|origin| origin.worktree.root().as_canonical() != root.to_str())
    {
        return Err(FileUndoError::Checkpoint("origin names another root"));
    }
    let files = decode_files(
        &root,
        object
            .get("files")
            .ok_or(FileUndoError::Missing("checkpoint files"))?,
    )?;
    let expected = match object.get("expected") {
        Some(Value::Null) => None,
        Some(value) => Some(decode_files(&root, value)?),
        None => return Err(FileUndoError::Missing("checkpoint preconditions")),
    };
    if expected.as_ref().is_some_and(|expected| {
        expected.len() != files.len() || !expected.iter().zip(&files).all(|(a, b)| a.path == b.path)
    }) {
        return Err(FileUndoError::Checkpoint(
            "preconditions select different paths",
        ));
    }
    Ok(Manifest {
        root,
        input,
        origin,
        files,
        expected,
    })
}

fn decode_files(_root: &Path, value: &Value) -> Result<Vec<FileState>, FileUndoError> {
    let rows = value
        .as_array()
        .filter(|rows| !rows.is_empty() && rows.len() <= MAX_FILES)
        .ok_or(FileUndoError::Checkpoint("path bound exceeded"))?;
    let mut files = Vec::with_capacity(rows.len());
    for row in rows {
        let object = row
            .as_object()
            .filter(|object| object.len() == 4)
            .ok_or(FileUndoError::Invalid("checkpoint file"))?;
        let path = PathBuf::from(
            object
                .get("path")
                .and_then(Value::as_str)
                .ok_or(FileUndoError::Missing("checkpoint path"))?,
        );
        validate_relative(&path)?;
        if files
            .last()
            .is_some_and(|last: &FileState| last.path >= path)
        {
            return Err(FileUndoError::Checkpoint(
                "paths are duplicated or unsorted",
            ));
        }
        let content = match object.get("content") {
            Some(Value::Null) => None,
            Some(Value::Object(blob)) if blob.len() == 3 => {
                let id = blob
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(ArtifactId::new)
                    .ok_or(FileUndoError::Invalid("checkpoint blob identity"))?;
                let length = blob
                    .get("length")
                    .and_then(Value::as_u64)
                    .filter(|length| *length <= MAX_FILE_BYTES)
                    .ok_or(FileUndoError::Invalid("checkpoint blob length"))?;
                let digest = blob
                    .get("digest")
                    .and_then(Value::as_str)
                    .and_then(grapt_types::ArtifactDigest::new)
                    .ok_or(FileUndoError::Invalid("checkpoint digest"))?;
                Some(ArtifactRef::new(id, length, digest))
            }
            _ => return Err(FileUndoError::Invalid("checkpoint content reference")),
        };
        let hash = match object.get("sha256") {
            Some(Value::Null) if content.is_none() => None,
            Some(Value::String(hash))
                if content.is_some()
                    && hash.len() == 64
                    && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
            {
                Some(hash.clone())
            }
            _ => return Err(FileUndoError::Invalid("checkpoint file hash")),
        };
        let mode = object
            .get("mode")
            .and_then(Value::as_u64)
            .filter(|mode| *mode <= 0o777)
            .ok_or(FileUndoError::Invalid("checkpoint mode"))? as u32;
        files.push(FileState {
            path,
            content,
            hash,
            mode,
        });
    }
    Ok(files)
}
