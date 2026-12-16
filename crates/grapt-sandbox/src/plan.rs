//! Prepared shell isolation plan, configuration policy, and protection fences.
//! Configuration selects policy; only the native child reports what actually
//! enforced it.

use std::path::{Path, PathBuf};

use grapt_types::RealizedEnforcement;
use serde::{Deserialize, Serialize};

mod config;
mod git;
mod notice;

pub use config::private_paths;

/// One configuration document's sandbox section, tagged with whether it came
/// from a user-owned source (which may widen roots) or a repository source
/// (which may only tighten isolation and disable network).
#[derive(Debug, Clone)]
pub struct ConfigDocument {
    pub user_owned: bool,
    pub sandbox: Option<serde_json::Value>,
}

/// Resolved configuration inputs supplied by the caller for sandbox planning.
#[derive(Debug, Clone)]
pub struct PlanInputs {
    pub service_root: PathBuf,
    pub config_dir: PathBuf,
    pub home_dir: PathBuf,
    pub documents: Vec<ConfigDocument>,
    pub document_paths: Vec<PathBuf>,
    pub instruction_files: Vec<String>,
}

/// Why a path could not be resolved to an authority identity.
#[derive(Debug, thiserror::Error)]
pub enum PathResolveError {
    #[error("authority path base is unreadable: {0}")]
    Base(std::io::Error),
    #[error("authority path is not UTF-8")]
    NotUtf8,
    #[error("authority path has no filename")]
    NoFilename,
    #[error("authority path has no parent")]
    NoParent,
    #[error("authority path is unreadable: {0}")]
    Unreadable(std::io::Error),
    #[error("authority path exceeds 64 ancestors")]
    TooDeep,
}

/// Resolve absent authority files against their nearest readable ancestor as
/// well: creating an absent launch config must not raise trust unseen.
pub(crate) fn resolve_path(path: &Path) -> Result<String, PathResolveError> {
    let mut current = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(PathResolveError::Base)?
            .join(path)
    };
    let mut tail = Vec::new();
    for _ in 0..64 {
        match std::fs::canonicalize(&current) {
            Ok(mut resolved) => {
                for name in tail.into_iter().rev() {
                    resolved.push(name);
                }
                return resolved
                    .to_str()
                    .map(str::to_owned)
                    .ok_or(PathResolveError::NotUtf8);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let name = current
                    .file_name()
                    .ok_or(PathResolveError::NoFilename)?
                    .to_os_string();
                let parent = current
                    .parent()
                    .ok_or(PathResolveError::NoParent)?
                    .to_path_buf();
                tail.push(name);
                current = parent;
            }
            Err(error) => return Err(PathResolveError::Unreadable(error)),
        }
    }
    Err(PathResolveError::TooDeep)
}

/// Why the sandbox policy could not be planned from configuration.
#[derive(Debug, thiserror::Error)]
pub enum SandboxConfigError {
    #[error("sandbox root {} unavailable: {source}", path.display())]
    Root {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// An authority path that resolution refused.
    #[error("{0}")]
    Resolve(PathResolveError),
    #[error("sandbox policy exceeds {} paths", crate::MAX_POLICY_PATHS)]
    PathBudget,
    #[error(
        "sandbox cannot grant writes reaching protected configuration {}; grant a path that does not contain it",
        .0.display()
    )]
    ProtectedConfigGrant(PathBuf),
    #[error("sandbox cannot make a filesystem root writable")]
    WritableFilesystemRoot,
    #[error("sandbox service root cannot be a filesystem root")]
    ServiceRootIsFilesystemRoot,
    #[error("sandbox image unavailable: {0}")]
    Image(#[source] std::io::Error),
    #[error("sandbox image has no directory")]
    ImageDirectory,
    #[error("sandbox must be an object")]
    NotObject,
    #[error("sandbox.{0} must be a boolean")]
    NotBoolean(&'static str),
    #[error("sandbox.writable_roots must be an array")]
    WritableRootsNotArray,
    #[error("sandbox.writable_roots exceeds 32 paths")]
    WritableRootsBound,
    #[error("sandbox writable roots must be strings")]
    WritableRootNotString,
    #[error("sandbox writable roots must be absolute")]
    WritableRootRelative,
    #[cfg(windows)]
    #[error("sandbox Windows system root is unavailable")]
    SystemRoot,
    #[cfg(windows)]
    #[error("sandbox Windows system drive is unavailable")]
    SystemDrive,
    #[error("sandbox repository discovery exceeds 64 ancestors")]
    RepositoryDepth,
    #[error("sandbox Git metadata unavailable: {0}")]
    GitMetadata(#[source] std::io::Error),
    #[error("sandbox refuses a symlinked .git entry")]
    SymlinkedGit,
    #[error("sandbox .git pointer is malformed")]
    GitPointerMalformed,
    #[error("sandbox .git pointer has no directory")]
    GitPointerEmpty,
    #[error("sandbox Git entry has no parent")]
    GitEntryParent,
    #[error("sandbox Git entry is not a file or directory")]
    GitEntryKind,
    #[error("sandbox Git common directory unavailable: {0}")]
    GitCommon(#[source] std::io::Error),
    #[error("sandbox Git directory unavailable: {0}")]
    GitDirectory(#[source] std::io::Error),
    #[error("sandbox Git pointer must name a directory")]
    GitPointerNotDirectory,
    #[error("sandbox Git pointer unavailable: {0}")]
    GitPointerUnavailable(#[source] std::io::Error),
    #[error(
        "sandbox Git pointer is not a regular file; replace it with one naming the Git directory"
    )]
    GitPointerNotFile,
    #[error("sandbox Git pointer is malformed or too large")]
    GitPointerBound,
}

fn canonical(path: &Path) -> Result<PathBuf, SandboxConfigError> {
    std::fs::canonicalize(path).map_err(|source| SandboxConfigError::Root {
        path: path.to_path_buf(),
        source,
    })
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub(crate) git_metadata_read_only: bool,
    pub(crate) readable: Vec<PathBuf>,
    pub(crate) writable: Vec<PathBuf>,
    pub(crate) protected: Vec<PathBuf>,
    /// Protected Git `commondir` slots. Host Git follows one whenever it
    /// exists, so a missing one is held by a file naming its own directory.
    #[serde(default)]
    pub(crate) git_pointers: Vec<PathBuf>,
    #[serde(default)]
    pub(crate) denied: Vec<PathBuf>,
    /// Denied credential files, each with the bytes that hold it while absent.
    #[serde(default)]
    pub(crate) credential_files: Vec<(PathBuf, Vec<u8>)>,
    pub(crate) network: bool,
    #[cfg(unix)]
    pub(crate) profile_scope: [u8; 16],
    /// When the host temp directory was omitted from `writable` because it is
    /// an ancestor of the workspace, the planner records it here so the helper
    /// (whose environment is cleared) creates a private per-command scratch
    /// directory inside it and sets `TMPDIR`/`TEMP`/`TMP`.
    #[serde(default)]
    pub(crate) private_temp_parent: Option<PathBuf>,
    /// Exact Unix per-UID scratch anchor path (`<temp_parent>/grapt-scratch-<euid>`)
    /// recorded by the planner when `private_temp_parent` is disabled due to a
    /// temp-overlapping write grant, so the helper precreates/verifies ONLY this
    /// exact path and never touches unrelated protected entries by basename.
    #[serde(default)]
    pub(crate) protected_scratch_anchor: Option<PathBuf>,
    /// Configuration slots left out of `protected` because no carveout needs
    /// them; a later write grant reaching one is refused. The helper never
    /// takes grants, so they stay with the planner.
    #[serde(skip)]
    pub(crate) config_fences: Vec<PathBuf>,
}

impl Plan {
    #[cfg(target_os = "linux")]
    pub(crate) fn profile_scope_name(&self) -> String {
        self.profile_scope
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    pub fn git_metadata_read_only(&self) -> bool {
        self.git_metadata_read_only
    }

    pub fn network_enabled(&self) -> bool {
        self.network
    }

    pub fn without_network(mut self) -> Self {
        self.network = false;
        self
    }

    #[cfg(any(target_os = "linux", windows, test))]
    pub(crate) fn private_temp_parent(&self) -> Option<&Path> {
        self.private_temp_parent.as_deref()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn protected_scratch_anchor(&self) -> Option<&Path> {
        self.protected_scratch_anchor.as_deref()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn settle_paths(&self) -> Vec<PathBuf> {
        self.protected.iter().chain(&self.denied).cloned().collect()
    }

    pub fn preflight_json(&self) -> serde_json::Value {
        serde_json::json!({
            "git_metadata_read_only": self.git_metadata_read_only,
            "readable_roots": self.readable,
            "writable_roots": self.writable,
            "protected_paths": self.protected,
            "denied_paths": self.denied,
            "network": self.network,
        })
    }

    pub fn policy(&self) -> crate::Policy {
        crate::Policy {
            readable_roots: self.readable.clone(),
            writable_roots: self.writable.clone(),
            protected_paths: self.protected.clone(),
            denied_paths: self.denied.clone(),
            network: if self.network {
                crate::NetworkAccess::On
            } else {
                crate::NetworkAccess::Off
            },
            file_placeholders: self
                .git_pointers
                .iter()
                .map(|path| crate::FilePlaceholder {
                    path: path.clone(),
                    // `.` names the Git directory itself as its common
                    // directory: how Git reads a directory without one.
                    contents: b".\n".to_vec(),
                })
                .chain(self.credential_files.iter().map(|(path, contents)| {
                    crate::FilePlaceholder {
                        path: path.clone(),
                        contents: contents.clone(),
                    }
                }))
                .collect(),
        }
    }

    /// Policy used when previewing scoped write grants before approval: guards
    /// the Unix per-UID scratch anchor even when `private_temp_parent` is still
    /// active, matching `Plan::filesystem()` so overlapping grants fail before
    /// approval rather than later during `WriteTarget::from_file`.
    pub fn preview_policy(&self) -> crate::Policy {
        let mut policy = self.policy();
        policy.protected_paths = self.protected_paths_with_scratch_anchor();
        policy
    }

    fn protected_paths_with_scratch_anchor(&self) -> Vec<PathBuf> {
        #[cfg(unix)]
        {
            let mut protected = self.protected.clone();
            let temp_parent = self
                .private_temp_parent
                .clone()
                .or_else(|| config::canonical_temp_dir().ok());
            if let Some(parent) = temp_parent {
                let anchor = crate::scratch::unix_scratch_anchor_path(&parent);
                if !protected.iter().any(|existing| existing == &anchor) {
                    protected.push(anchor);
                }
            }
            protected
        }
        #[cfg(not(unix))]
        {
            self.protected.clone()
        }
    }

    pub fn path_count(&self) -> usize {
        self.readable.len()
            + self.writable.len()
            + self.protected.len()
            + self.denied.len()
            + usize::from(self.private_temp_parent.is_some())
    }

    pub fn add_write_target(&mut self, path: &Path) -> Result<(), SandboxConfigError> {
        let canonical_target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let reaches = |grant: &Path| {
            self.config_fences
                .iter()
                .find(|slot| slot.starts_with(grant) || grant.starts_with(slot))
        };
        if let Some(slot) = reaches(path).or_else(|| reaches(&canonical_target)) {
            return Err(SandboxConfigError::ProtectedConfigGrant(slot.clone()));
        }
        if !self.writable.iter().any(|held| held == path) {
            self.writable.push(path.to_path_buf());
        }
        let temp_parent = match self.private_temp_parent.clone() {
            Some(parent) => parent,
            None => config::canonical_temp_dir()?,
        };
        if config::path_overlaps_scratch(path, &temp_parent)
            || config::path_overlaps_scratch(&canonical_target, &temp_parent)
        {
            self.private_temp_parent = None;
            self.protected_scratch_anchor =
                config::protect_unix_scratch_anchor(&mut self.protected, &temp_parent)?;
        }
        config::check_path_budget(self.path_count(), false)
    }

    pub fn read(root: &Path, inputs: &PlanInputs) -> Result<Option<Self>, SandboxConfigError> {
        config::read(root, inputs)
    }

    pub fn filesystem(&self) -> grapt_types::FilesystemAuthority {
        let identities = |paths: &[PathBuf]| -> Vec<grapt_types::PathIdentity> {
            paths
                .iter()
                .map(|path| grapt_types::PathIdentity::canonical(path_text(path)))
                .collect()
        };
        let protected = self.protected_paths_with_scratch_anchor();
        grapt_types::FilesystemAuthority::new(
            identities(&self.readable),
            identities(&self.writable),
            identities(protected.as_slice()),
        )
        .with_read_deny(identities(&self.denied))
    }

    pub fn egress(&self) -> grapt_types::EgressAuthority {
        // Explicit all-protocol/all-host/all-port authority differs from the
        // empty destination set used by network-off. It is never inferred.
        let destinations = if self.network {
            grapt_types::EgressDestination::new("*", "*", 0)
                .into_iter()
                .collect()
        } else {
            Vec::new()
        };
        grapt_types::EgressAuthority::new(destinations)
    }

    /// This is the intended authority, never a claim that a process ran.
    pub fn intended(&self) -> RealizedEnforcement {
        RealizedEnforcement::PlatformSandbox {
            backend: crate::receipt::backend().into(),
        }
    }
}

#[cfg(test)]
mod git_metadata_tests;
#[cfg(test)]
mod tests;
