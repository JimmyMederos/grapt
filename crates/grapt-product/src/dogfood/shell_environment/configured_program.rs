//! Resolve installed command images without granting workspace PATH authority.
use super::Environment;
use super::EnvironmentError;
use std::path::{Path, PathBuf};

pub(in crate::dogfood) fn resolve(
    program: &str,
    root: &Path,
    environment: &Environment,
    label: &str,
) -> Result<PathBuf, EnvironmentError> {
    let program = Path::new(program);
    if program.is_absolute() {
        return Ok(program.to_path_buf());
    }
    if program.components().count() != 1 {
        return Err(EnvironmentError::InvalidExecutableName(label.to_owned()));
    }
    let path = environment
        .iter()
        .find(|(name, _)| {
            name.to_str()
                .is_some_and(|s| s == "PATH" || cfg!(windows) && s.eq_ignore_ascii_case("PATH"))
        })
        .map(|(_, value)| value)
        .ok_or_else(|| EnvironmentError::MissingPath(label.to_owned()))?;
    resolve_installed(program, root, path, label)
}

pub(in crate::dogfood) fn resolve_installed(
    program: &Path,
    root: &Path,
    path: &std::ffi::OsStr,
    label: &str,
) -> Result<PathBuf, EnvironmentError> {
    if program.is_absolute() || program.components().count() != 1 {
        return Err(EnvironmentError::InvalidExecutableName(label.to_owned()));
    }
    for (index, directory) in std::env::split_paths(path).enumerate() {
        if index >= 1024 {
            return Err(EnvironmentError::PathBudget(label.to_owned()));
        }
        if !directory.is_absolute() || workspace_owned(root, &directory)? {
            continue;
        }
        // Resolve the directory, not the invoked basename: external shims may
        // dispatch on argv[0], but a workspace PATH alias is not launch authority.
        let directory = match std::fs::canonicalize(directory) {
            Ok(directory) => directory,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(source) => {
                return Err(EnvironmentError::UnreadablePathDirectory {
                    label: label.to_owned(),
                    source,
                })
            }
        };
        if workspace_owned(root, &directory)? {
            continue;
        }
        let candidate = directory.join(program);
        #[cfg(windows)]
        let candidates = if candidate.extension().is_none() {
            vec![
                candidate.with_extension("exe"),
                candidate.with_extension("cmd"),
                candidate.with_extension("bat"),
            ]
        } else {
            vec![candidate]
        };
        #[cfg(not(windows))]
        let candidates = [candidate];
        for candidate in candidates {
            let resolved = match std::fs::canonicalize(&candidate) {
                Ok(candidate) => candidate,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(source) => {
                    return Err(EnvironmentError::UnreadablePathCandidate {
                        label: label.to_owned(),
                        source,
                    })
                }
            };
            // A repository can supply a PATH entry but cannot become executable authority.
            if workspace_owned(root, &resolved)? || !resolved.is_file() {
                continue;
            }
            #[cfg(not(unix))]
            if !resolved
                .file_stem()
                .and_then(|name| name.to_str())
                .zip(program.file_stem().and_then(|name| name.to_str()))
                .is_some_and(|(image, invoked)| image.eq_ignore_ascii_case(invoked))
            {
                return Err(EnvironmentError::PathAliasDispatchMismatch(
                    label.to_owned(),
                ));
            }
            // Spawn the validated image; Unix dispatch names are carried separately.
            return Ok(resolved);
        }
    }
    Err(EnvironmentError::NoExternalExecutable(label.to_owned()))
}

/// The validated entry image may itself use /usr/bin/env or launch a helper.
/// Give those lookups the same external-only, canonical-directory PATH.
pub(super) fn search_path(
    root: &Path,
    path: &std::ffi::OsStr,
) -> Result<std::ffi::OsString, EnvironmentError> {
    let mut directories = Vec::new();
    for (index, directory) in std::env::split_paths(path).enumerate() {
        if index >= 1024 {
            return Err(EnvironmentError::ConfiguredPathBudget);
        }
        if !directory.is_absolute() || workspace_owned(root, &directory)? {
            continue;
        }
        let directory = match std::fs::canonicalize(directory) {
            Ok(directory) => directory,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(source) => return Err(EnvironmentError::UnreadableConfiguredPathDirectory(source)),
        };
        if !workspace_owned(root, &directory)? {
            directories.push(directory);
        }
    }
    if directories.is_empty() {
        return Err(EnvironmentError::NoExternalPathDirectories);
    }
    std::env::join_paths(directories).map_err(EnvironmentError::UnencodableConfiguredPath)
}

// Reuse native directory-identity checks so Windows aliases cannot change authority.
fn workspace_owned(root: &Path, path: &Path) -> Result<bool, EnvironmentError> {
    use crate::dogfood::authority_path::{relative_checked, RelativePathError};
    match relative_checked(root, path) {
        Ok(_) => Ok(true),
        Err(RelativePathError::Outside) => Ok(false),
        #[cfg(windows)]
        Err(
            error @ (RelativePathError::WorkspaceIdentity(_)
            | RelativePathError::TargetIdentity(_)
            | RelativePathError::AliasWithoutSuffix(_)),
        ) => Err(error.into()),
    }
}
