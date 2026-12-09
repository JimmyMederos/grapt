// SPDX-License-Identifier: MIT OR Apache-2.0
//! The host's private state directory, opened once and read relative to that
//! handle: a file replaced by a link, a FIFO or another user's file is
//! refused on the opened descriptor itself, never followed or waited on.
//!
//! On Windows the directory and each file must be the current user's, under
//! a protected access list granting no one else but the local system
//! account; a file must have a single link. Other platforms refuse.
use crate::peer::Principal;
use crate::StateDirError;
use std::path::Path;
use zeroize::Zeroizing;

#[cfg(unix)]
const PRIVATE_DIRECTORY: rustix::fs::RawMode = 0o700;
#[cfg(unix)]
const PRIVATE_FILE: rustix::fs::RawMode = 0o600;

/// A state directory checked to be `principal`'s alone.
pub(crate) struct StateDir {
    #[cfg(unix)]
    directory: std::os::fd::OwnedFd,
    #[cfg(unix)]
    uid: u32,
    #[cfg(windows)]
    directory: se_windows_ipc_client::PrivateStateDir,
}

#[cfg(unix)]
impl StateDir {
    pub(crate) fn open(path: &Path, principal: &Principal) -> Result<Self, StateDirError> {
        use rustix::fs::{FileType, Mode, OFlags};
        let Principal::Unix(uid) = principal else {
            return Err(StateDirError::NonUnixPrincipal);
        };
        let directory = rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|source| StateDirError::UnixAccess {
            name: path.display().to_string(),
            source,
        })?;
        let stat = rustix::fs::fstat(&directory).map_err(|source| StateDirError::UnixAccess {
            name: path.display().to_string(),
            source,
        })?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
            return Err(StateDirError::NotDirectory(path.to_owned()));
        }
        owned(
            &path.display().to_string(),
            stat.st_uid,
            stat.st_mode,
            *uid,
            PRIVATE_DIRECTORY,
        )?;
        Ok(Self {
            directory,
            uid: *uid,
        })
    }

    /// The private file `name`, at most `max_bytes`, checked on the opened
    /// descriptor: a regular file, the principal's, mode 0600.
    pub(crate) fn read(
        &self,
        name: &str,
        max_bytes: u64,
    ) -> Result<Zeroizing<Vec<u8>>, StateDirError> {
        use rustix::fs::{FileType, Mode, OFlags};
        use std::io::Read;
        let file = rustix::fs::openat(
            &self.directory,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|source| StateDirError::UnixAccess {
            name: name.to_owned(),
            source,
        })?;
        let stat = rustix::fs::fstat(&file).map_err(|source| StateDirError::UnixAccess {
            name: name.to_owned(),
            source,
        })?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(StateDirError::NotRegularFile(name.to_owned()));
        }
        owned(name, stat.st_uid, stat.st_mode, self.uid, PRIVATE_FILE)?;
        let mut bytes = Zeroizing::new(Vec::new());
        std::fs::File::from(file)
            .take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|source| StateDirError::Read {
                name: name.to_owned(),
                source,
            })?;
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max_bytes {
            return Err(StateDirError::FileTooLarge {
                name: name.to_owned(),
                max_bytes,
            });
        }
        Ok(bytes)
    }

    /// `name` in this directory is a socket of the principal's, not a link.
    pub(crate) fn socket(&self, name: &std::ffi::OsStr) -> Result<(), StateDirError> {
        use rustix::fs::{AtFlags, FileType};
        let stat = rustix::fs::statat(&self.directory, name, AtFlags::SYMLINK_NOFOLLOW).map_err(
            |source| StateDirError::UnixAccess {
                name: "the socket".to_owned(),
                source,
            },
        )?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::Socket {
            return Err(StateDirError::NotSocket);
        }
        if stat.st_uid != self.uid {
            return Err(StateDirError::ForeignSocketOwner);
        }
        Ok(())
    }
}

#[cfg(unix)]
fn owned(
    name: &str,
    owner: u32,
    mode: rustix::fs::RawMode,
    uid: u32,
    expected: rustix::fs::RawMode,
) -> Result<(), StateDirError> {
    if owner != uid {
        return Err(StateDirError::ForeignOwner(name.to_owned()));
    }
    if mode & 0o777 != expected {
        return Err(StateDirError::WrongMode {
            name: name.to_owned(),
            expected,
        });
    }
    Ok(())
}

#[cfg(windows)]
impl StateDir {
    /// `path`, which must be the current user's, and `principal` must name
    /// that same account: a directory is never trusted for another user.
    pub(crate) fn open(path: &Path, principal: &Principal) -> Result<Self, StateDirError> {
        let Principal::Windows(sid) = principal else {
            return Err(StateDirError::NonWindowsPrincipal);
        };
        let current = se_windows_ipc_client::observe_self_process().map_err(|source| {
            StateDirError::WindowsAccess {
                name: "this process's account".into(),
                source,
            }
        })?;
        if current.owner_sid() != sid {
            return Err(StateDirError::PrincipalMismatch {
                path: path.to_owned(),
                requested: sid.to_string(),
                actual: current.owner_sid().to_string(),
            });
        }
        let directory = se_windows_ipc_client::PrivateStateDir::open(path).map_err(|source| {
            StateDirError::WindowsAccess {
                name: path.display().to_string(),
                source,
            }
        })?;
        Ok(Self { directory })
    }

    /// The private file `name`, at most `max_bytes`. Absent, unreadable,
    /// oversized and refused files each say which they are.
    pub(crate) fn read(
        &self,
        name: &str,
        max_bytes: u64,
    ) -> Result<Zeroizing<Vec<u8>>, StateDirError> {
        let bound = usize::try_from(max_bytes).unwrap_or(usize::MAX);
        self.directory
            .read_leaf_bounded(name, bound)
            .map_err(|source| StateDirError::WindowsAccess {
                name: name.to_owned(),
                source,
            })
    }
}

#[cfg(not(any(unix, windows)))]
impl StateDir {
    pub(crate) fn open(path: &Path, _principal: &Principal) -> Result<Self, StateDirError> {
        Err(StateDirError::OwnerVerificationUnsupported(path.to_owned()))
    }

    pub(crate) fn read(
        &self,
        name: &str,
        _max_bytes: u64,
    ) -> Result<Zeroizing<Vec<u8>>, StateDirError> {
        Err(StateDirError::NoVerifiedDirectory(name.to_owned()))
    }
}
