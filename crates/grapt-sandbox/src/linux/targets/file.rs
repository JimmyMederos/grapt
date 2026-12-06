//! Placeholder files for missing protected paths. A placeholder is written to
//! a private staging name beside its target, recorded by inode and bytes, and
//! only then linked into place. The target therefore never holds a file whose
//! ownership the registry cannot prove, even after a crash at any step, and
//! cleanup removes only a file that still has exactly the recorded inode and
//! bytes.
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// Placeholder contents are small fixed pointers, never user data.
const MAX_CONTENTS: usize = 4096;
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
    pub(super) fn parse(text: &str, target: &Path) -> Option<Self> {
        let mut lines = text.splitn(3, '\n');
        let mut fields = lines.next()?.split(' ');
        if fields.next()? != TAG {
            return None;
        }
        let dev = fields.next()?.parse().ok()?;
        let ino = fields.next()?.parse().ok()?;
        let contents = decode(fields.next()?)?;
        let staged = PathBuf::from(lines.next()?);
        (fields.next().is_none() && Path::new(lines.next()?) == target).then_some(Self {
            dev,
            ino,
            contents,
            staged,
        })
    }

    fn text(&self, target: &Path) -> String {
        format!(
            "{TAG} {} {} {}\n{}\n{}",
            self.dev,
            self.ino,
            encode(&self.contents),
            self.staged.display(),
            target.display()
        )
    }

    /// Whether `path` is still exactly the recorded inode with the recorded
    /// bytes. An in-place edit, a replacement or an alias is never ours.
    fn holds(&self, path: &Path) -> bool {
        let Ok(metadata) = fs::symlink_metadata(path) else {
            return false;
        };
        if !metadata.is_file()
            || (metadata.dev(), metadata.ino()) != (self.dev, self.ino)
            || metadata.len() != self.contents.len() as u64
        {
            return false;
        }
        let mut bytes = Vec::new();
        OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(path)
            .and_then(|file| file.take(MAX_CONTENTS as u64 + 1).read_to_end(&mut bytes))
            .is_ok_and(|_| bytes == self.contents)
    }

    /// Whether the published target is this placeholder.
    pub(super) fn owns(&self, target: &Path) -> bool {
        self.holds(target)
    }

    /// Remove the target and any staging link that are still this
    /// placeholder; anything else at either name survives.
    pub(super) fn remove(&self, target: &Path) -> Result<(), String> {
        for path in [target, self.staged.as_path()] {
            if self.holds(path) {
                fs::remove_file(path)
                    .map_err(|e| format!("sandbox placeholder cleanup failed: {e}"))?;
            }
        }
        Ok(())
    }
}

/// Stage `contents`, publish its record through `publish`, then link it at
/// `target`, which must not exist. On failure nothing is left at `target`.
pub(super) fn create(
    target: &Path,
    contents: &[u8],
    publish: impl FnOnce(&str) -> Result<(), String>,
) -> Result<(), String> {
    if contents.len() > MAX_CONTENTS {
        return Err("sandbox placeholder exceeds 4096 bytes".into());
    }
    let changed = |e: std::io::Error| format!("sandbox missing target changed: {e}");
    let parent = target.parent().ok_or("sandbox placeholder has no parent")?;
    let name = target
        .file_name()
        .ok_or("sandbox placeholder has no name")?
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
    let written = file
        .write_all(contents)
        .and_then(|()| file.sync_data())
        .and_then(|()| file.metadata());
    let record = match written {
        Ok(metadata) => Record {
            dev: metadata.dev(),
            ino: metadata.ino(),
            contents: contents.to_vec(),
            staged: staged.clone(),
        },
        Err(error) => return Err(with_removal(changed(error), &staged)),
    };
    if let Err(error) = publish(&record.text(target)) {
        return Err(with_removal(error, &staged));
    }
    // A hard link never replaces an existing name.
    if let Err(error) = fs::hard_link(&staged, target) {
        return Err(with_removal(changed(error), &staged));
    }
    // The command must see one link: a second name would be a writable alias.
    fs::remove_file(&staged).map_err(|error| {
        let undone = record
            .remove(target)
            .err()
            .map_or(String::new(), |reason| format!("; {reason}"));
        format!("sandbox placeholder staging could not be removed: {error}{undone}")
    })
}

fn with_removal(reason: String, staged: &Path) -> String {
    match fs::remove_file(staged) {
        Ok(()) => reason,
        Err(error) => format!("{reason}; the staged placeholder remains: {error}"),
    }
}

fn encode(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn decode(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || text.len() > MAX_CONTENTS * 2 {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(text.get(index..index + 2)?, 16).ok())
        .collect()
}
