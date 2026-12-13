//! Sandbox network and filesystem policy vocabulary.

use std::path::PathBuf;

/// Network policy for the contained process and its descendants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkAccess {
    Off,
    On,
}

/// Native filesystem paths, resolved by the effect owner before spawning.
/// Protected paths remain readable but cannot be written, even beneath a
/// writable root; denied paths cannot be read either. Missing protected paths
/// are valid so creating a new config file cannot evade the restriction.
#[derive(Debug, Clone)]
pub struct Policy {
    pub readable_roots: Vec<PathBuf>,
    pub writable_roots: Vec<PathBuf>,
    pub protected_paths: Vec<PathBuf>,
    pub denied_paths: Vec<PathBuf>,
    pub network: NetworkAccess,
    /// Protected or denied files another program reads whenever they exist,
    /// so a missing one cannot be held by an empty placeholder directory.
    pub file_placeholders: Vec<FilePlaceholder>,
}

/// A protected or denied path that names a file. While a contained command
/// runs, a missing one is held by a read-only file of `contents` rather than
/// an empty directory, so programs that read it whenever it exists keep
/// working. A denied one whose directory is missing is not held at all. Each
/// placeholder's path must also be a protected or denied path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePlaceholder {
    pub path: PathBuf,
    pub contents: Vec<u8>,
}
