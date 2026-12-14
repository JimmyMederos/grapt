//! The no-clobber publication plan an import builds, checked against the
//! instruction graph and native rules before anything is written. Reports
//! never include contents.
use crate::migration::MigrationError;
#[cfg(unix)]
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use super::files::{exists, read, scan, ENTRIES};

const TOTAL_BYTES: usize = 16 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Plan {
    rows: Vec<String>,
    writes: Vec<(PathBuf, Vec<u8>)>,
    bytes: usize,
    entries: usize,
    directories: Vec<PathBuf>,
    #[cfg(unix)]
    executable: Vec<PathBuf>,
    instruction_roots: Vec<(PathBuf, PathBuf, bool)>,
}

impl Plan {
    pub(super) fn row(&mut self, row: String) -> Result<(), MigrationError> {
        self.entries += 1;
        if self.entries > ENTRIES {
            return Err(MigrationError::Import("exceeds 2048 entries"));
        }
        self.rows.push(row);
        Ok(())
    }
    pub(super) fn add(&mut self, target: PathBuf, bytes: Vec<u8>) -> Result<(), MigrationError> {
        let target = super::graph::normalized(&target)?;
        if target.as_os_str().len() > 4096 {
            return Err(MigrationError::Import("destination exceeds 4096 bytes"));
        }
        self.bytes = self.bytes.saturating_add(bytes.len());
        if self.bytes > TOTAL_BYTES {
            return Err(MigrationError::Import("exceeds 16 MiB"));
        }
        if self.writes.iter().any(|(path, _)| *path == target) {
            return Ok(());
        }
        if exists(&target)? {
            self.row(format!("kept existing {}", super::display(&target)))?;
        } else {
            self.row(format!("create {}", super::display(&target)))?;
            self.writes.push((target, bytes));
        }
        Ok(())
    }
    pub(super) fn copy_skill(
        &mut self,
        source: &Path,
        target: PathBuf,
    ) -> Result<(), MigrationError> {
        if exists(&target)? || self.directories.iter().any(|root| target.starts_with(root)) {
            return self.row(format!("kept existing skill {}", super::display(&target)));
        }
        self.directories.push(target.clone());
        for file in scan(source)? {
            let relative = file
                .strip_prefix(source)
                .map_err(MigrationError::escaped("skill source escaped its root"))?;
            let bytes = read(&file)?.ok_or(MigrationError::Skill("source disappeared"))?;
            let destination = target.join(relative);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if fs::metadata(&file)
                    .map_err(MigrationError::io("skill source metadata is unreadable"))?
                    .permissions()
                    .mode()
                    & 0o111
                    != 0
                {
                    self.executable.push(destination.clone());
                }
            }
            self.add(destination, bytes)?;
        }
        Ok(())
    }
    pub(super) fn instruction_root(
        &mut self,
        path: PathBuf,
        scope: PathBuf,
        body_only: bool,
    ) -> Result<(), MigrationError> {
        if self.writes.iter().any(|(target, _)| *target == path) {
            if self.instruction_roots.len() >= 66 {
                return Err(MigrationError::Instruction(
                    "import exceeds 64 rules and two ambient roots",
                ));
            }
            self.instruction_roots.push((path, scope, body_only));
        }
        Ok(())
    }
    pub(super) fn finish(
        mut self,
        apply: bool,
        kind: &str,
        source: &str,
    ) -> Result<Vec<String>, MigrationError> {
        super::rules::validate(&self.instruction_roots, &self.writes)?;
        for (path, scope, rule) in &self.instruction_roots {
            if !*rule || !super::rules::markdown(path) {
                super::graph::validate(path, scope, *rule, &self.writes)?;
            }
        }
        if apply {
            // Reserve each skill root exclusively before writing any of its files.
            for directory in &self.directories {
                let parent = super::destination::Parent::open(directory, true).map_err(
                    MigrationError::io("cannot acquire skill destination parent"),
                )?;
                parent.create_directory().map_err(|source| {
                    MigrationError::SkillDestinationUnavailable {
                        path: super::display(directory),
                        source,
                    }
                })?;
            }
            for (path, bytes) in &self.writes {
                let parent = super::destination::Parent::open(path, true).map_err(|source| {
                    MigrationError::UnstableDestinationParent {
                        path: super::display(path),
                        source,
                    }
                })?;
                let mut file = parent.create_file().map_err(|source| {
                    MigrationError::DestinationAppearedParentChanged {
                        path: super::display(path),
                        source,
                    }
                })?;
                #[cfg(unix)]
                if self.executable.contains(path) {
                    use std::os::unix::fs::PermissionsExt;
                    file.set_permissions(fs::Permissions::from_mode(0o700))
                        .map_err(MigrationError::io(
                            "cannot retain skill executable permission",
                        ))?;
                }
                file.write_all(bytes)
                    .and_then(|()| file.sync_all())
                    .map_err(|source| MigrationError::Write {
                        path: super::display(path),
                        source,
                    })?;
            }
        }
        self.rows.insert(
            0,
            format!(
                "import {kind} from {source} ({})",
                if apply {
                    "apply"
                } else {
                    "dry run; no files written"
                }
            ),
        );
        if self.rows.len() == 1 {
            self.rows.push("No matching setup found.".into());
        }
        Ok(self.rows)
    }
}
