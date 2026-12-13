//! Filesystem resolution for authority identities, including absent targets.
use std::path::Path;

/// A filesystem alias cannot stand in for a literal authority path.
pub(crate) fn linked(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

/// Resolve absent authority files against their nearest readable ancestor as
/// well: creating an absent launch config must not raise trust unseen.
pub(crate) fn resolve(path: &Path) -> Result<String, AuthorityPathError> {
    let mut current = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(AuthorityPathError::Base)?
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
                    .ok_or(AuthorityPathError::NotUtf8);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let name = current
                    .file_name()
                    .ok_or(AuthorityPathError::NoFilename)?
                    .to_os_string();
                let parent = current
                    .parent()
                    .ok_or(AuthorityPathError::NoParent)?
                    .to_path_buf();
                tail.push(name);
                current = parent;
            }
            Err(error) => return Err(AuthorityPathError::Unreadable(error)),
        }
    }
    Err(AuthorityPathError::TooDeep)
}

/// Why an authority path has no resolved identity.
#[derive(Debug, thiserror::Error)]
pub(crate) enum AuthorityPathError {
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

#[derive(Debug, thiserror::Error)]
pub(crate) enum RelativePathError {
    #[error("configured command path is outside the workspace")]
    Outside,
    #[cfg(windows)]
    #[error("workspace identity is unreadable: {0}")]
    WorkspaceIdentity(#[source] std::io::Error),
    #[cfg(windows)]
    #[error("target identity is unreadable: {0}")]
    TargetIdentity(#[source] std::io::Error),
    #[cfg(windows)]
    #[error("workspace alias has no relative suffix")]
    AliasWithoutSuffix(#[source] std::path::StripPrefixError),
}

/// Name a target below the workspace in its own spelling. Windows aliases
/// may use different drive or share prefixes, so compare directory identities.
pub(crate) fn relative_checked<'a>(
    root: &Path,
    target: &'a Path,
) -> Result<&'a Path, RelativePathError> {
    #[cfg(windows)]
    {
        let identity =
            same_file::Handle::from_path(root).map_err(RelativePathError::WorkspaceIdentity)?;
        // Extended Windows paths can contain far more than 64 components.
        // Bound identity probing by the platform path-length ceiling instead
        // of the separate scoped-instruction discovery limit.
        for ancestor in target.ancestors().take(32_768) {
            match same_file::Handle::from_path(ancestor) {
                Ok(candidate) if candidate == identity => {
                    return target
                        .strip_prefix(ancestor)
                        .map_err(RelativePathError::AliasWithoutSuffix);
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(RelativePathError::TargetIdentity(error)),
            }
        }
        Err(RelativePathError::Outside)
    }
    #[cfg(not(windows))]
    target
        .strip_prefix(root)
        .map_err(|_| RelativePathError::Outside)
}

/// The native regression measures a real short basename, without changing volume policy.
#[cfg(all(windows, test))]
pub(crate) fn short_alias(target: &Path) -> Result<Option<std::path::PathBuf>, String> {
    let text = target.to_str().ok_or("short-name target is not UTF-8")?;
    let ordinary = text.strip_prefix(r"\\?\").unwrap_or(text);
    let command = format!("for %I in (\"{ordinary}\") do @echo %~sI");
    use std::os::windows::process::CommandExt;
    let output = std::process::Command::new(
        std::env::var_os("ComSpec").ok_or("native cmd location unavailable")?,
    )
    .args(["/D", "/C"])
    .raw_arg(&command)
    .output()
    .map_err(|e| e.to_string())?;
    if !output.status.success() || output.stdout.len() > 8192 {
        return Err("native full-file short-name lookup did not complete".into());
    }
    let short = String::from_utf8(output.stdout).map_err(|e| e.to_string())?;
    let short = std::path::PathBuf::from(short.trim());
    let name = |path: &Path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
            .ok_or("native short name has no filename")
    };
    if name(&short)?.eq_ignore_ascii_case(&name(target)?) {
        eprintln!("SEC-WIN-PREFIX short-file: not measured; file has no alternate short basename");
        return Ok(None);
    }
    assert_eq!(
        same_file::Handle::from_path(&short).map_err(|e| e.to_string())?,
        same_file::Handle::from_path(target).map_err(|e| e.to_string())?,
        "short alias changed object"
    );
    Ok(Some(short))
}
