//! The bounded digest of one regular package input, read under a stamp that
//! refuses the input if it changed while it was hashed.

use crate::installation::{error::PackageError, InstallationError};
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use sha2::{Digest, Sha256};

use super::{io, progress, snapshot::Stamp};

pub(super) fn fingerprint(
    path: &Path,
    cap: u64,
) -> Result<(String, u64, bool, Stamp), InstallationError> {
    fingerprint_reporting(path, cap, None)
}

pub(super) fn fingerprint_reporting(
    path: &Path,
    cap: u64,
    reporter: Option<&progress::Reporter>,
) -> Result<(String, u64, bool, Stamp), InstallationError> {
    #[cfg(target_os = "linux")]
    let stamp = Stamp::capture(io::regular(path)?)?;
    #[cfg(windows)]
    let file = io::snapshot_regular(path)?;
    #[cfg(windows)]
    let stamp = Stamp::capture(path, &file)?;
    #[cfg(target_os = "linux")]
    let executable = stamp
        .file
        .metadata()
        .map_err(PackageError::io("package mode cannot be read"))?
        .permissions()
        .mode()
        & 0o100
        != 0;
    #[cfg(windows)]
    let executable = path.extension().is_some_and(|extension| extension == "exe");
    #[cfg(target_os = "linux")]
    let mut reader = (&stamp.file).take(cap + 1);
    #[cfg(windows)]
    let mut reader = (&file).take(cap + 1);
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut counted = 0u64;
    loop {
        let bytes = reader
            .read(&mut buffer)
            .map_err(PackageError::io("package input cannot be read"))?;
        if bytes == 0 {
            break;
        }
        counted += bytes as u64;
        if counted > cap {
            return Err(PackageError::Package("input exceeds its byte bound").into());
        }
        hasher.update(&buffer[..bytes]);
        if let Some(reporter) = reporter {
            reporter.bytes(counted);
        }
    }
    stamp.recheck(path)?;
    Ok((
        format!("{:x}", hasher.finalize()),
        counted,
        executable,
        stamp,
    ))
}
