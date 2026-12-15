//! Scoped patch checkpoints implement the existing provider/restore protocol.
use super::error::{FileUndoError, LoadError};
use super::manifest::{self, FileState, Manifest};
use super::{StagedWrite, UndoFileWriter, UndoWriteError};
use crate::checkpoint::*;
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_types::*;
use std::path::PathBuf;
use std::sync::Arc;

pub struct Provider<W: UndoFileWriter> {
    artifacts: Arc<FilesystemArtifactStore>,
    root: PathBuf,
    writer: W,
    // Plan and apply run under the product's existing engine mutex. This is
    // used only for the engine's automatically minted rescue capture.
    planned: Option<(WorkspaceCheckpointId, Manifest)>,
}

impl<W: UndoFileWriter> Provider<W> {
    pub fn new(artifacts: Arc<FilesystemArtifactStore>, root: PathBuf, writer: W) -> Self {
        Self {
            artifacts,
            root,
            writer,
            planned: None,
        }
    }
}

impl<W: UndoFileWriter> core::fmt::Debug for Provider<W> {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // Captured hashes and lengths describe secret-bearing before-images.
        formatter
            .debug_struct("PatchCheckpointProvider")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

pub fn lane() -> Result<CheckpointLaneId, ProviderRefusal> {
    CheckpointLaneId::new("patch-files").ok_or(ProviderRefusal::LaneUnknown)
}

impl<W: UndoFileWriter> Provider<W> {
    fn load(&self, checkpoint: &WorkspaceCheckpointId) -> Result<Manifest, LoadError> {
        let manifest = manifest::load(&self.artifacts, checkpoint).map_err(LoadError::Manifest)?;
        if manifest.root != self.root {
            return Err(LoadError::WrongRoot);
        }
        Ok(manifest)
    }

    /// Whether `operation` restores exactly `target`: an undo names it, and
    /// a redo names the undo target whose inverse is byte-for-byte `planned`.
    fn binds(
        &self,
        operation: &CheckpointOperationId,
        target: &WorkspaceCheckpointId,
        planned: &Manifest,
    ) -> Result<bool, ProviderRefusal> {
        let text = operation.as_str();
        if let Some(rest) = text.strip_prefix("undo_") {
            return Ok(rest.strip_prefix(target.as_str()).is_some_and(|slot| {
                slot.is_empty() || slot.strip_prefix('_').is_some_and(later_slot)
            }));
        }
        // A redo always takes a later slot, so its last `_` ends the target.
        let Some((base, slot)) = text
            .strip_prefix("redo_")
            .and_then(|rest| rest.rsplit_once('_'))
        else {
            return Ok(false);
        };
        if !later_slot(slot) {
            return Ok(false);
        }
        let undo = WorkspaceCheckpointId::new(base).ok_or(ProviderRefusal::Conflict)?;
        let inverse = manifest::inverse(self.load(&undo).map_err(LoadError::refusal)?)
            .map_err(|_| ProviderRefusal::Conflict)?;
        let encoded = |manifest: &Manifest| {
            manifest::encoded(manifest).map_err(|_| ProviderRefusal::Conflict)
        };
        Ok(encoded(&inverse)? == encoded(planned)?)
    }

    fn current_matches(&self, files: &[FileState]) -> Result<bool, FileUndoError> {
        for file in files {
            let current = manifest::read_file(&self.root, &file.path)
                .map_err(|error| FileUndoError::ProviderFilesUnreadable(Box::new(error)))?;
            match (&current, &file.hash) {
                (None, None) => {}
                (Some((bytes, mode)), Some(hash))
                    if manifest::hash(bytes) == *hash && *mode == file.mode => {}
                _ => return Ok(false),
            }
        }
        Ok(true)
    }

    fn consequences(manifest: &Manifest) -> Result<RestoreConsequences, ProviderRefusal> {
        let expected = manifest
            .expected
            .as_ref()
            .ok_or(ProviderRefusal::Conflict)?;
        let mut writes = 0;
        let mut deletes = 0;
        let mut bytes = 0;
        for (before, after) in manifest.files.iter().zip(expected) {
            if before.hash == after.hash && before.mode == after.mode {
                continue;
            }
            match &before.content {
                Some(content) => {
                    writes += 1;
                    bytes += content.length();
                }
                None if after.content.is_some() => deletes += 1,
                None => {}
            }
        }
        Ok(RestoreConsequences::new(writes, deletes, bytes))
    }

    fn apply(&self, plan: &SettledRestorePlan) -> Result<(), ApplyError> {
        let manifest = self.load(plan.checkpoint().checkpoint())?;
        let expected = manifest.expected.as_ref().ok_or(FileUndoError::Undo(
            "target has no post-patch preconditions",
        ))?;
        if !self.current_matches(expected)? {
            return Err(FileUndoError::Changed {
                what: "files",
                when: "after the reviewed preview; nothing more was written",
            }
            .into());
        }
        // Verify every before-image before the first filesystem effect.
        let payloads = manifest
            .files
            .iter()
            .map(|file| {
                file.content
                    .as_ref()
                    .map(|reference| {
                        manifest::fetch(&self.artifacts, reference, manifest::MAX_FILE_BYTES)
                    })
                    .transpose()
            })
            .collect::<Result<Vec<_>, _>>()?;
        for (file, bytes) in manifest.files.iter().zip(&payloads) {
            if bytes.as_ref().map(|bytes| manifest::hash(bytes)) != file.hash {
                return Err(FileUndoError::Checkpoint(
                    "before-image hash differs from its receipt",
                )
                .into());
            }
        }
        for (index, ((before, expected), bytes)) in manifest
            .files
            .iter()
            .zip(expected)
            .zip(payloads)
            .enumerate()
        {
            if before.hash == expected.hash && before.mode == expected.mode {
                continue;
            }
            let path = manifest::safe_path(&self.root, &before.path)?;
            let check = || -> Result<(), FileUndoError> {
                if self.current_matches(std::slice::from_ref(expected))? {
                    Ok(())
                } else {
                    Err(FileUndoError::Changed {
                        what: "file",
                        when: "while undo was applying",
                    })
                }
            };
            match bytes {
                Some(bytes) => {
                    if expected.hash.is_none() {
                        check()?;
                        self.writer
                            .create_bytes(&self.root, &path, &bytes, Some(before.mode))?;
                    } else {
                        self.writer.stage_with_mode(
                            StagedWrite {
                                root: &self.root,
                                path: &path,
                                content: &bytes,
                                owner: "undo",
                                tag: plan.operation().as_str(),
                                mode: before.mode,
                            },
                            check,
                        )?;
                    }
                }
                None => {
                    check()?;
                    manifest::safe_path(&self.root, &before.path)?;
                    std::fs::remove_file(&path).map_err(FileUndoError::from)?;
                }
            }
            sync_parent(
                path.parent()
                    .ok_or(FileUndoError::Undo("target has no parent"))?,
            )?;
            #[cfg(feature = "testkit")]
            pause_after_first(&self.root, index)?;
            #[cfg(not(feature = "testkit"))]
            let _ = index;
        }
        Ok(())
    }
}

/// The number of a restore slot after the first: canonical and nonzero.
fn later_slot(digits: &str) -> bool {
    !digits.is_empty()
        && !digits.starts_with('0')
        && digits.bytes().all(|byte| byte.is_ascii_digit())
}

fn sync_parent(parent: &std::path::Path) -> Result<(), FileUndoError> {
    #[cfg(unix)]
    {
        std::fs::File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(FileUndoError::from)
    }
    #[cfg(windows)]
    {
        let _ = parent;
        Ok(()) // File::sync_all is the Windows boundary, as in FileRestoreJournal.
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = parent;
        Err(FileUndoError::Undo(
            "durability is unsupported on this platform",
        ))
    }
}

impl<W: UndoFileWriter> CheckpointProvider for Provider<W> {
    fn contract(&self) -> Result<ProviderContract, CheckpointError> {
        ProviderContract::new(
            CheckpointProviderId::new("native-patch-artifacts")
                .ok_or(CheckpointError::InvalidProviderContract)?,
            CheckpointProviderVersion::new("1").ok_or(CheckpointError::InvalidProviderContract)?,
            vec![ProviderLane::new(
                lane().map_err(CheckpointError::Provider)?,
                true,
                true,
            )],
            RescueSupport::Supported,
        )
    }

    fn capture(
        &mut self,
        operation: &CheckpointOperationId,
        root: &WorktreeIdentity,
        lanes: &[CheckpointLaneId],
    ) -> ProviderCaptureOutcome {
        let captured = (|| -> Result<WorkspaceCheckpointId, FileUndoError> {
            if root.root().as_canonical() != self.root.to_str()
                || lanes != [lane().map_err(FileUndoError::Provider)?]
            {
                return Err(FileUndoError::Checkpoint(
                    "capture has a different root or lane",
                ));
            }
            if let Some(id) = operation
                .as_str()
                .strip_prefix("capture_")
                .and_then(WorkspaceCheckpointId::new)
            {
                let manifest = self
                    .load(&id)
                    .map_err(|error| FileUndoError::Provider(error.refusal()))?;
                if manifest.expected.is_some() || !self.current_matches(&manifest.files)? {
                    return Err(FileUndoError::Changed {
                        what: "files",
                        when: "during checkpoint capture",
                    });
                }
                return Ok(id);
            }
            let (_, target) = self
                .planned
                .as_ref()
                .ok_or(FileUndoError::MissingRescueTarget)?;
            let paths = target
                .files
                .iter()
                .map(|file| file.path.clone())
                .collect::<Vec<_>>();
            let rescue = manifest::capture_files(
                &self.artifacts,
                self.root.clone(),
                target.input.clone(),
                &paths,
            )?;
            manifest::save(&self.artifacts, &rescue)
        })();
        match captured {
            Ok(checkpoint) => ProviderCaptureOutcome::Captured {
                checkpoint,
                lineage: CheckpointLineage::Root,
                fidelity: CheckpointFidelity::Exact,
            },
            Err(_) => ProviderCaptureOutcome::Refused {
                reason: CaptureRefusalReason::ProviderUnavailable,
            },
        }
    }

    fn resolve(&mut self, selector: &CheckpointSelector) -> ProviderResolveOutcome {
        match selector {
            CheckpointSelector::Immutable(reference) => match self.load(reference.checkpoint()) {
                Ok(_) => ProviderResolveOutcome::Resolved {
                    checkpoint: reference.checkpoint().clone(),
                },
                Err(error) => ProviderResolveOutcome::Refused {
                    reason: error.refusal(),
                },
            },
            CheckpointSelector::Head { .. } => ProviderResolveOutcome::Refused {
                reason: ProviderRefusal::HeadUnknown,
            },
        }
    }

    fn inspect(
        &mut self,
        checkpoint: &WorkspaceCheckpointRef,
    ) -> Result<ProviderInspection, ProviderRefusal> {
        self.load(checkpoint.checkpoint())
            .map_err(LoadError::refusal)?;
        Ok(ProviderInspection::new(
            checkpoint.checkpoint().clone(),
            vec![lane()?],
            CheckpointFidelity::Exact,
            CheckpointLineage::Root,
        ))
    }

    fn fork(
        &mut self,
        _: &CheckpointOperationId,
        _: &WorkspaceCheckpointRef,
        _: &CheckpointHeadId,
    ) -> ProviderForkOutcome {
        ProviderForkOutcome::Refused {
            reason: ProviderRefusal::HeadUnknown,
        }
    }

    fn plan_restore(
        &mut self,
        operation: &CheckpointOperationId,
        checkpoint: &WorkspaceCheckpointRef,
        root: &WorktreeIdentity,
        lanes: &[CheckpointLaneId],
    ) -> Result<ProviderPlan, ProviderRefusal> {
        if root.root().as_canonical() != self.root.to_str() || lanes != [lane()?] {
            return Err(ProviderRefusal::WrongRoot);
        }
        let manifest = self
            .load(checkpoint.checkpoint())
            .map_err(LoadError::refusal)?;
        if !self.binds(operation, checkpoint.checkpoint(), &manifest)? {
            return Err(ProviderRefusal::Conflict);
        }
        if !self
            .current_matches(
                manifest
                    .expected
                    .as_ref()
                    .ok_or(ProviderRefusal::Conflict)?,
            )
            .map_err(|_| ProviderRefusal::Unavailable)?
        {
            return Err(ProviderRefusal::PreconditionsChanged);
        }
        let origin = manifest
            .origin
            .as_ref()
            .ok_or(ProviderRefusal::CheckpointUnknown)?;
        if &origin.worktree != root {
            return Err(ProviderRefusal::WrongRoot);
        }
        let captured_baseline = RestorePrecondition::VcsBaseline {
            baseline: origin.baseline.clone(),
        };
        let consequences = Self::consequences(&manifest)?;
        self.planned = Some((checkpoint.checkpoint().clone(), manifest));
        ProviderPlan::new(consequences, Vec::new(), vec![captured_baseline])
            .map_err(|_| ProviderRefusal::Conflict)
    }

    fn observe_preconditions(
        &mut self,
        plan: &SettledRestorePlan,
    ) -> Result<ProviderPreconditionObservation, ProviderRefusal> {
        let (checkpoint, manifest) = self
            .planned
            .as_ref()
            .filter(|(checkpoint, _)| checkpoint == plan.checkpoint().checkpoint())
            .ok_or(ProviderRefusal::Conflict)?;
        if !self
            .current_matches(
                manifest
                    .expected
                    .as_ref()
                    .ok_or(ProviderRefusal::Conflict)?,
            )
            .map_err(|_| ProviderRefusal::Unavailable)?
        {
            return Err(ProviderRefusal::PreconditionsChanged);
        }
        let _ = checkpoint;
        // Caller custody prevents every product writer to this workspace until
        // apply returns. The independent observer checks the VCS baseline.
        ProviderPreconditionObservation::new(plan.preconditions().to_vec())
            .map_err(|_| ProviderRefusal::Conflict)
    }

    fn apply_restore(&mut self, admission: RestoreApplicationAdmission) -> ProviderApplyOutcome {
        let plan = admission.plan();
        match self.apply(plan) {
            Ok(()) => ProviderApplyOutcome::Applied(ProviderApplyReceipt::new(
                plan.operation().clone(),
                plan.consequences().clone(),
            )),
            Err(_) => ProviderApplyOutcome::Interrupted,
        }
    }

    fn inspect_operation(&mut self, operation: &CheckpointOperationId) -> ProviderOperationState {
        // The engine's journal owns successful durable receipts. If a crash
        // occurred after a file effect but before its journal terminal, bytes
        // alone cannot attribute the change to this operation. Quarantine it.
        let _ = operation;
        ProviderOperationState::Ambiguous
    }

    fn reconcile_operation(&mut self, operation: &CheckpointOperationId) -> ProviderOperationState {
        self.inspect_operation(operation)
    }
}

// Hold after an actual file effect, before the engine can settle its journal.
#[cfg(feature = "testkit")]
fn pause_after_first(root: &std::path::Path, index: usize) -> Result<(), FileUndoError> {
    use std::io::Write;
    if index != 0 || std::env::var_os("GRAPT_PU_UNDO_PAUSE") != Some("1".into()) {
        return Ok(());
    }
    let mut marker = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(root.join(".grapt-pu-undo-entered"))?;
    marker
        .write_all(b"first-file-restored\n")
        .and_then(|()| marker.sync_all())?;
    for _ in 0..3_000 {
        if root.join(".grapt-pu-undo-release").try_exists()? {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Err(FileUndoError::Undo("fixture exceeded 3000 polls of 10ms"))
}

#[derive(Debug, thiserror::Error)]
enum ApplyError {
    #[error("{0}")]
    Checkpoint(#[from] FileUndoError),
    #[error("{0}")]
    Load(#[from] LoadError),
    #[error("{0}")]
    Write(#[from] UndoWriteError),
}
