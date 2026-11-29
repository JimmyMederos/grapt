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
}
