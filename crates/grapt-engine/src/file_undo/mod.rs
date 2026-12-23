//! Workspace file-undo checkpoint core and product-supplied boundary ports.

mod attribution;
mod error;
mod manifest;
mod observer;
mod origin;
mod provider;

use std::path::Path;

pub use attribution::{
    derived as derived_manifests, select as select_patches, AppliedPatch, UndoSelection,
};
pub use error::FileUndoError;
pub use manifest::{
    capture as capture_artifact, capture_files, encoded as encode_manifest,
    fetch as fetch_artifact, hash as hash_bytes, inverse as invert_manifest, load as load_manifest,
    read_file, save as save_manifest, FileState, Manifest, MAX_FILE_BYTES, MAX_MANIFEST_BYTES,
};
pub use observer::Observer;
pub use origin::Origin;
pub use provider::{lane as patch_files_lane, Provider};

/// Typed failure returned by the product-supplied repository root finder.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct RepositoryRootError(String);

impl RepositoryRootError {
    pub fn new(detail: impl Into<String>) -> Self {
        Self(detail.into())
    }
}

/// Product-supplied ancestor walk for `.git`, preserving ceiling and sandbox rules.
pub type RepositoryRootFinder =
    for<'a> fn(&'a Path, usize) -> Result<Option<&'a Path>, RepositoryRootError>;

/// Opaque typed failure returned by the product-supplied file-undo writer port.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct UndoWriteError(#[source] Box<dyn std::error::Error + Send + Sync>);

impl UndoWriteError {
    pub fn new(source: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self(Box::new(source))
    }
}

/// Parameters for a staged atomic replacement with restored permissions.
#[derive(Clone, Copy)]
pub struct StagedWrite<'a> {
    pub root: &'a Path,
    pub path: &'a Path,
    pub content: &'a [u8],
    pub owner: &'a str,
    pub tag: &'a str,
    pub mode: u32,
}

impl core::fmt::Debug for StagedWrite<'_> {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("StagedWrite")
            .field("root", &self.root)
            .field("path", &self.path)
            .field("owner", &self.owner)
            .field("tag", &self.tag)
            .finish_non_exhaustive()
    }
}

/// Product-supplied atomic file creation and checked staging replacement port.
pub trait UndoFileWriter: Send {
    fn create_bytes(
        &self,
        root: &Path,
        path: &Path,
        content: &[u8],
        restored_mode: Option<u32>,
    ) -> Result<(), UndoWriteError>;

    fn stage_with_mode(
        &self,
        write: StagedWrite<'_>,
        commit_checked: impl FnOnce() -> Result<(), FileUndoError>,
    ) -> Result<(), UndoWriteError>;
}
