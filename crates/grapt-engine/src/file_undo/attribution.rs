//! Select only files supported by committed applied-operation receipts.
// Upstream source, copyright and MIT license: see THIRD_PARTY_NOTICES.md.
// Original commit: 042d0832f5f3a73eaa039a58a7d565776f6d4290.
// Modified by Grapt: retain the earliest before-image and exact latest
// postcondition, refuse gaps, and leave conversation history unchanged.
use super::error::FileUndoError;
use super::manifest::{self, FileState, Manifest};
use super::origin::Origin;
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_types::{MessageId, WorkspaceCheckpointId};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct AppliedPatch {
    pub input: MessageId,
    pub before: Option<WorkspaceCheckpointId>,
    pub after: Option<WorkspaceCheckpointId>,
    pub origin: Option<Origin>,
    pub applied: Vec<PathBuf>,
    pub complete: bool,
    pub unavailable: Option<String>,
}

impl AppliedPatch {
    pub fn encode(&self) -> Result<Value, FileUndoError> {
        Ok(
            json!({"origin":self.origin.as_ref().map(Origin::encode).transpose()?,"version":1,"input":self.input.as_str(),"before":self.before.as_ref().map(WorkspaceCheckpointId::as_str),"after":self.after.as_ref().map(WorkspaceCheckpointId::as_str),"applied":self.applied,"complete":self.complete,"unavailable":self.unavailable}),
        )
    }

    pub fn decode(value: &Value) -> Result<Self, FileUndoError> {
        let object = value
            .as_object()
            .filter(|object| object.len() == 8)
            .ok_or(FileUndoError::Invalid("applied patch receipt"))?;
        if object.get("version").and_then(Value::as_u64) != Some(1) {
            return Err(FileUndoError::Unsupported("patch receipt version"));
        }
        let id = |key: &str| {
            object
                .get(key)
                .and_then(Value::as_str)
                .filter(|value| value.len() <= 512)
                .ok_or(FileUndoError::Invalid("patch receipt identity"))
        };
        let input = id("input")?.parse::<MessageId>()?;
        let checkpoint = |key: &str| -> Result<Option<WorkspaceCheckpointId>, FileUndoError> {
            match object.get(key) {
                Some(Value::Null) => Ok(None),
                Some(Value::String(value)) if value.len() <= 256 => {
                    WorkspaceCheckpointId::new(value)
                        .map(Some)
                        .ok_or(FileUndoError::Invalid("checkpoint identity"))
                }
                _ => Err(FileUndoError::Invalid("checkpoint reference")),
            }
        };
        let before = checkpoint("before")?;
        let after = checkpoint("after")?;
        let origin = match object.get("origin") {
            Some(Value::Null) => None,
            Some(value) => Some(Origin::decode(value)?),
            None => return Err(FileUndoError::PatchReceipt("origin is missing")),
        };
        let unavailable = match object.get("unavailable") {
            Some(Value::Null) if before.is_some() && after.is_some() && origin.is_some() => None,
            Some(Value::String(reason))
                if !reason.is_empty()
                    && reason.len() <= 1024
                    && before.is_none()
                    && after.is_none()
                    && origin.is_none() =>
            {
                Some(reason.clone())
            }
            _ => return Err(FileUndoError::Invalid("checkpoint availability")),
        };
        let complete = object
            .get("complete")
            .and_then(Value::as_bool)
            .ok_or(FileUndoError::InvalidCompleteness)?;
        let rows = object
            .get("applied")
            .and_then(Value::as_array)
            .filter(|rows| rows.len() <= manifest::MAX_FILES)
            .ok_or(FileUndoError::AppliedPatch("path bound exceeded"))?;
        let mut applied = Vec::with_capacity(rows.len());
        for row in rows {
            let path = PathBuf::from(
                row.as_str()
                    .filter(|path| path.len() <= 4096)
                    .ok_or(FileUndoError::Invalid("applied patch path"))?,
            );
            if applied.last().is_some_and(|last| last >= &path) {
                return Err(FileUndoError::AppliedPatch(
                    "paths are duplicated or unsorted",
                ));
            }
            applied.push(path);
        }
        if applied.is_empty() && complete && unavailable.is_none() {
            return Err(FileUndoError::CompletedReceiptWithoutPaths);
        }
        Ok(Self {
            input,
            before,
            after,
            origin,
            applied,
            complete,
            unavailable,
        })
    }
}

#[derive(Debug)]
pub struct UndoSelection {
    pub input: MessageId,
    pub target: WorkspaceCheckpointId,
    pub paths: Vec<PathBuf>,
    pub incomplete_patches: usize,
}

pub fn select(
    store: &FilesystemArtifactStore,
    root: &Path,
    input: &MessageId,
    receipts: &[AppliedPatch],
) -> Result<UndoSelection, FileUndoError> {
    let (target, incomplete_patches) = target(store, root, input, receipts)?;
    Ok(UndoSelection {
        input: input.clone(),
        target: manifest::save(store, &target)?,
        paths: target.files.into_iter().map(|file| file.path).collect(),
        incomplete_patches,
    })
}

/// Every manifest an undo or redo of the turn these receipts record may have
/// stored: each restore's target, and the rescue taken before it. No row names
/// them. None is stored here. A turn that cannot be undone never had any.
pub fn derived(
    store: &FilesystemArtifactStore,
    input: &MessageId,
    receipts: &[AppliedPatch],
) -> Result<Vec<String>, FileUndoError> {
    let before = receipts.iter().find_map(|receipt| receipt.before.as_ref());
    let Some(before) = before else {
        return Ok(Vec::new());
    };
    let root = manifest::load(store, before)?.root;
    let (undo, _) = target(store, &root, input, receipts)?;
    let redo = manifest::inverse(undo.clone())?;
    let rescue = |target: &Manifest| Manifest {
        root: target.root.clone(),
        input: target.input.clone(),
        origin: None,
        files: target.expected.clone().unwrap_or_default(),
        expected: None,
    };
    [rescue(&undo), rescue(&redo), undo, redo]
        .iter()
        .map(|manifest| manifest::identity(store, manifest))
        .collect()
}

/// The manifest an undo of these receipts restores, and how many of them
/// were left incomplete.
fn target(
    store: &FilesystemArtifactStore,
    root: &Path,
    input: &MessageId,
    receipts: &[AppliedPatch],
) -> Result<(Manifest, usize), FileUndoError> {
    if receipts.is_empty() || receipts.len() > 128 {
        return Err(FileUndoError::FileUndo("requires 1–128 recorded patches"));
    }
    let mut files: BTreeMap<PathBuf, (FileState, FileState)> = BTreeMap::new();
    let mut incomplete_patches = 0;
    let mut origin = None;
    for receipt in receipts {
        if &receipt.input != input {
            return Err(FileUndoError::ForeignPrompt);
        }
        if let Some(reason) = &receipt.unavailable {
            return Err(FileUndoError::UnavailableReceipt(reason.clone()));
        }
        let captured_origin = receipt
            .origin
            .as_ref()
            .ok_or(FileUndoError::PatchReceipt("has no capture origin"))?;
        if origin.as_ref().is_some_and(|held| held != captured_origin) {
            return Err(FileUndoError::CaptureOriginChanged);
        }
        origin = Some(captured_origin.clone());
        let before = manifest::load(
            store,
            receipt
                .before
                .as_ref()
                .ok_or(FileUndoError::Missing("before-image"))?,
        )?;
        let after = manifest::load(
            store,
            receipt
                .after
                .as_ref()
                .ok_or(FileUndoError::Missing("postcondition"))?,
        )?;
        if before.root != root
            || after.root != root
            || &before.input != input
            || &after.input != input
            || before.expected.is_some()
            || after.expected.is_some()
            || before.origin.is_some()
            || after.origin.is_some()
        {
            return Err(FileUndoError::ForeignCheckpointCoordinates);
        }
        if !receipt.complete {
            incomplete_patches += 1;
        }
        for path in &receipt.applied {
            merge_applied_path(&mut files, path, &before.files, &after.files)?;
        }
    }
    files.retain(|_, (before, after)| before.hash != after.hash || before.mode != after.mode);
    if files.is_empty() {
        return Err(FileUndoError::NoNetPatchChanges);
    }
    let (before, after): (Vec<_>, Vec<_>) = files.into_values().unzip();
    let target = Manifest {
        root: root.to_path_buf(),
        input: input.clone(),
        origin,
        files: before,
        expected: Some(after),
    };
    Ok((target, incomplete_patches))
}

fn merge_applied_path(
    files: &mut BTreeMap<PathBuf, (FileState, FileState)>,
    path: &Path,
    before_files: &[FileState],
    after_files: &[FileState],
) -> Result<(), FileUndoError> {
    manifest::validate_relative(path)?;
    let before = before_files
        .iter()
        .find(|file| file.path == path)
        .ok_or(FileUndoError::Missing("applied path before-image"))?;
    let after = after_files
        .iter()
        .find(|file| file.path == path)
        .ok_or(FileUndoError::Missing("applied path postcondition"))?;
    match files.get_mut(path) {
        Some((_, held)) => {
            if held.hash != before.hash || held.mode != before.mode {
                return Err(FileUndoError::DiscontinuousPatchImages);
            }
            *held = after.clone();
        }
        None => {
            if files.len() == manifest::MAX_FILES {
                return Err(FileUndoError::TurnBound("32-file"));
            }
            files.insert(path.to_path_buf(), (before.clone(), after.clone()));
        }
    }
    Ok(())
}
