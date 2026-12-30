//! Ordered file semantics through the existing snapshot-bound patch plan.
//! Copyright 2025 OpenAI.
//! Apache-2.0; see licenses/openai-codex. Modified by Grapt: preflight,
//! bounded virtual files, protected paths and explicit directory consequences.
use crate::tools::coding::patch::*;
use std::collections::BTreeMap;

pub(super) struct Planner<'a> {
    root: &'a Path,
    files: BTreeMap<PathBuf, Option<Vec<u8>>>,
    directories: BTreeSet<PathBuf>,
    read_only: BTreeSet<PathBuf>,
    steps: Vec<PatchStep>,
}
impl<'a> Planner<'a> {
    pub(super) fn new(root: &'a Path) -> Self {
        Self {
            root,
            files: BTreeMap::new(),
            directories: BTreeSet::new(),
            read_only: BTreeSet::new(),
            steps: Vec::new(),
        }
    }
    pub(super) fn finish(self) -> Vec<PatchStep> {
        self.steps
    }

    fn location(&self, requested: &str) -> Result<(PathBuf, Vec<PathBuf>), PatchError> {
        let relative = self.requested_relative(requested)?;
        let parent = relative
            .parent()
            .ok_or(PatchError::NoParent("patch path"))?;
        let (mut current, mut missing) = self.walk_parent(parent)?;
        let planned_parent = self
            .directories
            .iter()
            .any(|parent| current.starts_with(parent));
        if !planned_parent {
            // Resolve the deepest existing directory even when the patch creates
            // directories below it, so a short-name or case alias of protected
            // metadata is checked under its real name.
            let existing = match missing.first() {
                Some(first) => first.parent().ok_or(PatchError::NoParent("patch parent"))?,
                None => current.as_path(),
            }
            .to_path_buf();
            let relative = existing
                .strip_prefix(self.root)
                .map_err(|_| PatchError::Escaped("patch parent"))?;
            let resolved = crate::tools::paths::resolve_existing_typed(
                self.root,
                relative
                    .to_str()
                    .ok_or(PatchError::NotUtf8("patch parent"))?,
                true,
            )?;
            let respell = |path: &Path| {
                path.strip_prefix(&existing)
                    .map(|tail| resolved.join(tail))
                    .map_err(|_| PatchError::Escaped("patch parent"))
            };
            current = respell(&current)?;
            missing = missing
                .iter()
                .map(|path| respell(path))
                .collect::<Result<_, _>>()?;
        }
        let target = current.join(
            relative
                .file_name()
                .ok_or(PatchError::PathWithoutFilename)?,
        );
        if let Some((known, _)) = self
            .files
            .iter()
            .find(|(known, _)| same_path(known, &target))
        {
            return Ok((known.clone(), missing));
        }
        let target = self.existing_target(target, !missing.is_empty() || planned_parent)?;
        Ok((target, missing))
    }

    /// The requested path as normal workspace-relative components, refusing
    /// oversized, filename-less and protected control-metadata paths.
    fn requested_relative(&self, requested: &str) -> Result<PathBuf, PatchError> {
        if requested.len() > 256 {
            return Err(PatchError::Exceeds {
                what: "patch path",
                bound: "256 bytes",
            });
        }
        let relative = relative_path(self.root, requested)?;
        let relative: PathBuf = relative
            .components()
            .filter(|part| matches!(part, Component::Normal(_)))
            .collect();
        if relative.file_name().is_none() {
            return Err(PatchError::PathWithoutFilename);
        }
        let first = relative.components().next().ok_or(PatchError::Kind {
            what: "patch path",
            is: "empty",
        })?;
        let top = path_text(&self.root.join(first));
        if crate::tools::paths::profile_path(&relative)
            || crate::tools::paths::instruction_path(&relative)
            || protected_paths(self.root).iter().any(|protected| {
                protected
                    .as_canonical()
                    .is_some_and(|path| grapt_types::path::same_spelling(path, &top))
            })
        {
            return Err(PatchError::ProtectedMetadata);
        }
        Ok(relative)
    }

    /// Walk the parent's components through planned directories, planned
    /// files and the filesystem, returning the reached path and every
    /// directory the patch must still create.
    fn walk_parent(&self, parent: &Path) -> Result<(PathBuf, Vec<PathBuf>), PatchError> {
        let mut current = self.root.to_path_buf();
        let mut missing = Vec::new();
        for part in parent.components() {
            current.push(part);
            if let Some(known) = self
                .directories
                .iter()
                .find(|known| same_path(known, &current))
            {
                current = known.clone();
                continue;
            }
            let cached = self
                .files
                .iter()
                .find(|(known, _)| same_path(known, &current));
            if let Some((known, _)) = cached {
                current = known.clone();
            }
            match cached.map(|(_, bytes)| bytes) {
                Some(Some(_)) => {
                    return Err(PatchError::Kind {
                        what: "patch parent",
                        is: "a file",
                    })
                }
                Some(None) => {
                    missing.push(current.clone());
                    continue;
                }
                None => {}
            }
            match std::fs::symlink_metadata(&current) {
                Ok(metadata) if metadata.is_dir() && !is_link(&metadata) => {}
                Ok(_) => {
                    return Err(PatchError::Kind {
                        what: "patch parent",
                        is: "not an unlinked directory",
                    })
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    missing.push(current.clone())
                }
                Err(error) => {
                    return Err(PatchError::FileIo {
                        op: "patch parent metadata unreadable",
                        source: error,
                    })
                }
            }
        }
        Ok((current, missing))
    }

    /// Resolve an unplanned target against the filesystem. A parent the patch
    /// creates or plans makes a not-a-directory answer an absent target.
    fn existing_target(
        &self,
        target: PathBuf,
        parent_pending: bool,
    ) -> Result<PathBuf, PatchError> {
        match std::fs::symlink_metadata(&target) {
            Ok(metadata) if metadata.is_file() && !is_link(&metadata) => {
                let requested = target
                    .strip_prefix(self.root)
                    .map_err(|_| PatchError::Escaped("patch target"))?;
                Ok(crate::tools::paths::resolve_existing_typed(
                    self.root,
                    requested
                        .to_str()
                        .ok_or(PatchError::NotUtf8("patch path"))?,
                    true,
                )?)
            }
            Ok(metadata) if is_link(&metadata) => Err(PatchError::Kind {
                what: "patch target",
                is: "a symlink or reparse point",
            }),
            Ok(_) => Ok(target),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(target),
            Err(error) if error.kind() == std::io::ErrorKind::NotADirectory && parent_pending => {
                Ok(target)
            }
            Err(error) => Err(PatchError::FileIo {
                op: "patch target metadata unreadable",
                source: error,
            }),
        }
    }

    fn file(&mut self, path: &Path, parent_absent: bool) -> Result<Option<Vec<u8>>, PatchError> {
        if self.directories.contains(path) {
            return Err(PatchError::Kind {
                what: "patch target",
                is: "a directory",
            });
        }
        if let Some(bytes) = self.files.get(path) {
            return Ok(bytes.clone());
        }
        let bytes = if parent_absent
            || self
                .directories
                .iter()
                .any(|parent| path.starts_with(parent))
        {
            None
        } else {
            match std::fs::symlink_metadata(path) {
                Ok(metadata) if metadata.is_file() && !is_link(&metadata) => {
                    if metadata.permissions().readonly() {
                        self.read_only.insert(path.to_path_buf());
                    }
                    let relative = path
                        .strip_prefix(self.root)
                        .map_err(|_| PatchError::Escaped("patch source"))?;
                    Some(
                        source_content(
                            self.root,
                            relative.to_str().ok_or(PatchError::NotUtf8("patch path"))?,
                        )?
                        .1,
                    )
                }
                Ok(_) => return Err(PatchError::MustBeRegular("patch target")),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => {
                    return Err(PatchError::FileIo {
                        op: "patch target metadata unreadable",
                        source: error,
                    })
                }
            }
        };
        self.files.insert(path.to_path_buf(), bytes.clone());
        Ok(bytes)
    }

    fn parents(&mut self, missing: Vec<PathBuf>) -> Result<(), PatchError> {
        for path in missing {
            if self.directories.insert(path.clone()) {
                if self.directories.len() > MAX_NEW_DIRECTORIES {
                    return Err(PatchError::Exceeds {
                        what: "patch",
                        bound: "64 new parent directories",
                    });
                }
                self.steps.push(PatchStep::MakeDirectory { path });
            }
        }
        Ok(())
    }
    pub(super) fn source(&mut self, requested: &str) -> Result<(PathBuf, Vec<u8>), PatchError> {
        let (path, missing) = self.location(requested)?;
        let bytes = self
            .file(&path, !missing.is_empty())?
            .ok_or_else(|| PatchError::TextSourceMissing(requested.into()))?;
        Ok((path, bytes))
    }
    pub(super) fn add(&mut self, requested: &str, content: String) -> Result<(), PatchError> {
        self.write(requested, content, true)
    }
    pub(super) fn update(&mut self, requested: &str, content: String) -> Result<(), PatchError> {
        self.write(requested, content, false)
    }
    fn write(
        &mut self,
        requested: &str,
        content: String,
        replace_existing: bool,
    ) -> Result<(), PatchError> {
        if content.len() as u64 > FILE_EFFECT_MAX_BYTES {
            return Err(PatchError::Exceeds {
                what: "patched file",
                bound: "1 MiB",
            });
        }
        let (path, missing) = self.location(requested)?;
        let before = self.file(&path, !missing.is_empty())?;
        if before.is_some() && self.read_only.contains(&path) {
            return Err(PatchError::ReadOnlyOverwrite);
        }
        self.parents(missing)?;
        self.steps.push(PatchStep::TextPatchWrite {
            path: path.clone(),
            before_sha256: before.as_ref().map(|bytes| sha256(bytes)),
            overwrite: replace_existing && before.is_some(),
            content: content.clone(),
        });
        self.files.insert(path, Some(content.into_bytes()));
        Ok(())
    }
    pub(super) fn delete(&mut self, requested: &str) -> Result<(), PatchError> {
        let (path, bytes) = self.source(requested)?;
        self.steps.push(PatchStep::Delete {
            path: path.clone(),
            before_sha256: sha256(&bytes),
        });
        self.read_only.remove(&path);
        self.files.insert(path, None);
        Ok(())
    }
    pub(super) fn move_to(
        &mut self,
        from: PathBuf,
        before: &[u8],
        requested: &str,
        content: String,
    ) -> Result<(), PatchError> {
        let (to, missing) = self.location(requested)?;
        if from == to {
            return self.update(requested, content);
        }
        let destination = self.file(&to, !missing.is_empty())?;
        if destination.is_some() && self.read_only.contains(&to) {
            return Err(PatchError::ReadOnlyOverwrite);
        }
        self.parents(missing)?;
        self.steps.push(PatchStep::TextPatchMove {
            from: from.clone(),
            to: to.clone(),
            before_sha256: sha256(before),
            destination_sha256: destination.as_ref().map(|bytes| sha256(bytes)),
            content: content.clone(),
        });
        // The destination takes the source's mode, read-only included.
        if self.read_only.remove(&from) {
            self.read_only.insert(to.clone());
        }
        self.files.insert(from, None);
        self.files.insert(to, Some(content.into_bytes()));
        Ok(())
    }
}

pub(in crate::tools::coding::patch) fn apply(
    root: &Path,
    step: &PatchStep,
    index: usize,
    progress: &mut Progress,
) -> Result<(), PatchError> {
    match step {
        PatchStep::MakeDirectory { path } => {
            recheck_parent(root, path)?;
            std::fs::create_dir(path).map_err(PatchError::io("patch parent creation refused"))
        }
        PatchStep::TextPatchWrite {
            path,
            before_sha256,
            content,
            ..
        } => write(
            root,
            path,
            before_sha256.as_deref(),
            content,
            None,
            index,
            progress,
        ),
        PatchStep::TextPatchMove { .. } => move_effect(root, step, index, progress, |path| {
            std::fs::remove_file(path)
        }),
        PatchStep::Create { .. }
        | PatchStep::Update { .. }
        | PatchStep::MultiUpdate { .. }
        | PatchStep::Delete { .. }
        | PatchStep::Rename { .. } => Err(PatchError::UnexpectedStep {
            executor: "patch executor",
            step: "non-text-patch step",
        }),
    }
}
/// The remove seam lets the failure witness exercise a real destination write.
pub(super) fn move_effect(
    root: &Path,
    step: &PatchStep,
    index: usize,
    progress: &mut Progress,
    remove: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<(), PatchError> {
    let PatchStep::TextPatchMove {
        from,
        to,
        before_sha256,
        destination_sha256,
        content,
    } = step
    else {
        return Err(PatchError::UnexpectedStep {
            executor: "patch move executor",
            step: "non-move step",
        });
    };
    recheck_source(root, from, before_sha256)?;
    let source_mode =
        grapt_tools::local::open_regular(from, std::fs::OpenOptions::new().read(true))
            .and_then(|file| file.metadata())
            .map(|metadata| mode(&metadata))
            .map_err(PatchError::io("patch move source metadata unavailable"))?;
    write(
        root,
        to,
        destination_sha256.as_deref(),
        content,
        Some(source_mode),
        index,
        progress,
    )?;
    progress.written.push(to.clone());
    recheck_source(root, from, before_sha256)
        .and_then(|()| remove(from).map_err(PatchError::Io))
        .map_err(|source| PatchError::MoveSourceRemoval {
            from: from.clone(),
            to: to.clone(),
            source: Box::new(source),
        })
}
fn same_path(left: &Path, right: &Path) -> bool {
    grapt_types::path::same_spelling(&path_text(left), &path_text(right))
}

/// Write one file. A move passes its source's mode; otherwise an existing
/// file keeps its own and a new one takes the default.
fn write(
    root: &Path,
    path: &Path,
    before: Option<&str>,
    content: &str,
    moved_mode: Option<u32>,
    index: usize,
    progress: &mut Progress,
) -> Result<(), PatchError> {
    if let Some(hash) = before {
        recheck_source(root, path, hash)?;
        writable(path)?;
        let content = content.as_bytes();
        let tag = format!("text-patch-{index}");
        let check = || recheck_source(root, path, hash);
        match moved_mode {
            Some(mode) => {
                stage_with_mode(root, path, content, "patch", &tag, mode)?.commit_writable(&check)
            }
            None => atomic_replace(root, path, content, "patch", &tag, &check),
        }
    } else {
        create_observed(root, path, content.as_bytes(), moved_mode, progress).map(|_| ())
    }
}

fn writable(path: &Path) -> Result<(), PatchError> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.permissions().readonly() => Err(PatchError::ReadOnlyOverwrite),
        Ok(_) => Ok(()),
        Err(error) => Err(PatchError::FileIo {
            op: "patch overwrite metadata unreadable",
            source: error,
        }),
    }
}
