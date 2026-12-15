//! Decode Git's NUL-delimited inventory before allocating any plugin blobs.
use super::snapshot::{CapturedFile, Snapshot};
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct Blob {
    pub(super) oid: String,
    pub(super) path: String,
    pub(super) bytes: usize,
    pub(super) executable: bool,
}
pub(super) struct Inventory {
    pub(super) blobs: Vec<Blob>,
    directories: BTreeSet<String>,
}
impl Inventory {
    pub(super) fn parse(output: &[u8]) -> Result<Self, InventoryError> {
        if output.len() > 5 * 1024 * 1024 {
            return Err(InventoryError::OutputBound);
        }
        if !output.is_empty() && output.last() != Some(&0) {
            return Err(InventoryError::Incomplete);
        }
        let mut blobs = Vec::new();
        let mut directories = BTreeSet::new();
        let mut paths = BTreeSet::new();
        let mut total = 0usize;
        for row in output
            .split(|byte| *byte == 0)
            .filter(|row| !row.is_empty())
        {
            let row = std::str::from_utf8(row).map_err(InventoryError::PathEncoding)?;
            let (metadata, path) = row.split_once('\t').ok_or(InventoryError::MissingPath)?;
            let mut fields = metadata.split_whitespace();
            let mode = fields.next().ok_or(InventoryError::MissingMode)?;
            if !matches!(mode, "100644" | "100755") || fields.next() != Some("blob") {
                return Err(InventoryError::SpecialFile);
            }
            let oid = fields.next().ok_or(InventoryError::MissingObject)?;
            if !matches!(oid.len(), 40 | 64) || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(InventoryError::InvalidObject);
            }
            let bytes = fields
                .next()
                .ok_or(InventoryError::MissingBlobSize)?
                .parse::<usize>()
                .map_err(InventoryError::BlobSize)?;
            total = total
                .checked_add(bytes)
                .ok_or(InventoryError::ByteOverflow)?;
            if fields.next().is_some() || bytes > 16 * 1024 * 1024 || total > 64 * 1024 * 1024 {
                return Err(InventoryError::TreeSize);
            }
            if path.is_empty()
                || path.len() > 1024
                || path.contains([':', '\\'])
                || path.chars().any(char::is_control)
            {
                return Err(InventoryError::PathBound);
            }
            let parts = path.split('/').collect::<Vec<_>>();
            if parts.len() > 33 || parts.iter().any(|part| matches!(*part, "" | "." | "..")) {
                return Err(InventoryError::PathEscapes);
            }
            if !paths.insert(path.to_owned()) {
                return Err(InventoryError::DuplicatePath);
            }
            for (index, _) in path.match_indices('/') {
                directories.insert(path[..index].to_owned());
            }
            if paths.len().saturating_add(directories.len()) > 4096 {
                return Err(InventoryError::EntryLimit);
            }
            blobs.push(Blob {
                oid: oid.to_owned(),
                path: path.to_owned(),
                bytes,
                executable: mode == "100755",
            });
        }
        if directories.iter().any(|path| paths.contains(path)) {
            return Err(InventoryError::ConflictingPath);
        }
        Ok(Self { blobs, directories })
    }
    pub(super) fn finish(self, contents: Vec<Vec<u8>>) -> Result<Snapshot, InventoryError> {
        if contents.len() != self.blobs.len() {
            return Err(InventoryError::MissingBlob);
        }
        let mut files = BTreeMap::new();
        for (blob, bytes) in self.blobs.into_iter().zip(contents) {
            if blob.bytes != bytes.len() {
                return Err(InventoryError::BlobChanged);
            }
            files.insert(
                blob.path,
                CapturedFile {
                    bytes,
                    executable: cfg!(unix) && blob.executable,
                },
            );
        }
        Ok(Snapshot::from_files(files, self.directories)?)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum InventoryError {
    #[error("plugin Git path is not UTF-8")]
    PathEncoding(#[source] std::str::Utf8Error),
    #[error("plugin Git blob size is malformed")]
    BlobSize(#[source] std::num::ParseIntError),
    #[error("{0}")]
    Snapshot(#[from] super::snapshot::SnapshotError),
    #[error("plugin Git inventory exceeds 5 MiB")]
    OutputBound,
    #[error("plugin Git inventory is incomplete")]
    Incomplete,
    #[error("plugin Git inventory has no path")]
    MissingPath,
    #[error("plugin Git file mode is absent")]
    MissingMode,
    #[error("plugin Git tree contains a link, submodule or special file")]
    SpecialFile,
    #[error("plugin Git object identity is absent")]
    MissingObject,
    #[error("plugin Git object identity is malformed")]
    InvalidObject,
    #[error("plugin Git blob size is absent")]
    MissingBlobSize,
    #[error("plugin Git size overflowed")]
    ByteOverflow,
    #[error("plugin Git tree exceeds its file or 64 MiB bound")]
    TreeSize,
    #[error("plugin Git resource path is not portable and bounded")]
    PathBound,
    #[error("plugin Git resource path escapes its root or depth bound")]
    PathEscapes,
    #[error("plugin Git inventory repeats a path")]
    DuplicatePath,
    #[error("plugin Git tree exceeds 4096 entries")]
    EntryLimit,
    #[error("plugin Git resource is both a file and directory")]
    ConflictingPath,
    #[error("plugin Git acquisition omitted a blob")]
    MissingBlob,
    #[error("plugin Git blob changed size during acquisition")]
    BlobChanged,
}
