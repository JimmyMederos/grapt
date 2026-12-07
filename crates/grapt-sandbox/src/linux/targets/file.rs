//! Placeholder files for missing protected paths. A placeholder is written to
//! a private staging name beside its target, recorded by inode and bytes, and
//! only then linked into place. The target therefore never holds a file whose
//! ownership the registry cannot prove, even after a crash at any step.
//! Cleanup first moves a name aside without replacing anything, then examines
//! the moved inode itself, so a file another writer put at the name in the
//! meantime is moved back rather than deleted.
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::{AtFlags, Mode, OFlags, RenameFlags};

use crate::SandboxError;

/// Placeholder contents are small fixed pointers, never user data, and a
/// recorded path is bounded like any Linux path.
const MAX_BYTES: usize = 4096;
const TAG: &str = "file";

/// A placeholder file's registry record: its inode, its bytes, and where it
/// was staged.
pub(super) struct Record {
    dev: u64,
    ino: u64,
    contents: Vec<u8>,
    staged: PathBuf,
}

impl Record {
    /// The record `text` names, when it describes a placeholder file for
    /// `target`; directory records and other targets' records are `None`.
    /// Every byte field is hex, so any legal path round-trips on one line.
    pub(super) fn parse(text: &str, target: &Path) -> Option<Self> {
        let mut fields = text.split(' ');
        if fields.next()? != TAG {
            return None;
        }
        let dev = fields.next()?.parse().ok()?;
        let ino = fields.next()?.parse().ok()?;
        let contents = decode(fields.next()?)?;
        let staged = PathBuf::from(OsString::from_vec(decode(fields.next()?)?));
        let recorded = decode(fields.next()?)?;
        (fields.next().is_none() && recorded == target.as_os_str().as_bytes()).then_some(Self {
            dev,
            ino,
            contents,
            staged,
        })
    }

    fn text(&self, target: &Path) -> String {
        format!(
            "{TAG} {} {} {} {} {}",
            self.dev,
            self.ino,
            encode(&self.contents),
            encode(self.staged.as_os_str().as_bytes()),
            encode(target.as_os_str().as_bytes())
        )
    }

    /// Whether the open `file` is exactly the recorded inode with the
    /// recorded bytes. An in-place edit or a replacement is never ours.
    fn matches(&self, file: &File) -> bool {
        let Ok(metadata) = file.metadata() else {
            return false;
        };
        if !metadata.is_file()
            || (metadata.dev(), metadata.ino()) != (self.dev, self.ino)
            || metadata.len() != self.contents.len() as u64
        {
            return false;
        }
        let mut bytes = Vec::new();
        file.take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .is_ok_and(|_| bytes == self.contents)
    }

    /// Whether the published target is this placeholder. A FIFO or device
    /// put at the name can neither block the open nor pass the check.
    pub(super) fn owns(&self, target: &Path) -> bool {
        OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(target)
            .is_ok_and(|file| self.matches(&file))
    }

    /// Remove the target, the staging link and any copy of either moved aside
    /// by an interrupted cleanup, while each is still this placeholder.
    /// Anything else at those names survives, and an error means the record
    /// must be kept.
    pub(super) fn remove(&self, target: &Path) -> Result<(), SandboxError> {
        for path in [target, self.staged.as_path()] {
            self.remove_name(path)?;
        }
        Ok(())
    }

    /// Unlink `path` only if it is this placeholder. The name is first moved
    /// to its aside name without replacing anything, and the moved inode is
    /// examined through its own descriptor, so a concurrent replacement of
    /// `path` is restored instead of deleted. The aside name follows from
    /// `path` alone, so a cleanup interrupted after the move is finished by
    /// the next one from the same record.
    fn remove_name(&self, path: &Path) -> Result<(), SandboxError> {
        let failed = |e: rustix::io::Errno| {
            SandboxError::Preparation(format!("sandbox placeholder cleanup failed: {e}"))
        };
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(SandboxError::Preparation(
                "sandbox placeholder has no parent".into(),
            ));
        };
        let directory = match rustix::fs::open(
            parent,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(directory) => directory,
            Err(rustix::io::Errno::NOENT) => return Ok(()),
            Err(error) => return Err(failed(error)),
        };
        let aside = aside_name(name);
        let kept = || {
            SandboxError::Preparation(format!(
                "sandbox placeholder cleanup found another file at {}; it was kept",
                parent.join(&aside).display()
            ))
        };
        match self.open_at(&directory, &aside) {
            Ok(file) if self.matches(&file) => {
                rustix::fs::unlinkat(&directory, &aside, AtFlags::empty()).map_err(failed)?;
            }
            Ok(_) => return Err(kept()),
            Err(rustix::io::Errno::NOENT) => {}
            Err(error) => return Err(failed(error)),
        }
        if !self.owns(path) {
            return Ok(());
        }
        match rustix::fs::renameat_with(
            &directory,
            name,
            &directory,
            &aside,
            RenameFlags::NOREPLACE,
        ) {
            Ok(()) => {}
            Err(rustix::io::Errno::NOENT) => return Ok(()),
            Err(error) => return Err(failed(error)),
        }
        if self
            .open_at(&directory, &aside)
            .is_ok_and(|file| self.matches(&file))
        {
            return rustix::fs::unlinkat(&directory, &aside, AtFlags::empty()).map_err(failed);
        }
        rustix::fs::renameat_with(&directory, &aside, &directory, name, RenameFlags::NOREPLACE)
            .map_err(|error| {
                SandboxError::Preparation(format!(
                    "sandbox placeholder cleanup found {} changed and kept it at {}: {error}",
                    path.display(),
                    parent.join(&aside).display()
                ))
            })
    }

    /// `name` in `directory`, opened without following a link or blocking
    /// on a FIFO.
    fn open_at(
        &self,
        directory: &std::os::fd::OwnedFd,
        name: &std::ffi::OsStr,
    ) -> Result<File, rustix::io::Errno> {
        rustix::fs::openat(
            directory,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map(File::from)
    }
}

/// Where cleanup moves `name` while it examines it. Cleanups of one target
/// are serialized by its registry lock, so one name per path suffices.
fn aside_name(name: &std::ffi::OsStr) -> OsString {
    let mut aside = OsString::from(".");
    aside.push(name);
    aside.push(".grapt-removing");
    aside
}

/// Stage `contents`, publish its record through `publish`, then link it at
/// `target`, which must not exist. On failure nothing is left at `target`.
pub(super) fn create(
    target: &Path,
    contents: &[u8],
    publish: impl FnOnce(&str) -> Result<(), SandboxError>,
) -> Result<(), SandboxError> {
    use std::os::fd::AsRawFd;
    if contents.len() > MAX_BYTES {
        return Err(SandboxError::Preparation(
            "sandbox placeholder exceeds 4096 bytes".into(),
        ));
    }
    let changed = |e: std::io::Error| {
        SandboxError::Preparation(format!("sandbox missing target changed: {e}"))
    };
    let parent = target
        .parent()
        .ok_or_else(|| SandboxError::Preparation("sandbox placeholder has no parent".into()))?;
    let name = target
        .file_name()
        .ok_or_else(|| SandboxError::Preparation("sandbox placeholder has no name".into()))?
        .to_string_lossy();
    // One staging name per process and target; the target's registry lock
    // serializes this process's own setups for it.
    let staged = parent.join(format!(".{name}.grapt-placeholder-{}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o444)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(&staged)
        .map_err(changed)?;
    let metadata = file.metadata().map_err(changed)?;
    let record = Record {
        dev: metadata.dev(),
        ino: metadata.ino(),
        contents: contents.to_vec(),
        staged: staged.clone(),
    };
    // Only this placeholder is ever removed; a staging name another writer
    // replaced, or a partial write, is reported where it remains.
    let abandon = |reason: SandboxError| {
        let reason = match record.remove_name(&staged) {
            Ok(()) => reason,
            Err(error) => SandboxError::Preparation(format!("{reason}; {error}")),
        };
        if fs::symlink_metadata(&staged).is_ok() {
            SandboxError::Preparation(format!(
                "{reason}; the staged placeholder remains at {}",
                staged.display()
            ))
        } else {
            reason
        }
    };
    if let Err(error) = file.write_all(contents).and_then(|()| file.sync_data()) {
        return Err(abandon(changed(error)));
    }
    if let Err(error) = publish(&record.text(target)) {
        return Err(abandon(error));
    }
    // Link the descriptor's own inode, never whatever the staging name holds
    // by now, so the target is exactly the recorded file. A link never
    // replaces an existing name.
    let descriptor = format!("/proc/self/fd/{}", file.as_raw_fd());
    if let Err(error) = rustix::fs::linkat(
        rustix::fs::CWD,
        descriptor.as_str(),
        rustix::fs::CWD,
        target,
        AtFlags::SYMLINK_FOLLOW,
    ) {
        return Err(abandon(SandboxError::Preparation(format!(
            "sandbox missing target changed: {error}"
        ))));
    }
    // The command must see one link: a second name would be a writable alias.
    record.remove_name(&staged).map_err(|error| {
        let undone = record
            .remove(target)
            .err()
            .map_or(String::new(), |reason| format!("; {reason}"));
        SandboxError::Preparation(format!(
            "sandbox placeholder staging could not be removed: {error}{undone}"
        ))
    })
}

fn encode(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn decode(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || text.len() > MAX_BYTES * 2 {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(text.get(index..index + 2)?, 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileTypeExt;

    type Outcome = Result<(), Box<dyn std::error::Error>>;

    fn placeholder(root: &Path, name: &str) -> Result<(PathBuf, Record), SandboxError> {
        let target = root.join(name);
        let mut text = String::new();
        create(&target, b".\n", |record| {
            text = record.to_owned();
            Ok(())
        })?;
        let record = Record::parse(&text, &target)
            .ok_or_else(|| SandboxError::Preparation("record does not name its target".into()))?;
        Ok((target, record))
    }

    #[test]
    fn a_newline_in_the_target_path_round_trips_and_cleans_up() -> Outcome {
        let root =
            std::env::temp_dir().join(format!("grapt-placeholder-lf-{}", std::process::id()));
        fs::create_dir(&root)?;
        let (target, record) = placeholder(&root, "common\ndir")?;
        assert!(record.owns(&target));
        assert!(Record::parse(&record.text(&target), &root.join("common")).is_none());
        record.remove(&target)?;
        assert_eq!(fs::read_dir(&root)?.count(), 0);
        fs::remove_dir(&root)?;
        Ok(())
    }

    #[test]
    fn a_replacement_with_the_same_bytes_survives_cleanup() -> Outcome {
        let root =
            std::env::temp_dir().join(format!("grapt-placeholder-swap-{}", std::process::id()));
        fs::create_dir(&root)?;
        let (target, record) = placeholder(&root, "commondir")?;
        // Written while the placeholder still holds its inode, so the
        // replacement cannot be handed the same inode number.
        fs::write(root.join("replacement"), ".\n")?;
        fs::rename(root.join("replacement"), &target)?;
        record.remove(&target)?;
        assert_eq!(fs::read(&target)?, b".\n");
        assert_eq!(fs::read_dir(&root)?.count(), 1);
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn a_swapped_staging_name_cannot_publish_another_file() -> Outcome {
        let root =
            std::env::temp_dir().join(format!("grapt-placeholder-stage-{}", std::process::id()));
        fs::create_dir(&root)?;
        let target = root.join("commondir");
        let mut text = String::new();
        create(&target, b".\n", |record| {
            text = record.to_owned();
            let staged = fs::read_dir(&root)
                .map_err(|e| SandboxError::Preparation(e.to_string()))?
                .next()
                .ok_or_else(|| SandboxError::Preparation("staging name absent".into()))?
                .map_err(|e| SandboxError::Preparation(e.to_string()))?
                .path();
            fs::rename(&staged, root.join("moved"))
                .map_err(|e| SandboxError::Preparation(e.to_string()))?;
            fs::write(&staged, "/elsewhere\n").map_err(|e| SandboxError::Preparation(e.to_string()))
        })?;
        let record = Record::parse(&text, &target).ok_or("record does not name its target")?;
        assert!(record.owns(&target));
        assert_eq!(fs::read(&target)?, b".\n");
        assert_eq!(fs::read(&record.staged)?, b"/elsewhere\n");
        record.remove(&target)?;
        assert!(fs::symlink_metadata(&target).is_err());
        assert_eq!(fs::read(&record.staged)?, b"/elsewhere\n");
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn a_fifo_at_the_name_neither_blocks_nor_is_removed() -> Outcome {
        let root =
            std::env::temp_dir().join(format!("grapt-placeholder-fifo-{}", std::process::id()));
        fs::create_dir(&root)?;
        let (target, record) = placeholder(&root, "commondir")?;
        fs::remove_file(&target)?;
        nix::unistd::mkfifo(&target, nix::sys::stat::Mode::from_bits_truncate(0o600))?;
        assert!(!record.owns(&target));
        record.remove(&target)?;
        assert!(fs::symlink_metadata(&target)?.file_type().is_fifo());
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn a_cleanup_interrupted_after_the_move_is_finished_from_the_record() -> Outcome {
        let root =
            std::env::temp_dir().join(format!("grapt-placeholder-aside-{}", std::process::id()));
        fs::create_dir(&root)?;
        let (target, record) = placeholder(&root, "commondir")?;
        fs::rename(&target, root.join(aside_name("commondir".as_ref())))?;
        record.remove(&target)?;
        assert_eq!(fs::read_dir(&root)?.count(), 0);
        fs::remove_dir(&root)?;
        Ok(())
    }
}
