//! Original patch effects and planned postimages, before presentation hooks.
use super::*;
use std::collections::BTreeMap;

pub(in crate::tools) struct PlannedFile {
    pub path: PathBuf,
    pub content: Option<Vec<u8>>,
}

pub(in crate::tools) struct FileExecution {
    pub output: Result<Vec<u8>, PatchError>,
    pub applied: Vec<PathBuf>,
    pub applied_modes: BTreeMap<PathBuf, u32>,
    pub applied_steps: usize,
    /// Files the failing step had already given their planned bytes.
    pub partial: Vec<PathBuf>,
    /// The failing step created a file whose bytes may be incomplete.
    pub uncertain: bool,
}

/// Each step's file postimages in plan order; directory steps have none.
pub(in crate::tools) struct PlannedSteps(Vec<Vec<PlannedFile>>);

impl PlannedSteps {
    pub(in crate::tools) fn single(path: PathBuf, content: Vec<u8>) -> Self {
        Self(vec![vec![PlannedFile {
            path,
            content: Some(content),
        }]])
    }

    /// Every file any step touches, sorted and unique.
    pub(in crate::tools) fn paths(&self) -> Vec<PathBuf> {
        self.0
            .iter()
            .flatten()
            .map(|file| file.path.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// Each file's bytes after the first `count` steps, from the last of those
    /// steps that touched it, plus the `partial` files the next step had
    /// already written. Text patches may touch one path more than once.
    pub(in crate::tools) fn postimages(
        &self,
        count: usize,
        partial: &[PathBuf],
    ) -> BTreeMap<&Path, Option<&[u8]>> {
        let mut files = BTreeMap::new();
        for file in self.0.iter().take(count).flatten() {
            files.insert(file.path.as_path(), file.content.as_deref());
        }
        for file in self.0.get(count).into_iter().flatten() {
            if partial.contains(&file.path) {
                files.insert(file.path.as_path(), file.content.as_deref());
            }
        }
        files
    }
}

/// Read the authorized sources before the first effect. Postimage bytes are
/// derived from the patch, never attributed by sampling the filesystem later.
pub(in crate::tools) fn planned_files(
    root: &Path,
    expected: &PatchPlan,
    input: &BoundedToolInput,
) -> Result<PlannedSteps, PatchError> {
    let fresh = replan(root, expected, input)?;
    planned_images(root, &fresh)
}

pub(super) fn planned_images(root: &Path, fresh: &PatchPlan) -> Result<PlannedSteps, PatchError> {
    let file = |path: &Path, content: Option<Vec<u8>>| {
        path.strip_prefix(root)
            .map(|path| PlannedFile {
                path: path.to_path_buf(),
                content,
            })
            .map_err(|_| PatchError::Escaped("patch"))
    };
    let mut steps = Vec::with_capacity(fresh.0.len());
    for step in &fresh.0 {
        steps.push(match step {
            PatchStep::MakeDirectory { .. } => Vec::new(),
            PatchStep::Create { path, content }
            | PatchStep::TextPatchWrite { path, content, .. } => {
                vec![file(path, Some(content.as_bytes().to_vec()))?]
            }
            PatchStep::Update {
                path,
                before_sha256,
                old_text,
                new_text,
            } => vec![file(
                path,
                Some(edited_content(root, path, before_sha256, old_text, new_text)?.into_bytes()),
            )?],
            PatchStep::MultiUpdate {
                path,
                before_sha256,
                updates,
            } => vec![file(
                path,
                Some(edited_multi_content(root, path, before_sha256, updates)?.into_bytes()),
            )?],
            PatchStep::Delete { path, .. } => vec![file(path, None)?],
            PatchStep::TextPatchMove {
                from, to, content, ..
            } => vec![
                file(from, None)?,
                file(to, Some(content.as_bytes().to_vec()))?,
            ],
            PatchStep::Rename {
                from,
                to,
                before_sha256,
            } => {
                let bytes = grapt_tools::local::read_below(root, from, FILE_EFFECT_MAX_BYTES)?;
                if !sha256(&bytes).eq_ignore_ascii_case(before_sha256) {
                    return Err(PatchError::Changed {
                        what: "rename source",
                        when: "before capture",
                    });
                }
                vec![file(from, None)?, file(to, Some(bytes))?]
            }
        });
    }
    Ok(PlannedSteps(steps))
}

pub(in crate::tools) fn run_observed(
    root: &Path,
    expected: &PatchPlan,
    input: &BoundedToolInput,
    expected_modes: Option<&BTreeMap<PathBuf, u32>>,
) -> Result<FileExecution, PatchError> {
    let fresh = replan(root, expected, input)?;
    let mut observation = Observation::new(root);
    let output = run_steps(root, &fresh, |root, step, index| {
        if let Some(modes) = expected_modes {
            observation.check_source_modes(step, modes)?;
        }
        let mut progress = Progress::default();
        let given = match observed_effect(root, step, index, &mut progress) {
            Ok(given) => given,
            Err(error) => {
                observation.record_failure(&progress)?;
                return Err(error);
            }
        };
        observation.record_success(step, given)
    });
    Ok(observation.finish(output))
}

/// The files and modes an observed run has applied so far, relative to the
/// workspace root.
struct Observation<'a> {
    root: &'a Path,
    applied: BTreeSet<PathBuf>,
    applied_modes: BTreeMap<PathBuf, u32>,
    applied_steps: usize,
    partial: Vec<PathBuf>,
    uncertain: bool,
}

impl<'a> Observation<'a> {
    fn new(root: &'a Path) -> Self {
        Self {
            root,
            applied: BTreeSet::new(),
            applied_modes: BTreeMap::new(),
            applied_steps: 0,
            partial: Vec::new(),
            uncertain: false,
        }
    }

    fn relative(&self, path: &Path) -> Result<PathBuf, PatchError> {
        path.strip_prefix(self.root)
            .map(Path::to_path_buf)
            .map_err(|_| PatchError::Escaped("patch"))
    }

    /// A file's first touch meets its captured mode; a later text hunk
    /// meets the mode this patch's previous step left.
    fn check_source_modes(
        &self,
        step: &PatchStep,
        modes: &BTreeMap<PathBuf, u32>,
    ) -> Result<(), PatchError> {
        for source in mode_sources(step) {
            let path = self.relative(source)?;
            let expected = if self.applied.contains(&path) {
                self.applied_modes.get(&path)
            } else {
                modes.get(&path)
            }
            .ok_or(PatchError::CaptureModeMissing)?;
            let metadata = std::fs::symlink_metadata(source).map_err(PatchError::Io)?;
            if !metadata.is_file() || is_link(&metadata) || mode(&metadata) != *expected {
                return Err(PatchError::Changed {
                    what: "patch source mode",
                    when: "after automatic capture",
                });
            }
        }
        Ok(())
    }

    /// Record the files a failing step had already given their planned bytes.
    fn record_failure(&mut self, progress: &Progress) -> Result<(), PatchError> {
        self.uncertain = progress.uncertain;
        for path in &progress.written {
            let path_mode = written_mode(path)?;
            let path = self.relative(path)?;
            self.applied.insert(path.clone());
            self.applied_modes.insert(path.clone(), path_mode);
            self.partial.push(path);
        }
        Ok(())
    }

    /// Record a completed step's destination modes and touched paths.
    fn record_success(&mut self, step: &PatchStep, given: Option<u32>) -> Result<(), PatchError> {
        match step {
            PatchStep::Create { path, .. } => {
                self.applied_modes.insert(
                    self.relative(path)?,
                    given.ok_or(PatchError::ModeUnreported("create"))?,
                );
            }
            PatchStep::Rename { from, to, .. } => {
                self.applied_modes.remove(&self.relative(from)?);
                self.applied_modes.insert(
                    self.relative(to)?,
                    given.ok_or(PatchError::ModeUnreported("rename"))?,
                );
            }
            PatchStep::TextPatchWrite { path, .. } => {
                self.applied_modes
                    .insert(self.relative(path)?, written_mode(path)?);
            }
            PatchStep::TextPatchMove { from, to, .. } => {
                self.applied_modes.remove(&self.relative(from)?);
                self.applied_modes
                    .insert(self.relative(to)?, written_mode(to)?);
            }
            PatchStep::Delete { path, .. } => {
                self.applied_modes.remove(&self.relative(path)?);
            }
            PatchStep::Update { .. }
            | PatchStep::MultiUpdate { .. }
            | PatchStep::MakeDirectory { .. } => {}
        }
        if !matches!(step, PatchStep::MakeDirectory { .. }) {
            for path in step.paths() {
                self.applied.insert(self.relative(path)?);
            }
        }
        self.applied_steps += 1;
        Ok(())
    }

    fn finish(self, output: Result<Vec<u8>, PatchError>) -> FileExecution {
        FileExecution {
            output,
            applied: self.applied.into_iter().collect(),
            applied_modes: self.applied_modes,
            applied_steps: self.applied_steps,
            partial: self.partial,
            uncertain: self.uncertain,
        }
    }
}

/// The existing files whose mode a step must find unchanged before it runs.
fn mode_sources(step: &PatchStep) -> Vec<&PathBuf> {
    match step {
        PatchStep::Create { .. }
        | PatchStep::MakeDirectory { .. }
        | PatchStep::TextPatchWrite {
            before_sha256: None,
            ..
        } => Vec::new(),
        PatchStep::Update { path, .. }
        | PatchStep::MultiUpdate { path, .. }
        | PatchStep::Delete { path, .. }
        | PatchStep::TextPatchWrite { path, .. } => vec![path],
        PatchStep::Rename { from, .. } => vec![from],
        PatchStep::TextPatchMove {
            from,
            to,
            destination_sha256,
            ..
        } => match destination_sha256 {
            Some(_) => vec![from, to],
            None => vec![from],
        },
    }
}

fn written_mode(path: &Path) -> Result<u32, PatchError> {
    std::fs::symlink_metadata(path)
        .map(|metadata| mode(&metadata))
        .map_err(PatchError::io("patched file metadata unavailable"))
}

/// Apply one step. Create and rename report the mode they gave their
/// destination.
fn observed_effect(
    root: &Path,
    step: &PatchStep,
    index: usize,
    progress: &mut Progress,
) -> Result<Option<u32>, PatchError> {
    match step {
        PatchStep::Create { path, content } => {
            create_observed(root, path, content.as_bytes(), None, progress).map(Some)
        }
        PatchStep::Rename { from, .. } => std::fs::metadata(from)
            .map_err(PatchError::Io)
            .and_then(|source| apply(root, step, index, progress).map(|()| Some(mode(&source)))),
        _ => apply(root, step, index, progress).map(|()| None),
    }
}
