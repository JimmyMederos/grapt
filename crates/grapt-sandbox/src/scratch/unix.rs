//! Unix confined scratch allocation and cleanup.
//!
//! POSIX has no `funlink(fd)` syscall, so a separate `fstatat` + `unlinkat`
//! directly inside a shared world-writable temp parent (such as `/tmp`) cannot
//! rule out a concurrent rename by another user. Instead, every per-command
//! scratch directory is anchored inside a verified UID-exclusive `0700`
//! subdirectory (`grapt-scratch-<euid>`) of `private_temp_parent`:
//!
//! 1. `private_temp_parent` is opened with `O_PATH`/`O_SEARCH` so even `0300`
//!    (write+search-only) temp parents work without read permission.
//! 2. `grapt-scratch-<euid>` is created via `mkdirat(..., 0o700)`, opened via
//!    `openat(..., O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)`, and
//!    verified via `fstat` to be a real directory owned by `geteuid()` with
//!    exact mode `0o700`.
//! 3. A `0700` subdirectory keyed by profile separates scratch allocation.
//!    Its verified directory descriptor is held across the
//!    child's lifetime. Because only `euid` can modify entries inside it and
//!    the sandboxed child is reaped before cleanup begins, no foreign user and
//!    no child process can rename or swap entries inside the anchor directory.
//! 4. As defense-in-depth, `verify_and_rmdir_under` still checks `(st_dev,
//!    st_ino)` before `unlinkat(..., AT_REMOVEDIR)`.

use super::{combine_errors, Compound};
use nix::dir::Dir;
use nix::errno::Errno;
use nix::fcntl::{open, openat, AtFlags, OFlag};
use nix::sys::stat::{fchmod, fstat, fstatat, mkdirat, Mode, SFlag};
use nix::unistd::{geteuid, unlinkat, UnlinkatFlags};
use std::ffi::{CStr, CString};
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};

/// Why confined Unix scratch could not be created, verified, or removed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum UnixScratchError {
    #[error("sandbox private temp {step} failed at {}: {source}", path.display())]
    At {
        step: &'static str,
        path: PathBuf,
        #[source]
        source: Errno,
    },
    #[error("sandbox private temp {step} failed for {name:?}: {source}")]
    Named {
        step: &'static str,
        name: String,
        #[source]
        source: Errno,
    },
    #[error("sandbox private temp {step} failed for {label}: {source}")]
    Labeled {
        step: &'static str,
        label: String,
        #[source]
        source: Errno,
    },
    #[error("sandbox private temp {step} failed: {source}")]
    Step {
        step: &'static str,
        #[source]
        source: Errno,
    },
    #[error("sandbox private temp fd chmod failed for {label}: {source}")]
    FdChmod {
        label: String,
        #[source]
        source: std::io::Error,
    },
    #[error("sandbox private temp parent must be root/euid-owned and sticky or non-group/world-writable (uid={uid}, mode={mode:04o}) at {}", path.display())]
    UnsafeParent {
        uid: nix::libc::uid_t,
        mode: nix::libc::mode_t,
        path: PathBuf,
    },
    #[error("sandbox private temp {kind} failed 0700 ownership check (uid={uid}, mode={mode:04o}) at {}", path.display())]
    Ownership {
        kind: &'static str,
        uid: nix::libc::uid_t,
        mode: nix::libc::mode_t,
        path: PathBuf,
    },
    #[error("sandbox private temp anchor name contains NUL")]
    AnchorNameNul(#[source] std::ffi::NulError),
    #[error("sandbox private temp name contains NUL")]
    NameNul(#[source] std::ffi::NulError),
    #[error("sandbox private temp entropy unavailable: {0}")]
    Entropy(#[source] super::ScratchEntropyError),
    #[error("sandbox private temp exhausted {attempts} unique directory attempts under {}", anchor.display())]
    Exhausted { attempts: usize, anchor: PathBuf },
    #[error("sandbox private temp canonical path does not match pinned scratch identity: {}", path.display())]
    CanonicalMismatch { path: PathBuf },
    #[error("sandbox private temp directory identity changed before removal for {name:?}")]
    IdentityChanged { name: String },
    #[error("sandbox private temp root identity changed before cleanup")]
    RootIdentityChanged,
    #[error("sandbox private temp target is not a real directory: {label}")]
    NotDirectory { label: String },
    #[error("sandbox private temp directory is not owned by this user: {label}")]
    ForeignOwner { label: String },
    #[error("{0}")]
    Compound(#[source] Compound),
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DirIdentity {
    dev: nix::libc::dev_t,
    ino: nix::libc::ino_t,
}

fn parent_dir_search_flag() -> OFlag {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        OFlag::O_PATH
    }
    #[cfg(target_vendor = "apple")]
    {
        OFlag::from_bits_retain(nix::libc::O_SEARCH)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    {
        OFlag::O_RDONLY
    }
}

pub(crate) fn unix_scratch_anchor_path(parent: &Path) -> PathBuf {
    parent.join(format!("grapt-scratch-{}", geteuid().as_raw()))
}

pub(crate) fn ensure_unix_scratch_anchor(parent: &Path) -> Result<PathBuf, UnixScratchError> {
    let (_anchor_fd, anchor_path) = open_verified_uid_anchor(parent)?;
    Ok(anchor_path)
}

fn open_verified_uid_anchor(parent: &Path) -> Result<(OwnedFd, PathBuf), UnixScratchError> {
    let euid = geteuid().as_raw();
    let anchor_str = format!("grapt-scratch-{euid}");

    // Open parent with O_PATH (Linux) / O_SEARCH (macOS) so write+search-only
    // (0300/1733) temp parents work without requiring read permission.
    let parent_flags =
        parent_dir_search_flag() | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let outer_fd =
        open(parent, parent_flags, Mode::empty()).map_err(|source| UnixScratchError::At {
            step: "parent open",
            path: parent.to_path_buf(),
            source,
        })?;
    let outer_st = fstat(outer_fd.as_fd()).map_err(|source| UnixScratchError::At {
        step: "parent fstat",
        path: parent.to_path_buf(),
        source,
    })?;
    let outer_perms = outer_st.st_mode & 0o7777;
    let trusted_owner = outer_st.st_uid == 0 || outer_st.st_uid == euid;
    let safe_mode = (outer_perms & 0o1000) != 0 || (outer_perms & 0o022) == 0;
    if !is_directory_mode(outer_st.st_mode) || !trusted_owner || !safe_mode {
        return Err(UnixScratchError::UnsafeParent {
            uid: outer_st.st_uid,
            mode: outer_perms,
            path: parent.to_path_buf(),
        });
    }

    open_private_anchor(outer_fd.as_fd(), parent, &anchor_str)
}

fn open_private_anchor(
    parent_fd: BorrowedFd<'_>,
    parent: &Path,
    name: &str,
) -> Result<(OwnedFd, PathBuf), UnixScratchError> {
    let path = parent.join(name);
    let anchor_name = CString::new(name).map_err(UnixScratchError::AnchorNameNul)?;
    match mkdirat(parent_fd, anchor_name.as_c_str(), Mode::S_IRWXU) {
        Ok(()) | Err(Errno::EEXIST) => {}
        Err(source) => {
            return Err(UnixScratchError::At {
                step: "UID anchor mkdirat",
                path,
                source,
            });
        }
    }

    let anchor_flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let anchor_fd = openat(
        parent_fd,
        anchor_name.as_c_str(),
        anchor_flags,
        Mode::empty(),
    )
    .map_err(|source| UnixScratchError::At {
        step: "UID anchor openat",
        path: path.clone(),
        source,
    })?;

    let st = fstat(anchor_fd.as_fd()).map_err(|source| UnixScratchError::At {
        step: "UID anchor fstat",
        path: path.clone(),
        source,
    })?;
    let perms = st.st_mode & 0o7777;
    if !is_directory_mode(st.st_mode) || st.st_uid != geteuid().as_raw() || perms != 0o700 {
        return Err(UnixScratchError::Ownership {
            kind: "UID anchor",
            uid: st.st_uid,
            mode: perms,
            path,
        });
    }

    Ok((anchor_fd, path))
}

fn create_unique_child_dir(
    anchor_fd: BorrowedFd<'_>,
    anchor_path: &Path,
    next_suffix: &mut dyn FnMut() -> Result<String, super::ScratchEntropyError>,
) -> Result<(CString, String), UnixScratchError> {
    const MAX_ATTEMPTS: usize = 64;
    for _ in 0..MAX_ATTEMPTS {
        let instance = next_suffix().map_err(UnixScratchError::Entropy)?;
        let suffix = &instance.chars().take(12).collect::<String>();
        let name_str = format!("grapt-sandbox-tmp-{suffix}");
        let name = CString::new(name_str.as_bytes()).map_err(UnixScratchError::NameNul)?;
        match mkdirat(anchor_fd, name.as_c_str(), Mode::S_IRWXU) {
            Ok(()) => return Ok((name, name_str)),
            Err(Errno::EEXIST) => continue,
            Err(source) => {
                return Err(UnixScratchError::At {
                    step: "mkdirat",
                    path: anchor_path.join(&name_str),
                    source,
                });
            }
        }
    }
    Err(UnixScratchError::Exhausted {
        attempts: MAX_ATTEMPTS,
        anchor: anchor_path.to_path_buf(),
    })
}

pub(super) struct PinnedScratch {
    anchor_fd: OwnedFd,
    root_name: CString,
    root_fd: OwnedFd,
    root_id: DirIdentity,
    path: PathBuf,
}

impl PinnedScratch {
    pub(super) fn create(
        parent: &Path,
        profile: &str,
        next_suffix: &mut dyn FnMut() -> Result<String, super::ScratchEntropyError>,
    ) -> Result<Self, UnixScratchError> {
        let (anchor_fd, anchor_path) = open_verified_uid_anchor(parent)?;
        let (anchor_fd, anchor_path) =
            open_private_anchor(anchor_fd.as_fd(), &anchor_path, profile)?;
        let euid = geteuid().as_raw();
        let (root_name, name_str) =
            create_unique_child_dir(anchor_fd.as_fd(), &anchor_path, next_suffix)?;
        let path = anchor_path.join(&name_str);
        match Self::pin_under_anchor(anchor_fd, root_name.clone(), path.clone(), euid) {
            Ok(pinned) => Ok(pinned),
            Err((anchor_fd, reason)) => {
                let cleanup_err = match unlinkat(
                    anchor_fd.as_fd(),
                    root_name.as_c_str(),
                    UnlinkatFlags::RemoveDir,
                ) {
                    Ok(()) | Err(Errno::ENOENT) => None,
                    Err(source) => Some(UnixScratchError::Step {
                        step: "root rmdir",
                        source,
                    }),
                };
                Err(match cleanup_err {
                    None => reason,
                    Some(cleanup) => {
                        UnixScratchError::Compound(combine_errors(reason, [Some(cleanup.into())]))
                    }
                })
            }
        }
    }

    fn pin_under_anchor(
        anchor_fd: OwnedFd,
        root_name: CString,
        path: PathBuf,
        euid: nix::libc::uid_t,
    ) -> Result<Self, (OwnedFd, UnixScratchError)> {
        let root_flags =
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let root_fd = match openat(
            anchor_fd.as_fd(),
            root_name.as_c_str(),
            root_flags,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(source) => {
                return Err((
                    anchor_fd,
                    UnixScratchError::At {
                        step: "root openat",
                        path,
                        source,
                    },
                ));
            }
        };
        let st = match fstat(root_fd.as_fd()) {
            Ok(st) => st,
            Err(source) => {
                return Err((
                    anchor_fd,
                    UnixScratchError::At {
                        step: "root fstat",
                        path,
                        source,
                    },
                ));
            }
        };
        let perms = st.st_mode & 0o7777;
        if !is_directory_mode(st.st_mode) || st.st_uid != euid || perms != 0o700 {
            return Err((
                anchor_fd,
                UnixScratchError::Ownership {
                    kind: "root",
                    uid: st.st_uid,
                    mode: perms,
                    path,
                },
            ));
        }
        Ok(Self {
            anchor_fd,
            root_name,
            root_fd,
            root_id: DirIdentity {
                dev: st.st_dev,
                ino: st.st_ino,
            },
            path,
        })
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn verify_canonical_path(&self, canonical: &Path) -> Result<(), UnixScratchError> {
        let st = nix::sys::stat::lstat(canonical).map_err(|source| UnixScratchError::At {
            step: "canonical lstat",
            path: canonical.to_path_buf(),
            source,
        })?;
        if !is_directory_mode(st.st_mode)
            || st.st_dev != self.root_id.dev
            || st.st_ino != self.root_id.ino
        {
            return Err(UnixScratchError::CanonicalMismatch {
                path: canonical.to_path_buf(),
            });
        }
        Ok(())
    }

    pub(super) fn cleanup(self) -> Result<(), UnixScratchError> {
        clean_tree_from_root_fd(self.root_fd, self.root_id)?;
        // `self.anchor_fd` is a verified 0700 UID-exclusive directory and the
        // sandboxed child is already reaped, establishing the ownership
        // boundary; `(st_dev, st_ino)` verification stays as defense-in-depth.
        verify_and_rmdir_under(
            self.anchor_fd.as_fd(),
            self.root_name.as_c_str(),
            self.root_id,
        )
    }
}

fn verify_and_rmdir_under(
    parent: BorrowedFd<'_>,
    name: &CStr,
    expected: DirIdentity,
) -> Result<(), UnixScratchError> {
    let st = match fstatat(parent, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(Errno::ENOENT) => return Ok(()),
        Err(source) => {
            return Err(UnixScratchError::Named {
                step: "pre-rmdir stat",
                name: name.to_string_lossy().into_owned(),
                source,
            });
        }
    };
    if !is_directory_mode(st.st_mode) || st.st_dev != expected.dev || st.st_ino != expected.ino {
        return Err(UnixScratchError::IdentityChanged {
            name: name.to_string_lossy().into_owned(),
        });
    }
    match unlinkat(parent, name, UnlinkatFlags::RemoveDir) {
        Ok(()) | Err(Errno::ENOENT) => Ok(()),
        Err(source) => Err(UnixScratchError::Named {
            step: "rmdir",
            name: name.to_string_lossy().into_owned(),
            source,
        }),
    }
}

fn is_directory_mode(mode: nix::sys::stat::mode_t) -> bool {
    (SFlag::from_bits_truncate(mode) & SFlag::S_IFMT) == SFlag::S_IFDIR
}

fn clean_tree_from_root_fd(root_fd: OwnedFd, root_id: DirIdentity) -> Result<(), UnixScratchError> {
    struct Frame {
        dir: Dir,
        id: DirIdentity,
        pending: Vec<CString>,
        parent_entry_name: Option<CString>,
    }

    let (root_dir, actual_id, root_entries) = relax_dir_fd_and_read(root_fd)?;
    if actual_id != root_id {
        return Err(UnixScratchError::RootIdentityChanged);
    }
    let mut stack = vec![Frame {
        dir: root_dir,
        id: root_id,
        pending: root_entries,
        parent_entry_name: None,
    }];

    while let Some(frame) = stack.last_mut() {
        if let Some(name) = frame.pending.pop() {
            let st = match fstatat(
                frame.dir.as_fd(),
                name.as_c_str(),
                AtFlags::AT_SYMLINK_NOFOLLOW,
            ) {
                Ok(st) => st,
                Err(Errno::ENOENT) => continue,
                Err(source) => {
                    return Err(UnixScratchError::Named {
                        step: "stat",
                        name: name.to_string_lossy().into_owned(),
                        source,
                    });
                }
            };
            if is_directory_mode(st.st_mode) {
                let (child_dir, child_id, child_entries) =
                    open_confined_child_dir(frame.dir.as_fd(), name.as_c_str())?;
                stack.push(Frame {
                    dir: child_dir,
                    id: child_id,
                    pending: child_entries,
                    parent_entry_name: Some(name),
                });
            } else {
                // Never chmod regular files, symlinks, hardlinks, or sockets:
                // unlinkat only requires write+exec on the parent directory fd.
                match unlinkat(
                    frame.dir.as_fd(),
                    name.as_c_str(),
                    UnlinkatFlags::NoRemoveDir,
                ) {
                    Ok(()) | Err(Errno::ENOENT) => {}
                    Err(source) => {
                        return Err(UnixScratchError::Named {
                            step: "unlink",
                            name: name.to_string_lossy().into_owned(),
                            source,
                        });
                    }
                }
            }
            continue;
        }
        let Some(done) = stack.pop() else {
            break;
        };
        let done_id = done.id;
        drop(done.dir);
        if let Some(name) = done.parent_entry_name {
            if let Some(parent) = stack.last() {
                verify_and_rmdir_under(parent.dir.as_fd(), name.as_c_str(), done_id)?;
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn relax_owned_opath_dir_and_reopen(
    path_fd: OwnedFd,
    open_flags: OFlag,
    label: &str,
) -> Result<OwnedFd, UnixScratchError> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::PermissionsExt as _;

    let st = fstat(path_fd.as_fd()).map_err(|source| UnixScratchError::Labeled {
        step: "fstat",
        label: label.to_owned(),
        source,
    })?;
    if !is_directory_mode(st.st_mode) {
        return Err(UnixScratchError::NotDirectory {
            label: label.to_owned(),
        });
    }
    if st.st_uid != geteuid().as_raw() {
        return Err(UnixScratchError::ForeignOwner {
            label: label.to_owned(),
        });
    }
    // Pin chmod and reopen to the already-opened O_PATH directory descriptor via
    // /proc/self/fd/<fd> rather than any child-controlled pathname. Strip
    // O_NOFOLLOW because /proc/self/fd/<fd> is itself a kernel magic symlink.
    let proc_fd = format!("/proc/self/fd/{}", path_fd.as_raw_fd());
    std::fs::set_permissions(&proc_fd, std::fs::Permissions::from_mode(0o700)).map_err(
        |source| UnixScratchError::FdChmod {
            label: label.to_owned(),
            source,
        },
    )?;
    open(
        proc_fd.as_str(),
        open_flags - OFlag::O_NOFOLLOW,
        Mode::empty(),
    )
    .map_err(|source| UnixScratchError::Labeled {
        step: "fd reopen",
        label: label.to_owned(),
        source,
    })
}

fn open_confined_child_dir(
    parent: BorrowedFd<'_>,
    name: &CStr,
) -> Result<(Dir, DirIdentity, Vec<CString>), UnixScratchError> {
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let fd = match openat(parent, name, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::EACCES) => reopen_unreadable_child_dir(parent, name, flags)?,
        Err(source) => {
            return Err(UnixScratchError::Named {
                step: "directory open",
                name: name.to_string_lossy().into_owned(),
                source,
            });
        }
    };
    relax_dir_fd_and_read(fd)
}

#[cfg(target_os = "linux")]
fn reopen_unreadable_child_dir(
    parent: BorrowedFd<'_>,
    name: &CStr,
    open_flags: OFlag,
) -> Result<OwnedFd, UnixScratchError> {
    let path_flags = OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let path_fd = openat(parent, name, path_flags, Mode::empty()).map_err(|source| {
        UnixScratchError::Named {
            step: "directory O_PATH open",
            name: name.to_string_lossy().into_owned(),
            source,
        }
    })?;
    relax_owned_opath_dir_and_reopen(path_fd, open_flags, &name.to_string_lossy())
}

#[cfg(not(target_os = "linux"))]
fn reopen_unreadable_child_dir(
    parent: BorrowedFd<'_>,
    name: &CStr,
    open_flags: OFlag,
) -> Result<OwnedFd, UnixScratchError> {
    use nix::sys::stat::{fchmodat, FchmodatFlags};
    fchmodat(parent, name, Mode::S_IRWXU, FchmodatFlags::NoFollowSymlink).map_err(|source| {
        UnixScratchError::Named {
            step: "directory permission relax",
            name: name.to_string_lossy().into_owned(),
            source,
        }
    })?;
    openat(parent, name, open_flags, Mode::empty()).map_err(|source| UnixScratchError::Named {
        step: "directory open",
        name: name.to_string_lossy().into_owned(),
        source,
    })
}

fn relax_dir_fd_and_read(
    fd: OwnedFd,
) -> Result<(Dir, DirIdentity, Vec<CString>), UnixScratchError> {
    let st = fstat(fd.as_fd()).map_err(|source| UnixScratchError::Step {
        step: "fstat",
        source,
    })?;
    let id = DirIdentity {
        dev: st.st_dev,
        ino: st.st_ino,
    };
    let required = Mode::S_IRWXU;
    let current = Mode::from_bits_truncate(st.st_mode);
    if !current.contains(required) {
        fchmod(fd.as_fd(), current | required).map_err(|source| UnixScratchError::Step {
            step: "fchmod",
            source,
        })?;
    }
    let mut dir = Dir::from_fd(fd).map_err(|source| UnixScratchError::Step {
        step: "fdopendir",
        source,
    })?;
    let mut names = Vec::new();
    for entry in dir.iter() {
        let entry = entry.map_err(|source| UnixScratchError::Step {
            step: "directory entry scan",
            source,
        })?;
        let name = entry.file_name();
        if name.to_bytes() == b"." || name.to_bytes() == b".." {
            continue;
        }
        names.push(CString::from(name));
    }
    Ok((dir, id, names))
}
