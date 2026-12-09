use std::path::{Component, Path, PathBuf};

use grapt_types::{
    CapabilityId, EffectClass, EgressAuthority, FilesystemAuthority, PathIdentity,
    RealizedEnforcement, ResolvedCapability,
};

use super::path_text;
use crate::dogfood::{
    authority_path::{relative_checked, RelativePathError},
    legacy_names::{is_project_directory, PROJECT_DIRECTORIES},
};

pub(super) fn filesystem_capability(
    class: EffectClass,
    resource: &str,
    write: bool,
) -> CapabilityId {
    let path = PathIdentity::canonical(resource);
    let filesystem = if write {
        FilesystemAuthority::new(Vec::new(), vec![path], Vec::new())
    } else {
        FilesystemAuthority::new(vec![path], Vec::new(), Vec::new())
    };
    CapabilityId::derive(&ResolvedCapability::new(
        class,
        None,
        filesystem,
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    ))
}

/// Workspace entries an agent may not write. Both project directory names
/// are listed whichever one the repository uses.
const PROTECTED: [&str; 8] = [
    ".git",
    PROJECT_DIRECTORIES[0],
    PROJECT_DIRECTORIES[1],
    ".stateengine",
    ".codex",
    crate::dogfood::instructions::INSTRUCTION_FILES[0],
    crate::dogfood::instructions::INSTRUCTION_FILES[1],
    crate::dogfood::instructions::INSTRUCTION_FILES[2],
];

pub(super) fn protected_paths(root: &Path) -> Vec<PathIdentity> {
    PROTECTED
        .into_iter()
        .map(|path| PathIdentity::canonical(path_text(&root.join(path))))
        .collect()
}

pub(super) fn profile_path(relative: &Path) -> bool {
    relative.components().any(|component| {
        matches!(component, Component::Normal(name) if name.to_str().is_some_and(is_project_directory))
    })
}

/// Instruction files are loaded from nested subdirectories as well as the
/// workspace root, so native write and patch tools must protect them at any
/// depth and across case-insensitive filesystems (APFS/NTFS).
pub(super) fn instruction_path(relative: &Path) -> bool {
    relative
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            crate::dogfood::instructions::INSTRUCTION_FILES
                .iter()
                .any(|protected| name.eq_ignore_ascii_case(protected))
        })
}

pub(super) fn resolve_existing(
    root: &Path,
    requested: &str,
    writable: bool,
) -> Result<PathBuf, PathError> {
    let requested = Path::new(requested);
    validate_spelling(requested)?;
    if requested
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(PathError::ParentTraversal);
    }
    let target =
        std::fs::canonicalize(root.join(requested)).map_err(|source| PathError::Resolve {
            requested: requested.to_owned(),
            source,
        })?;
    let relative = relative_checked(root, &target)?;
    // A profile contains credentials as well as executable configuration.
    // Unlike instruction files, it is not a model-readable surface. Check
    // every component so nested profiles and canonical aliases agree.
    if profile_path(relative) {
        return Err(PathError::ProtectedMetadata);
    }
    if writable {
        let protected = relative.components().next().is_some_and(|component| {
            matches!(component, Component::Normal(name) if name.to_str().is_some_and(|name|
                PROTECTED.iter().any(|protected| grapt_types::path::same_spelling(name, protected))
            ))
        });
        if protected || instruction_path(relative) {
            return Err(PathError::ProtectedMetadata);
        }
    }
    Ok(root.join(relative))
}

/// Keep file effects out of alternate streams and ambiguous Win32 namespaces.
pub(super) fn validate_spelling(path: &Path) -> Result<(), PathError> {
    #[cfg(windows)]
    for component in path.components() {
        use std::path::Prefix;
        let invalid = match component {
            Component::Normal(name) => {
                let name = name.to_str().ok_or(PathError::NotUtf8)?;
                name.contains(':') || name.ends_with(['.', ' '])
            }
            Component::Prefix(prefix) => !matches!(
                prefix.kind(),
                Prefix::Disk(_)
                    | Prefix::VerbatimDisk(_)
                    | Prefix::UNC(_, _)
                    | Prefix::VerbatimUNC(_, _)
            ),
            _ => false,
        };
        if invalid {
            return Err(PathError::AmbiguousWindowsPath);
        }
    }
    #[cfg(not(windows))]
    let _ = path;
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum PathError {
    #[error("tool path escapes the project root")]
    ParentTraversal,
    #[error("tool path '{}' could not be resolved: {source}", requested.display())]
    Resolve {
        requested: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{}", relative_detail(.0))]
    Relative(#[from] RelativePathError),
    #[error("tool path names protected control metadata")]
    ProtectedMetadata,
    #[cfg(windows)]
    #[error("tool path is not UTF-8")]
    NotUtf8,
    #[cfg(windows)]
    #[error("tool path contains an ambiguous Windows filename or namespace")]
    AmbiguousWindowsPath,
}

fn relative_detail(error: &RelativePathError) -> &dyn std::fmt::Display {
    match error {
        RelativePathError::Outside => &"tool path resolves outside the project root",
        #[cfg(windows)]
        RelativePathError::WorkspaceIdentity(_)
        | RelativePathError::TargetIdentity(_)
        | RelativePathError::AliasWithoutSuffix(_) => error,
    }
}
