use std::path::{Component, Path, PathBuf};

use grapt_types::{
    CapabilityId, EffectClass, EgressAuthority, FilesystemAuthority, PathIdentity, ProgramIdentity,
    RealizedEnforcement, ResolvedCapability,
};

use grapt_extensions::legacy_names::{is_project_directory, PROJECT_DIRECTORIES};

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

/// Bind permission to every planned filesystem effect, including directories.
pub(super) fn planned_write_capability<'a>(
    root: &Path,
    paths: impl Iterator<Item = &'a PathBuf>,
) -> CapabilityId {
    let writable = paths
        .map(|path| PathIdentity::canonical(path_text(path)))
        .collect();
    CapabilityId::derive(&ResolvedCapability::new(
        EffectClass::FilesystemWrite,
        None,
        FilesystemAuthority::new(Vec::new(), writable, protected_paths(root)),
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    ))
}

pub(super) fn invoke_capability(root: &Path) -> CapabilityId {
    invoke_program_capability(root, None)
}

pub(super) fn invoke_program_capability(
    root: &Path,
    program: Option<ProgramIdentity>,
) -> CapabilityId {
    CapabilityId::derive(&ResolvedCapability::new(
        EffectClass::ToolInvoke,
        program,
        FilesystemAuthority::new(Vec::new(), Vec::new(), protected_paths(root)),
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    ))
}

pub(crate) fn bare_invoke_capability() -> CapabilityId {
    CapabilityId::derive(&ResolvedCapability::new(
        EffectClass::ToolInvoke,
        None,
        FilesystemAuthority::default(),
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    ))
}

pub(super) fn sandbox_process_capability(
    root: &Path,
    program: ProgramIdentity,
    environment: &super::shell_environment::Environment,
) -> CapabilityId {
    let root_text = path_text(root);
    CapabilityId::derive(&ResolvedCapability::new(
        EffectClass::ProcessSpawn,
        Some(program),
        environment
            .sandbox()
            .map(super::sandbox::Plan::filesystem)
            .unwrap_or_else(|| {
                FilesystemAuthority::new(
                    vec![PathIdentity::canonical(root_text.clone())],
                    vec![PathIdentity::canonical(root_text)],
                    protected_paths(root),
                )
            }),
        environment
            .sandbox()
            .map(super::sandbox::Plan::egress)
            .unwrap_or_default(),
        environment.intended(),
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
    crate::instructions::INSTRUCTION_FILES[0],
    crate::instructions::INSTRUCTION_FILES[1],
    crate::instructions::INSTRUCTION_FILES[2],
];

pub(super) fn protected_paths(root: &Path) -> Vec<PathIdentity> {
    PROTECTED
        .into_iter()
        .map(|path| PathIdentity::canonical(path_text(&root.join(path))))
        .collect()
}

pub(crate) fn profile_path(relative: &Path) -> bool {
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
            crate::instructions::INSTRUCTION_FILES
                .iter()
                .any(|protected| name.eq_ignore_ascii_case(protected))
        })
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ResolveError {
    #[error("{0}")]
    InvalidSpelling(#[from] SpellingError),
    #[error("tool path escapes the project root")]
    Traversal,
    #[error("tool path '{}' could not be resolved: {source}", .path.display())]
    Canonicalize {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("tool path resolves outside the project root")]
    OutsideWorkspace,
    #[cfg(windows)]
    #[error("{0}")]
    RootIdentity(#[source] grapt_extensions::authority_path::RelativePathError),
    #[error("tool path names protected control metadata")]
    ProtectedMetadata,
}

/// True when `target` lies outside the session's workspace `root`.
pub(super) fn is_outside_workspace(root: &Path, target: &Path) -> bool {
    matches!(
        grapt_extensions::authority_path::relative_checked(root, target),
        Err(grapt_extensions::authority_path::RelativePathError::Outside)
    )
}

/// True when a workspace-relative or external path targets protected control
/// metadata (`.git`, `.grapt`, `.secode`, `.stateengine`, `.codex`, or
/// instruction files like `AGENTS.md` / `CLAUDE.md`).
pub(super) fn is_protected_write(target: &Path) -> bool {
    instruction_path(target)
        || target.components().any(|component| {
            matches!(component, Component::Normal(name) if name.to_str().is_some_and(|name|
                PROTECTED.iter().any(|protected| grapt_types::path::same_spelling(name, protected))
            ))
        })
}

/// Resolve an existing path, permitting explicit absolute paths outside `root`
/// while preserving symlink-escape refusal for relative paths and protecting
/// Grapt profile/credential directories and write control metadata.
pub(super) fn resolve_existing_allowing_external(
    root: &Path,
    requested: &str,
    writable: bool,
) -> Result<PathBuf, ResolveError> {
    match resolve_existing_typed(root, requested, writable) {
        Ok(path) => Ok(path),
        Err(ResolveError::OutsideWorkspace) => {
            let path = Path::new(requested);
            if !path.is_absolute() {
                return Err(ResolveError::OutsideWorkspace);
            }
            validate_spelling(path)?;
            if path
                .components()
                .any(|component| matches!(component, Component::ParentDir))
            {
                return Err(ResolveError::Traversal);
            }
            let meta =
                std::fs::symlink_metadata(path).map_err(|source| ResolveError::Canonicalize {
                    path: path.into(),
                    source,
                })?;
            if grapt_tools::local::is_link(&meta) {
                return Err(ResolveError::OutsideWorkspace);
            }
            let target =
                std::fs::canonicalize(path).map_err(|source| ResolveError::Canonicalize {
                    path: path.into(),
                    source,
                })?;
            if profile_path(&target) {
                return Err(ResolveError::ProtectedMetadata);
            }
            if writable && is_protected_write(&target) {
                return Err(ResolveError::ProtectedMetadata);
            }
            Ok(target)
        }
        Err(other) => Err(other),
    }
}

pub(crate) fn resolve_existing_typed(
    root: &Path,
    requested: &str,
    writable: bool,
) -> Result<PathBuf, ResolveError> {
    let requested = Path::new(requested);
    validate_spelling(requested)?;
    if requested
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(ResolveError::Traversal);
    }
    let target = std::fs::canonicalize(root.join(requested)).map_err(|source| {
        ResolveError::Canonicalize {
            path: requested.into(),
            source,
        }
    })?;
    use grapt_extensions::authority_path::{relative_checked, RelativePathError};
    let relative = relative_checked(root, &target).map_err(|error| match error {
        RelativePathError::Outside => ResolveError::OutsideWorkspace,
        #[cfg(windows)]
        error @ (RelativePathError::WorkspaceIdentity(_)
        | RelativePathError::TargetIdentity(_)
        | RelativePathError::AliasWithoutSuffix(_)) => ResolveError::RootIdentity(error),
    })?;
    // A profile contains credentials as well as executable configuration.
    // Unlike instruction files, it is not a model-readable surface. Check
    // every component so nested profiles and canonical aliases agree.
    if profile_path(relative) {
        return Err(ResolveError::ProtectedMetadata);
    }
    if writable {
        let protected = relative.components().next().is_some_and(|component| {
            matches!(component, Component::Normal(name) if name.to_str().is_some_and(|name|
                PROTECTED.iter().any(|protected| grapt_types::path::same_spelling(name, protected))
            ))
        });
        if protected || instruction_path(relative) {
            return Err(ResolveError::ProtectedMetadata);
        }
    }
    Ok(root.join(relative))
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SpellingError {
    #[cfg(windows)]
    #[error("tool path is not UTF-8")]
    NotUtf8,
    #[cfg(windows)]
    #[error("tool path contains an ambiguous Windows filename or namespace")]
    AmbiguousWindowsName,
}

/// Keep file effects out of alternate streams and ambiguous Win32 namespaces.
pub(crate) fn validate_spelling(path: &Path) -> Result<(), SpellingError> {
    #[cfg(windows)]
    for component in path.components() {
        use std::path::Prefix;
        let invalid = match component {
            Component::Normal(name) => {
                let name = name.to_str().ok_or(SpellingError::NotUtf8)?;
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
            return Err(SpellingError::AmbiguousWindowsName);
        }
    }
    #[cfg(not(windows))]
    let _ = path;
    Ok(())
}

/// A path as text, lossily, for receipts and diagnostics.
pub(crate) fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}
