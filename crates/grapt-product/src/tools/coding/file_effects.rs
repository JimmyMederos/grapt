//! Planned ordinary file effects share patch capture and publication primitives.
use super::*;
use patch::PatchError;
use std::collections::BTreeMap;

pub(in crate::tools) struct PreparedFile {
    path: PathBuf,
    content: Vec<u8>,
    output: Vec<u8>,
    check: Check,
}

enum Check {
    Edit {
        requested: String,
        before: Vec<u8>,
    },
    Create {
        requested: String,
        parents: Vec<PathBuf>,
        create_only: bool,
    },
    Overwrite {
        requested: String,
        before: FileSnapshot,
    },
}

impl PreparedFile {
    pub(in crate::tools) fn edit(
        path: PathBuf,
        requested: String,
        before: Vec<u8>,
        content: Vec<u8>,
        output: Vec<u8>,
    ) -> Self {
        Self {
            path,
            content,
            output,
            check: Check::Edit { requested, before },
        }
    }

    fn effective_root<'a>(&'a self, root: &'a Path) -> &'a Path {
        if crate::tools::paths::is_outside_workspace(root, &self.path) {
            self.path.parent().unwrap_or(root)
        } else {
            root
        }
    }

    pub(in crate::tools) fn planned(&self, root: &Path) -> Result<patch::PlannedSteps, PatchError> {
        let base = self.effective_root(root);
        let relative = self
            .path
            .strip_prefix(base)
            .map_err(|_| PatchError::Escaped("file effect"))?;
        Ok(patch::PlannedSteps::single(
            relative.to_path_buf(),
            self.content.clone(),
        ))
    }

    /// A competing creator can win between final verification and the
    /// exclusive open. Preserve all other file errors as originally reported.
    fn create_error(&self, error: PatchError) -> PatchError {
        let guarded = matches!(
            self.check,
            Check::Create {
                create_only: true,
                ..
            }
        );
        match &error {
            PatchError::FileIo { source, .. }
                if guarded && source.kind() == std::io::ErrorKind::AlreadyExists =>
            {
                WriteError::CreateOnly.into()
            }
            _ => error,
        }
    }

    fn verify(&self, root: &Path) -> Result<(), PatchError> {
        match &self.check {
            Check::Edit { requested, before } => {
                if crate::tools::paths::resolve_existing_allowing_external(root, requested, true)?
                    != self.path
                    || grapt_tools::local::read_below(root, &self.path, FILE_EFFECT_MAX_BYTES)?
                        != *before
                {
                    return Err(PatchError::Changed {
                        what: "edit target",
                        when: "before replacement; reread the file",
                    });
                }
            }
            Check::Create {
                requested,
                parents,
                create_only,
            } => {
                if create_target(root, requested, *create_only, parents)? != self.path {
                    return Err(PatchError::Changed {
                        what: "write target",
                        when: "after authorization",
                    });
                }
            }
            Check::Overwrite { requested, before } => {
                overwrite_still_approved(root, requested, &self.path, before)?;
            }
        }
        Ok(())
    }

    pub(in crate::tools) fn run_bytes(self, root: &Path) -> Result<Vec<u8>, PatchError> {
        self.run(root, None)?.output
    }

    pub(in crate::tools) fn run(
        self,
        root: &Path,
        expected_modes: Option<&BTreeMap<PathBuf, u32>>,
    ) -> Result<patch::FileExecution, PatchError> {
        let base = self.effective_root(root).to_path_buf();
        let relative = self
            .path
            .strip_prefix(&base)
            .map_err(|_| PatchError::Escaped("file effect"))?
            .to_path_buf();
        let mut progress = patch::Progress::default();
        let mut given_mode = None;
        let mut created = Vec::new();
        let output = (|| {
            self.verify(root)?;
            if let Check::Create { parents, .. } = &self.check {
                for directory in parents {
                    if patch::create_parent(root, directory)? {
                        created.push(
                            directory
                                .strip_prefix(root)
                                .unwrap_or(directory)
                                .to_path_buf(),
                        );
                    }
                }
            }
            let create = matches!(self.check, Check::Create { .. });
            let mode = if create {
                None
            } else {
                Some(patch::mode(
                    &std::fs::symlink_metadata(&self.path).map_err(PatchError::Io)?,
                ))
            };
            if let (Some(modes), Some(mode)) = (expected_modes, mode) {
                if modes.get(&relative) != Some(&mode) {
                    return Err(PatchError::Changed {
                        what: "file mode",
                        when: "after automatic capture",
                    });
                }
            }
            let verify = || {
                self.verify(root)?;
                if let Some(mode) = mode {
                    let current = std::fs::symlink_metadata(&self.path).map_err(PatchError::Io)?;
                    if patch::mode(&current) != mode {
                        return Err(PatchError::Changed {
                            what: "file mode",
                            when: "before replacement",
                        });
                    }
                }
                Ok(())
            };
            given_mode = if create {
                verify()?;
                Some(
                    patch::create_observed(&base, &self.path, &self.content, None, &mut progress)
                        .map_err(|error| self.create_error(error))?,
                )
            } else {
                let owner = if matches!(self.check, Check::Edit { .. }) {
                    "edit"
                } else {
                    "write"
                };
                patch::atomic_replace(&base, &self.path, &self.content, owner, owner, &verify)?;
                mode
            };
            Ok(self.output)
        })()
        .map_err(|source| {
            // A concurrent writer may already rely on a new directory.
            // Report only our own creations instead of unlinking by name.
            if created.is_empty() {
                source
            } else {
                PatchError::CreatedParents {
                    paths: created,
                    source: Box::new(source),
                }
            }
        });
        let complete = output.is_ok();
        Ok(patch::FileExecution {
            output,
            applied: if complete {
                vec![relative.clone()]
            } else {
                Vec::new()
            },
            applied_modes: given_mode
                .map(|mode| (relative, mode))
                .into_iter()
                .collect(),
            applied_steps: usize::from(complete),
            partial: Vec::new(),
            uncertain: progress.uncertain,
        })
    }
}

/// Bind the authorized target and create intent before preparing any bytes.
pub(super) fn prepare_write_target(
    root: &Path,
    input: &BoundedToolInput,
    create_only: bool,
) -> Result<(CodingTarget, PathBuf), CodingError> {
    let args: WriteArguments = decode_tool_input(input)?;
    match write_target(root, args.path.as_str())? {
        WriteTarget::New(path, parents) => Ok((
            CodingTarget::Write {
                path: path.clone(),
                parents,
                create_only,
            },
            path,
        )),
        WriteTarget::Existing(_) if create_only => Err(WriteError::CreateOnly.into()),
        WriteTarget::Existing(path) => {
            let (before, _) = snapshot(root, &path)?;
            Ok((
                CodingTarget::Overwrite {
                    path: path.clone(),
                    before,
                },
                path,
            ))
        }
    }
}

pub(in crate::tools) fn prepare_write(
    root: &Path,
    target: &CodingTarget,
    input: &BoundedToolInput,
) -> Result<PreparedFile, PatchError> {
    let args: WriteArguments = patch::decode(input)?;
    let (path, check, output) = match target {
        CodingTarget::Write {
            path: expected,
            parents,
            create_only,
        } => {
            let path = create_target(root, args.path.as_str(), *create_only, parents)?;
            if path != *expected {
                return Err(PatchError::Changed {
                    what: "write target",
                    when: "after authorization",
                });
            }
            let output = patch::encode_output(&serde_json::json!({
                "path": args.path.as_str(),
                "bytes": args.content.len(),
                "sha256": patch::sha256(args.content.as_bytes()),
                "created": true,
            }))?;
            (
                path,
                Check::Create {
                    parents: parents.clone(),
                    create_only: *create_only,
                    requested: args.path.as_str().to_owned(),
                },
                output,
            )
        }
        CodingTarget::Overwrite { path, before } => {
            let old = overwrite_still_approved(root, args.path.as_str(), path, before)?;
            let file = match std::str::from_utf8(&old) {
                Ok(old) => edit_file_metadata(args.path.as_str(), old, old, &args.content)
                    .ok_or(PatchError::EditMetadata)?,
                Err(_) => serde_json::json!({"type":"update","relativePath":args.path.as_str(),
                    "filePath":args.path.as_str(),"patch":"","additions":null,"deletions":null,
                    "countsAvailable":false,"patchOmitted":true,"omittedReason":"binary content replaced; no diff"}),
            };
            let output = patch::encode_output(&serde_json::json!({
                "path": args.path.as_str(),
                "bytes": args.content.len(),
                "sha256": patch::sha256(args.content.as_bytes()),
                "created": false,
                "overwritten": true,
                "beforeBytes": old.len(),
                "files": [file],
            }))?;
            (
                path.clone(),
                Check::Overwrite {
                    requested: args.path.as_str().to_owned(),
                    before: before.clone(),
                },
                output,
            )
        }
        _ => {
            return Err(PatchError::UnexpectedStep {
                executor: "file effect",
                step: "non-write target",
            })
        }
    };
    Ok(PreparedFile {
        path,
        content: args.content.into_bytes(),
        output,
        check,
    })
}

pub(in crate::tools) fn edit_file_metadata(
    path: &str,
    before: &str,
    old: &str,
    new: &str,
) -> Option<serde_json::Value> {
    // run_edit proves at least one old-text match and replaces every one it
    // writes; a single hunk from the first to the last occurrence describes it.
    let start = before.find(old)?;
    let end = before.rfind(old)? + old.len();
    let line_start = before[..start].rfind('\n').map_or(0, |index| index + 1);
    let line_end = before[end..]
        .find('\n')
        .map_or(before.len(), |index| end + index + 1);
    let removed = &before[line_start..line_end];
    let added = format!(
        "{}{}{}",
        &before[line_start..start],
        before[start..end].replace(old, new),
        &before[end..line_end]
    );
    let first_line = before[..line_start]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count()
        + 1;
    let deletions = removed.lines().count();
    let additions = added.lines().count();
    // A display diff is bounded independently of the governed file effect.
    // Its absence is explicit; the durable edit result still names the file.
    let omitted = removed.len().saturating_add(added.len()) > 16 * 1024;
    let mut patch = String::new();
    if !omitted {
        patch = format!(
            "--- {path}\n+++ {path}\n@@ -{first_line},{deletions} +{first_line},{additions} @@\n"
        );
        for (sign, value) in [('-', removed), ('+', added.as_str())] {
            for line in value.split_inclusive('\n') {
                patch.push(sign);
                patch.push_str(line);
                if !line.ends_with('\n') {
                    patch.push_str("\n\\ No newline at end of file\n");
                }
            }
        }
    }
    Some(
        serde_json::json!({"type":"update","relativePath":path,"filePath":path,
        "patch":patch,"additions":additions,"deletions":deletions,"patchOmitted":omitted}),
    )
}

/// Resolve the deepest existing prefix before planning any directories. An
/// absent suffix must pass the same metadata checks as an existing path.
pub(super) fn workspace_parent(
    root: &Path,
    relative: &Path,
) -> Result<(PathBuf, Vec<PathBuf>), WriteError> {
    let parent = relative.parent().ok_or(WriteError::MissingParent)?;
    if paths::is_protected_write(relative) || paths::profile_path(relative) {
        return Err(WriteError::ProtectedMetadata);
    }
    let mut prefix = PathBuf::new();
    let mut suffix = parent.components().peekable();
    while let Some(part) = suffix.peek() {
        let next = prefix.join(part);
        match std::fs::symlink_metadata(root.join(&next)) {
            Ok(meta) if is_link(&meta) => return Err(PathWalkError::Linked(next).into()),
            Ok(meta) if !meta.is_dir() => return Err(WriteError::ParentNotDirectory),
            Ok(_) => prefix = next,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(source) => return Err(PathWalkError::Unreadable { path: next, source }.into()),
        }
        suffix.next();
    }
    let mut current = resolve_existing_typed(
        root,
        prefix.to_str().ok_or(WriteError::ParentNotUtf8)?,
        true,
    )?;
    let mut missing = Vec::new();
    for part in suffix {
        if missing.len() == MAX_NEW_DIRECTORIES {
            return Err(WriteError::TooManyParents);
        }
        current.push(part);
        missing.push(current.clone());
    }
    Ok((current, missing))
}
