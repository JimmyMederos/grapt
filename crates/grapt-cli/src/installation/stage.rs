//! Bounded copy into a private partial and verification before activation.

use crate::installation::{error::ActivationError, InstallationError};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

#[cfg(unix)]
use grapt_service::installation::PrefixError;
use grapt_service::installation::PrefixGuard;
use sha2::{Digest, Sha256};

use super::{
    io,
    package::{Input, Package},
    progress,
};

pub(super) fn directory(path: &Path) -> Result<(), InstallationError> {
    io::directory(
        path.parent()
            .ok_or(ActivationError::Staging("directory has no parent"))?,
    )?;
    #[cfg(unix)]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(not(unix))]
    let builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    match builder.create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => io::directory(path)?,
        Err(error) => {
            return Err(ActivationError::Io {
                op: "staging directory cannot be created",
                source: error,
            }
            .into())
        }
    }
    Ok(())
}

// Only this fixed, inactive partial may be removed. No symlink is followed;
// abnormal or excessive leftovers refuse instead of widening deletion scope.
fn remove_partial(
    path: &Path,
    depth: usize,
    remaining: &mut usize,
) -> Result<(), InstallationError> {
    if depth > super::bounds::TREE_DEPTH {
        return Err(ActivationError::Installation("partial exceeds its directory bound").into());
    }
    io::directory(path)?;
    for entry in std::fs::read_dir(path).map_err(ActivationError::io("partial cannot be read"))? {
        let entry = entry.map_err(ActivationError::io("partial entry cannot be read"))?;
        *remaining = remaining
            .checked_sub(1)
            .ok_or(ActivationError::PartialExceedsEntryBound)?;
        let kind = entry
            .file_type()
            .map_err(ActivationError::io("partial type cannot be read"))?;
        if kind.is_dir() {
            remove_partial(&entry.path(), depth + 1, remaining)?;
        } else if kind.is_file() || kind.is_symlink() {
            std::fs::remove_file(entry.path())
                .map_err(ActivationError::io("partial cannot be removed"))?;
        } else {
            return Err(
                ActivationError::Installation("partial contains a nonregular input").into(),
            );
        }
    }
    std::fs::remove_dir(path).map_err(|error| {
        InstallationError::Activation(ActivationError::Io {
            op: "partial directory cannot be removed",
            source: error,
        })
    })
}

pub(super) fn copy(
    source: &Path,
    destination: &Path,
    input: &Input,
) -> Result<(), InstallationError> {
    copy_file(source, destination, input, CopyMode::Launcher)
}

enum CopyMode<'a> {
    Package(&'a progress::Reporter),
    Launcher,
    Alias,
}

// Linux can reflink a file range on supporting filesystems. A whole-file
// FICLONE could copy more than the signed length if the input grew. Explicit
// offsets leave both handles at zero for verification or the buffered fallback.
#[cfg(target_os = "linux")]
fn copy_alias_range(
    source: &std::fs::File,
    destination: &std::fs::File,
    bytes: u64,
) -> Result<bool, InstallationError> {
    let Ok(length) = usize::try_from(bytes) else {
        return Ok(false);
    };
    let mut start = 0;
    let mut offset = 0;
    let copied = rustix::fs::copy_file_range(
        source,
        Some(&mut start),
        destination,
        Some(&mut offset),
        length,
    );
    if copied == Ok(length) && source.metadata().is_ok_and(|m| m.len() == bytes) {
        return Ok(true);
    }
    // A short transfer may have populated a prefix. Start the original
    // bounded copy with an empty file even on filesystems without offload.
    destination
        .set_len(0)
        .map_err(ActivationError::io("staging write failed"))?;
    Ok(false)
}

fn copy_file(
    source: &Path,
    destination: &Path,
    input: &Input,
    mode: CopyMode<'_>,
) -> Result<(), InstallationError> {
    let source = io::regular(source)?;
    io::directory(
        destination
            .parent()
            .ok_or(ActivationError::Staging("file has no parent"))?,
    )?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    #[cfg(target_os = "linux")]
    options.read(matches!(mode, CopyMode::Alias));
    let destination = options
        .open(destination)
        .map_err(ActivationError::io("staging file cannot be created"))?;
    #[cfg(target_os = "linux")]
    let copied =
        matches!(mode, CopyMode::Alias) && copy_alias_range(&source, &destination, input.bytes)?;
    #[cfg(windows)]
    let copied = false;
    // Hash the staged bytes on an offload, before chmod, sync and publication.
    let reader = if copied { &destination } else { &source };
    let mut reader = reader.take(input.bytes + 1);
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut length = 0;
    loop {
        let count = reader
            .read(&mut buffer)
            .map_err(ActivationError::io("package copy failed"))?;
        if count == 0 {
            break;
        }
        length += count as u64;
        if length > input.bytes {
            return Err(ActivationError::PackageInputGrewDuringCopying.into());
        }
        hasher.update(&buffer[..count]);
        if !copied {
            (&destination)
                .write_all(&buffer[..count])
                .map_err(ActivationError::io("staging write failed"))?;
        }
        if let CopyMode::Package(reporter) = mode {
            reporter.bytes(length);
        }
    }
    if length != input.bytes || format!("{:x}", hasher.finalize()) != input.sha256 {
        return Err(ActivationError::VerifiedPackageInputChangedDuringCopy.into());
    }
    #[cfg(unix)]
    destination
        .set_permissions(std::fs::Permissions::from_mode(if input.executable {
            0o700
        } else {
            0o600
        }))
        .map_err(ActivationError::io("staging mode cannot be set"))?;
    destination.sync_all().map_err(|error| {
        InstallationError::Activation(ActivationError::Io {
            op: "staging file cannot be synced",
            source: error,
        })
    })
}

// Mutation commands hold this before preparation and keep it through activation.
// Starts/products never wait on it; activation uses the separate prefix lock.
pub(super) fn writer(prefix: &Path) -> Result<PrefixGuard, InstallationError> {
    io::directory(prefix)?;
    #[cfg(unix)]
    if std::fs::symlink_metadata(prefix)
        .map_err(InstallationError::PrefixUnreadable)?
        .permissions()
        .mode()
        & 0o022
        != 0
    {
        return Err(InstallationError::Prefix(PrefixError::Writable));
    }
    let staging = prefix.join(".staging");
    directory(&staging)?;
    PrefixGuard::exclusive(&staging).map_err(InstallationError::Prefix)
}

#[cfg(test)]
pub(super) fn install(prefix: &Path, package: &Package) -> Result<Package, InstallationError> {
    install_reporting(prefix, package, false)
}

pub(super) fn install_reporting(
    prefix: &Path,
    package: &Package,
    report: bool,
) -> Result<Package, InstallationError> {
    let versions = prefix.join("versions");
    directory(&versions)?;
    let destination = versions.join(&package.commit);
    match std::fs::symlink_metadata(&destination) {
        Ok(_) => {
            io::directory(&destination)?;
            let existing = verify_staged(&destination.join("bin"), report, package)?;
            if existing.manifest != package.manifest {
                return Err(ActivationError::InstalledIdentityDifferentManifest.into());
            }
            return Ok(existing);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(ActivationError::Io {
                op: "installed version is unreadable",
                source: error,
            }
            .into())
        }
    }
    package.recheck(&package.root)?;
    let partial = versions.join(".partial");
    match std::fs::symlink_metadata(&partial) {
        Ok(_) => {
            let mut remaining = super::bounds::TREE_ENTRIES;
            remove_partial(&partial, 0, &mut remaining)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(ActivationError::Io {
                op: "installation partial is unreadable",
                source: error,
            }
            .into())
        }
    }
    directory(&partial)?;
    let bin = partial.join("bin");
    directory(&bin)?;
    progress::during(report, "Copying package files", |reporter| {
        for (index, input) in package.inputs.iter().enumerate() {
            reporter.file(
                index + 1,
                package.inputs.len() + 1,
                &input.relative,
                input.bytes,
            );
            if let Some(parent) = input.relative.parent() {
                let mut path = bin.clone();
                for component in parent.components() {
                    path.push(component);
                    directory(&path)?;
                }
            }
            copy_file(
                &package.root.join(&input.relative),
                &bin.join(&input.relative),
                input,
                CopyMode::Package(reporter),
            )?;
        }
        reporter.file(
            package.inputs.len() + 1,
            package.inputs.len() + 1,
            Path::new("release-manifest.json"),
            package.manifest.len() as u64,
        );
        io::write_new(&bin.join("release-manifest.json"), &package.manifest)?;
        reporter.bytes(package.manifest.len() as u64);
        Ok(())
    })?;
    #[cfg(target_os = "linux")]
    let mut installed = verify_staged(&bin, report, package)?;
    // Sync every created directory before publishing its version name.
    progress::during(report, "Syncing installed files", |_| {
        let mut remaining = super::bounds::TREE_ENTRIES;
        sync_tree(&partial, 0, &mut remaining)
    })?;
    io::directory(&versions)?;
    io::directory(&partial)?;
    std::fs::rename(&partial, &destination)
        .map_err(ActivationError::io("verified version cannot be published"))?;
    io::sync_directory(&versions)?;
    // Windows refuses ancestor moves with any retained descendant handle,
    // including metadata-only handles. Keep the package inactive and verify
    // at its final name before activation ever acquires prefix EX.
    #[cfg(windows)]
    let mut installed = verify_staged(&destination.join("bin"), report, package)?;
    installed.root = destination.join("bin");
    installed.recheck(&installed.root)?;
    Ok(installed)
}

fn sync_tree(path: &Path, depth: usize, remaining: &mut usize) -> Result<(), InstallationError> {
    if depth > super::bounds::TREE_DEPTH {
        return Err(ActivationError::Staging("directory nesting exceeds its bound").into());
    }
    io::directory(path)?;
    for entry in std::fs::read_dir(path).map_err(ActivationError::io("staging cannot be read"))? {
        let entry = entry.map_err(ActivationError::io("staging entry cannot be read"))?;
        *remaining = remaining
            .checked_sub(1)
            .ok_or(ActivationError::Staging("exceeds its entry bound"))?;
        if entry
            .file_type()
            .map_err(ActivationError::io("staging type unreadable"))?
            .is_dir()
        {
            sync_tree(&entry.path(), depth + 1, remaining)?;
        }
    }
    io::sync_directory(path)
}

/// Copy each declared compatibility alias from its verified target into the
/// version's own `bin`, under the writer lock and before activation. Both
/// platforms use a byte copy re-hashed against the target's signed digest;
/// an existing alias is accepted only when it hashes the same.
pub(super) fn materialize(verified: &Package) -> Result<(), InstallationError> {
    for (alias, target) in verified.compat_aliases() {
        let input = verified
            .inputs
            .iter()
            .find(|input| input.relative == Path::new(target))
            .ok_or(ActivationError::MissingVerifiedAliasTarget)?;
        let path = verified.root.join(alias);
        match std::fs::symlink_metadata(&path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let temporary = verified.root.join(format!("{alias}.new"));
                match std::fs::symlink_metadata(&temporary) {
                    Ok(_) => {
                        drop(io::regular(&temporary)?);
                        std::fs::remove_file(&temporary).map_err(ActivationError::io(
                            "compatibility alias partial cannot be removed",
                        ))?;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(ActivationError::Io {
                            op: "compatibility alias partial is unreadable",
                            source: error,
                        }
                        .into())
                    }
                }
                copy_file(
                    &verified.root.join(target),
                    &temporary,
                    input,
                    CopyMode::Alias,
                )?;
                std::fs::rename(&temporary, &path).map_err(ActivationError::io(
                    "compatibility alias cannot be published",
                ))?;
                io::sync_directory(&verified.root)?;
            }
            Err(error) => {
                return Err(ActivationError::Io {
                    op: "compatibility alias is unreadable",
                    source: error,
                }
                .into())
            }
        }
        let (sha, bytes, executable, stamp) = super::fingerprint::fingerprint(&path, input.bytes)?;
        drop(stamp);
        if !sha.eq_ignore_ascii_case(&input.sha256) || bytes != input.bytes || !executable {
            return Err(ActivationError::CompatibilityAliasDiffersSignedTarget(
                super::display_path(&path),
            )
            .into());
        }
    }
    Ok(())
}

fn verify_staged(
    root: &Path,
    report: bool,
    package: &Package,
) -> Result<Package, InstallationError> {
    Package::verify_reporting_with_policy(
        root,
        report,
        "Verifying installed files",
        &package.policy,
    )
}
