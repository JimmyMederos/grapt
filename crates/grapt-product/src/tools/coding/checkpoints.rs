//! Per-prompt file capture and undo through the existing checkpoint owner.
mod owner;
pub(crate) mod receipts;

use grapt_engine::file_undo::{self, FileUndoError};

pub(crate) use owner::{Direction, RestoreFailure, Workspace};

use super::patch;
use crate::application::read_projection::blocking;
use crate::tools::mcp_call::EffectFailure;
use grapt_session::inbox::InboxGateway;
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_types::{
    ClockAuthority, IdAuthority, MessageId, SessionId, ToolCallId, ToolFailureReason,
};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::SemaphorePermit;

// Serialize the synchronous mutation/receipt interval across runtime workers.
// Formatting awaits always finish before this owner is acquired.
static FILE_PUBLICATION: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

pub(in crate::tools) struct FileContext<'a> {
    pub service: &'a Path,
    pub artifacts: &'a Arc<FilesystemArtifactStore>,
    pub gateway: &'a InboxGateway,
    pub clock: Arc<dyn ClockAuthority + Send + Sync>,
    pub ids: Arc<dyn IdAuthority + Send + Sync>,
    pub session: &'a SessionId,
    pub input: &'a MessageId,
    pub call: &'a ToolCallId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::tools) enum UndoUnavailableReason {
    EphemeralSession,
    ExternalFile,
}

impl UndoUnavailableReason {
    fn message(self) -> &'static str {
        match self {
            Self::EphemeralSession => {
                "ephemeral session: automatic checkpoints and file undo are disabled"
            }
            Self::ExternalFile => {
                "outside workspace: automatic checkpoints and file undo are disabled"
            }
        }
    }
}

/// Mark a completed intentional file effect without opening a checkpoint owner,
/// storing before-images, recording a patch receipt, or opening a disk journal.
/// Ephemeral callers cannot offer file undo, even during the current process.
pub(in crate::tools) fn without_undo(output: Vec<u8>) -> Result<Vec<u8>, EffectFailure> {
    without_undo_with(output, UndoUnavailableReason::EphemeralSession)
}

/// Mark a completed intentional file effect outside the workspace root where
/// workspace checkpoints and file undo cannot track the target.
pub(in crate::tools) fn without_undo_external(output: Vec<u8>) -> Result<Vec<u8>, EffectFailure> {
    without_undo_with(output, UndoUnavailableReason::ExternalFile)
}

fn without_undo_with(
    output: Vec<u8>,
    reason: UndoUnavailableReason,
) -> Result<Vec<u8>, EffectFailure> {
    let annotate = || -> Result<Vec<u8>, FileUndoError> {
        let mut value: serde_json::Value = serde_json::from_slice(&output)?;
        value
            .as_object_mut()
            .ok_or(FileUndoError::OutputNotObject)?
            .insert("undoUnavailable".into(), reason.message().into());
        serde_json::to_vec(&value).map_err(FileUndoError::from)
    };
    annotate()
        .map_err(|source| match reason {
            UndoUnavailableReason::EphemeralSession => {
                CheckpointCompletionError::EphemeralAnnotation(source)
            }
            UndoUnavailableReason::ExternalFile => {
                CheckpointCompletionError::ExternalAnnotation(source)
            }
        })
        .map_err(file_effect_unknown)
}

#[derive(Debug, thiserror::Error)]
enum CheckpointCompletionError {
    #[error("File effect completed, but its undo-unavailable annotation failed: {0}. Inspect files before retrying; file undo is unavailable in ephemeral sessions.")]
    EphemeralAnnotation(#[source] FileUndoError),
    #[error("File effect completed, but its undo-unavailable annotation failed: {0}. Inspect files before retrying; file undo is unavailable outside the workspace.")]
    ExternalAnnotation(#[source] FileUndoError),
    #[error("File effects may have applied, but their original receipt could not commit: {0}. Inspect files before continuing.")]
    ReceiptCommit(#[source] FileUndoError),
}

fn file_effect_unknown(error: impl std::error::Error + Send + Sync + 'static) -> EffectFailure {
    EffectFailure::from_source(ToolFailureReason::EffectUnknown, error)
}

#[cfg(test)]
mod undo_reason_tests {
    use super::*;

    #[test]
    fn without_undo_distinguishes_external_files_from_ephemeral_sessions() -> Result<(), String> {
        let ephemeral: serde_json::Value = serde_json::from_slice(
            &without_undo(br#"{"ok":true}"#.to_vec()).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        assert!(ephemeral["undoUnavailable"]
            .as_str()
            .is_some_and(|s| s.contains("ephemeral session")));

        let external: serde_json::Value = serde_json::from_slice(
            &without_undo_external(br#"{"ok":true}"#.to_vec()).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        let text = external["undoUnavailable"].as_str().unwrap_or_default();
        assert!(text.contains("outside workspace"));
        assert!(!text.contains("ephemeral session"));
        Ok(())
    }
}

#[cfg(test)]
pub(in crate::tools) async fn run(
    context: FileContext<'_>,
    root: &Path,
    plan: &patch::PatchPlan,
    input: &grapt_runtime::BoundedToolInput,
) -> Result<Vec<u8>, EffectFailure> {
    let planned = patch::planned_files(root, plan, input)?;
    run_planned(context, root, &planned, |modes| {
        patch::run_observed(root, plan, input, modes)
    })
    .await
}

#[cfg(test)]
pub(in crate::tools) async fn run_file(
    context: FileContext<'_>,
    root: &Path,
    file: super::file_effects::PreparedFile,
) -> Result<Vec<u8>, EffectFailure> {
    let planned = file.planned(root)?;
    run_planned(context, root, &planned, |modes| file.run(root, modes)).await
}

#[cfg(test)]
async fn run_planned(
    context: FileContext<'_>,
    root: &Path,
    planned: &patch::PlannedSteps,
    effect: impl FnOnce(
        Option<&std::collections::BTreeMap<std::path::PathBuf, u32>>,
    ) -> Result<patch::FileExecution, patch::PatchError>,
) -> Result<Vec<u8>, EffectFailure> {
    let publication = reserve_publication().await?;
    let captured = capture(&context, root, planned)?;
    let modes = captured.as_ref().ok().map(|(_, _, _, _, modes)| modes);
    let execution = effect(modes)?;
    finish(
        context,
        planned,
        execution,
        captured,
        &std::collections::BTreeMap::new(),
        publication,
    )
    .await
}

/// Run `effect` under the publication owner, let `settle` rewrite what it
/// wrote before the receipt commits, and hand back the receipt beside
/// whatever `settle` observed. A failure before the effect ran is the outer error.
pub(in crate::tools) async fn publish<T>(
    context: Option<FileContext<'_>>,
    root: &Path,
    planned: &patch::PlannedSteps,
    effect: impl FnOnce(
        Option<&std::collections::BTreeMap<std::path::PathBuf, u32>>,
    ) -> Result<patch::FileExecution, patch::PatchError>,
    settle: impl FnOnce(
        &mut patch::FileExecution,
    ) -> (std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>, T),
) -> Result<(Result<Vec<u8>, EffectFailure>, T), EffectFailure> {
    let publication = reserve_publication().await?;
    // Run in place, not on a detached task: once a write starts, no
    // interrupt may drop this future and its publication permit before it ends.
    let (captured, execution, (formatted, observed)) = blocking(|| {
        let captured = context
            .as_ref()
            .map(|context| capture(context, root, planned))
            .transpose()?;
        let modes = captured
            .as_ref()
            .and_then(|result| result.as_ref().ok())
            .map(|(_, _, _, _, modes)| modes);
        let mut execution = effect(modes)?;
        let settled = settle(&mut execution);
        Ok::<_, EffectFailure>((captured, execution, settled))
    })?;
    let result = match (context, captured) {
        (Some(context), Some(captured)) => {
            finish(
                context,
                planned,
                execution,
                captured,
                &formatted,
                publication,
            )
            .await
        }
        _ => execution.output.map_err(EffectFailure::from),
    };
    Ok((result, observed))
}

async fn reserve_publication() -> Result<SemaphorePermit<'static>, EffectFailure> {
    FILE_PUBLICATION.acquire().await.map_err(|_| {
        EffectFailure::from(
            "file publication owner is unavailable; restart the service before retrying".to_owned(),
        )
    })
}

type Capture = Result<
    (
        grapt_types::WorkspaceCheckpointId,
        file_undo::Manifest,
        file_undo::Manifest,
        file_undo::Origin,
        std::collections::BTreeMap<std::path::PathBuf, u32>,
    ),
    FileUndoError,
>;

fn capture(
    context: &FileContext<'_>,
    root: &Path,
    planned: &patch::PlannedSteps,
) -> Result<Capture, EffectFailure> {
    grapt_store::event::session_patch::PatchReceiptFact::validate_coordinates(
        context.session,
        context.input,
        context.call,
    )
    .map_err(|error| {
        EffectFailure::from(format!(
            "File effect refused before changing files: {error}"
        ))
    })?;
    // All postimages were derived before capture, never sampled after effects.
    let paths = planned.paths();
    let captured = (|| -> Result<_, FileUndoError> {
        let workspace = Workspace::open(
            context.service,
            root,
            Arc::clone(context.artifacts),
            Arc::clone(&context.clock),
            Arc::clone(&context.ids),
        )?;
        let (reference, origin) = workspace.capture(context.input, &paths)?;
        let before = file_undo::load_manifest(context.artifacts, reference.checkpoint())?;
        if !before.files.iter().map(|file| &file.path).eq(&paths) {
            return Err(FileUndoError::CapturePathMismatch);
        }
        let after = postcondition(
            context.artifacts,
            &before,
            &planned.postimages(usize::MAX, &[]),
        )?;
        // Prove the largest original receipt and this call's restore target
        // fit before effects. Actual created-file modes need at most two extra
        // decimal digits each; a partial receipt's false adds one byte.
        let target = file_undo::Manifest {
            root: before.root.clone(),
            input: before.input.clone(),
            origin: Some(origin.clone()),
            files: before.files.clone(),
            expected: Some(after.files.clone()),
        };
        let reserve = (2 * after.files.len()) as u64;
        if (file_undo::encode_manifest(&target)?.len() as u64).saturating_add(reserve)
            > file_undo::MAX_MANIFEST_BYTES
        {
            return Err(FileUndoError::FileUndo(
                "target exceeds its manifest byte bound",
            ));
        }
        let maximum = file_undo::AppliedPatch {
            input: context.input.clone(),
            before: Some(reference.checkpoint().clone()),
            after: Some(reference.checkpoint().clone()),
            origin: Some(origin.clone()),
            applied: paths.clone(),
            complete: true,
            unavailable: None,
        };
        if (serde_json::to_vec(&maximum.encode()?)?.len() as u64).saturating_add(1)
            > grapt_store::event::session_patch::MAX_RECEIPT_BYTES
        {
            return Err(FileUndoError::OriginalReceiptBound);
        }
        // Recheck the complete capture immediately before entering the effect.
        for file in &before.files {
            let current = file_undo::read_file(root, &file.path)?;
            if current
                .as_ref()
                .map(|(bytes, _)| file_undo::hash_bytes(bytes))
                != file.hash
                || current.as_ref().map_or(0, |(_, mode)| *mode) != file.mode
            {
                return Err(FileUndoError::Changed {
                    what: "files",
                    when: "during automatic file capture",
                });
            }
        }
        let modes = before
            .files
            .iter()
            .map(|file| (file.path.clone(), file.mode))
            .collect::<std::collections::BTreeMap<_, _>>();
        Ok((reference.checkpoint().clone(), before, after, origin, modes))
    })();
    Ok(captured)
}

async fn finish(
    context: FileContext<'_>,
    planned: &patch::PlannedSteps,
    execution: patch::FileExecution,
    captured: Capture,
    formatted: &std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>,
    publication: SemaphorePermit<'static>,
) -> Result<Vec<u8>, EffectFailure> {
    let complete = execution.output.is_ok();
    let undo = blocking(|| restore_target(&context, planned, &execution, captured, formatted));
    let (before, after, origin, unavailable) = match undo {
        Ok((before, after, origin)) => (Some(before), Some(after), Some(origin), None),
        Err(error) => (None, None, None, Some(bounded_reason(&error))),
    };
    let receipt = file_undo::AppliedPatch {
        input: context.input.clone(),
        before,
        after,
        origin,
        applied: if unavailable.is_none() {
            execution.applied
        } else {
            Vec::new()
        },
        complete,
        unavailable,
    };
    // The original receipt commits before any plugin presentation hook runs.
    receipts::record(&context, &receipt, publication)
        .await
        .map_err(CheckpointCompletionError::ReceiptCommit)
        .map_err(file_effect_unknown)?;
    let output = execution.output.map_err(EffectFailure::from)?;
    match receipt.unavailable {
        Some(reason) => {
            let mut value: serde_json::Value =
                serde_json::from_slice(&output).map_err(file_effect_unknown)?;
            value["undoUnavailable"] = reason.into();
            serde_json::to_vec(&value).map_err(file_effect_unknown)
        }
        None => Ok(output),
    }
}

/// The checkpoint an undo of this effect restores, saved beside the state its
/// applied steps left.
fn restore_target(
    context: &FileContext<'_>,
    planned: &patch::PlannedSteps,
    execution: &patch::FileExecution,
    captured: Capture,
    formatted: &std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>,
) -> Result<
    (
        grapt_types::WorkspaceCheckpointId,
        grapt_types::WorkspaceCheckpointId,
        file_undo::Origin,
    ),
    FileUndoError,
> {
    let (reference, before, after, origin, _) = captured?;
    // A partial patch's restore target is what its applied steps wrote.
    let after = if execution.output.is_ok() {
        after
    } else if execution.uncertain {
        return Err(FileUndoError::PartialCreateUncertain);
    } else {
        postcondition(
            context.artifacts,
            &before,
            &planned.postimages(execution.applied_steps, &execution.partial),
        )?
    };
    let replacements = formatted
        .iter()
        .map(|(path, bytes)| (path.as_path(), Some(bytes.as_slice())))
        .collect();
    let mut after = postcondition(context.artifacts, &after, &replacements)?;
    for file in &mut after.files {
        if let Some(mode) = execution.applied_modes.get(&file.path) {
            file.mode = *mode;
        }
    }
    let after = file_undo::save_manifest(context.artifacts, &after)?;
    Ok((reference, after, origin))
}

fn bounded_reason(reason: &FileUndoError) -> String {
    reason.to_string().chars().take(256).collect()
}

/// The capture's files with each planned postimage; untouched files keep
/// their before-image.
fn postcondition(
    artifacts: &FilesystemArtifactStore,
    before: &file_undo::Manifest,
    images: &std::collections::BTreeMap<&Path, Option<&[u8]>>,
) -> Result<file_undo::Manifest, FileUndoError> {
    let mut after = before.clone();
    for file in &mut after.files {
        match images.get(file.path.as_path()) {
            None => {}
            Some(None) => {
                file.content = None;
                file.hash = None;
                file.mode = 0;
            }
            Some(Some(bytes)) => {
                file.content = Some(file_undo::capture_artifact(
                    artifacts,
                    bytes,
                    file_undo::MAX_FILE_BYTES,
                )?);
                file.hash = Some(file_undo::hash_bytes(bytes));
            }
        }
    }
    Ok(after)
}

#[cfg(test)]
mod boundary_tests;
#[cfg(test)]
mod uncertain_tests;
