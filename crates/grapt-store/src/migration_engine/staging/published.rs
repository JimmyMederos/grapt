//! The names a database's published migration backups take, and
//! recognizing a scratch file one of them was published from.
use super::names;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The names this database's published backups take in the backup directory.
pub(super) struct Published {
    pub(super) root: PathBuf,
    prefix: String,
}

impl Published {
    pub(super) fn new(root: &Path, db_name: &std::ffi::OsStr) -> Self {
        Self {
            root: root.to_owned(),
            prefix: format!("{}.pre-rust-migration.", db_name.to_string_lossy()),
        }
    }

    pub(super) fn name(&self, stamp: i64, suffix: u32) -> String {
        let base = format!("{}{stamp}.{}", self.prefix, std::process::id());
        if suffix == 0 {
            format!("{base}.bak")
        } else {
            format!("{base}-{suffix}.bak")
        }
    }

    /// Whether `name` is exactly one that [`Self::name`] gives: the prefix,
    /// a stamp, a nonzero process id, an optional collision suffix and
    /// `.bak`, each number written as it would be.
    fn takes(&self, name: &str) -> bool {
        fn number<T: std::str::FromStr + ToString>(text: &str) -> Option<T> {
            text.parse::<T>()
                .ok()
                .filter(|value| value.to_string() == text)
        }
        let Some(rest) = name
            .strip_prefix(self.prefix.as_str())
            .and_then(|rest| rest.strip_suffix(".bak"))
        else {
            return false;
        };
        let Some((stamp, rest)) = rest.split_once('.') else {
            return false;
        };
        let (process, suffix) = match rest.split_once('-') {
            Some((process, suffix)) => (process, Some(suffix)),
            None => (rest, None),
        };
        number::<i64>(stamp).is_some()
            && number::<u32>(process).is_some_and(|process| process > 0)
            && suffix.is_none_or(|suffix| {
                number::<u32>(suffix).is_some_and(|suffix| (1..=1024).contains(&suffix))
            })
    }

    /// Remove every backup this database published. Each holds the whole
    /// database as it was before a migration, deleted Sessions included.
    pub(super) fn remove_all(&self) -> io::Result<()> {
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let ours = entry
                .file_name()
                .to_str()
                .is_some_and(|name| self.takes(name));
            if ours && entry.file_type()?.is_file() {
                fs::remove_file(entry.path())?;
            }
        }
        super::sync_directory(&self.root)
    }

    /// Whether the scratch file at `scratch` has exactly `count` names, one
    /// of them a backup this database published from it, as when an owner
    /// was killed between publishing and removing its scratch names.
    pub(super) fn links(&self, scratch: &Path, count: u64) -> io::Result<bool> {
        if names(scratch)? != Some(count) {
            return Ok(false);
        }
        let held = crate::persistence::migration_engine::authority::recovery_file(scratch)?;
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| self.takes(name))
                && held.regular_at(&entry.path())?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
