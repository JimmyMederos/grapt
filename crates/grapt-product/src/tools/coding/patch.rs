//! One governed multi-file effect with full preflight and truthful partial receipts.

mod display;
pub(in crate::tools) use display::metadata as diff_metadata;
mod multi_hunk;
mod receipt;
mod staging;
pub(in crate::tools::coding) use multi_hunk::mode;
pub(in crate::tools) use multi_hunk::FileEndings;
use multi_hunk::{
    edited_content, edited_multi_content, finalize_update_groups, recheck_parent, recheck_source,
    set_mode, PendingStep, UpdateGroup,
};
pub(in crate::tools) use receipt::{planned_files, run_observed};
pub(in crate::tools) use receipt::{FileExecution, PlannedSteps};
pub(in crate::tools::coding) use staging::create_observed;
#[cfg(test)]
pub(in crate::tools) use staging::stage;
pub(in crate::tools) use staging::{atomic_replace, create_bytes, open_stage, stage_with_mode};

use std::collections::BTreeSet;
mod error;
pub(in crate::tools) use error::PatchError;

use super::*;

pub(in crate::tools) mod apply_patch;

pub(in crate::tools) const PATCH_DESCRIPTION: &str = "Apply 1–16 ordered create/update/delete/rename operations after preflight. Updates need a unique old_text anchor. Update/delete/rename need read SHA-256. Partial failure names applied operations; stale retries refuse.";

tool_arguments! {
    pub(in crate::tools) struct PatchArguments => PATCH_TOOL {
        required operations: PatchOperations,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(in crate::tools) struct PatchOperations(Vec<PatchOperation>);

impl<'de> Deserialize<'de> for PatchOperations {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let operations = Vec::<PatchOperation>::deserialize(deserializer)?;
        if operations.is_empty() || operations.len() > 16 {
            return Err(D::Error::custom("patch requires 1–16 operations"));
        }
        Ok(Self(operations))
    }
}

impl PatchOperations {
    pub(in crate::tools) fn into_paths(self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        for operation in self.0 {
            match operation {
                PatchOperation::Create { path, .. }
                | PatchOperation::Update { path, .. }
                | PatchOperation::Delete { path, .. } => paths.push(path.into()),
                PatchOperation::Rename { from, to, .. } => {
                    paths.push(from.into());
                    paths.push(to.into());
                }
            }
        }
        paths
    }
}

impl ProviderFieldSchema for PatchOperations {
    fn provider_schema() -> serde_json::Value {
        serde_json::json!({
            "type":"array", "minItems":1, "maxItems":16,
            "items":{"oneOf":[
                {"type":"object","additionalProperties":false,"properties":{"op":{"const":"create"},"path":{"type":"string"},"content":{"type":"string"}},"required":["op","path","content"]},
                {"type":"object","additionalProperties":false,"properties":{"op":{"const":"update"},"path":{"type":"string"},"before_sha256":{"type":"string"},"old_text":{"type":"string","minLength":1},"new_text":{"type":"string"}},"required":["op","path","before_sha256","old_text","new_text"]},
                {"type":"object","additionalProperties":false,"properties":{"op":{"const":"delete"},"path":{"type":"string"},"before_sha256":{"type":"string"}},"required":["op","path","before_sha256"]},
                {"type":"object","additionalProperties":false,"properties":{"op":{"const":"rename"},"from":{"type":"string"},"to":{"type":"string"},"before_sha256":{"type":"string"}},"required":["op","from","to","before_sha256"]}
            ]}
        })
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
enum PatchOperation {
    Create {
        path: String,
        content: String,
    },
    Update {
        path: String,
        before_sha256: String,
        old_text: String,
        new_text: String,
    },
    Delete {
        path: String,
        before_sha256: String,
    },
    Rename {
        from: String,
        to: String,
        before_sha256: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tools) struct PatchPlan(Vec<PatchStep>, InputFormat);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputFormat {
    Operations,
    TextPatch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PatchStep {
    /// Text patch writes and moves bind every overwrite to its captured snapshot.
    TextPatchWrite {
        path: PathBuf,
        before_sha256: Option<String>,
        overwrite: bool,
        content: String,
    },
    TextPatchMove {
        from: PathBuf,
        to: PathBuf,
        before_sha256: String,
        destination_sha256: Option<String>,
        content: String,
    },
    MakeDirectory {
        path: PathBuf,
    },
    Create {
        path: PathBuf,
        content: String,
    },
    Update {
        path: PathBuf,
        before_sha256: String,
        old_text: String,
        new_text: String,
    },
    /// Several non-overlapping `update` operations on one file, sharing one
    /// `before_sha256` against the original content. Applied as one write.
    MultiUpdate {
        path: PathBuf,
        before_sha256: String,
        updates: Vec<(String, String)>,
    },
    Delete {
        path: PathBuf,
        before_sha256: String,
    },
    Rename {
        from: PathBuf,
        to: PathBuf,
        before_sha256: String,
    },
}

impl PatchPlan {
    pub(in crate::tools) fn consequences(&self) -> Vec<grapt_permission::PermissionConsequence> {
        let mut consequences = Vec::new();
        for step in &self.0 {
            let (action, paths): (&str, Vec<&Path>) = match step {
                PatchStep::Create { path, .. } | PatchStep::MakeDirectory { path } => {
                    ("fs.create", vec![path])
                }
                PatchStep::Update { path, .. } | PatchStep::MultiUpdate { path, .. } => {
                    ("fs.modify", vec![path])
                }
                PatchStep::TextPatchWrite {
                    path,
                    before_sha256,
                    overwrite,
                    ..
                } => (
                    if *overwrite {
                        "fs.overwrite"
                    } else if before_sha256.is_some() {
                        "fs.modify"
                    } else {
                        "fs.create"
                    },
                    vec![path],
                ),
                PatchStep::TextPatchMove {
                    from,
                    to,
                    before_sha256,
                    destination_sha256,
                    content,
                } => {
                    for (action, path) in [
                        ("fs.move", from),
                        ("fs.move", to),
                        (
                            if destination_sha256.is_some() {
                                "fs.overwrite"
                            } else {
                                "fs.create"
                            },
                            to,
                        ),
                    ] {
                        consequences.push(grapt_permission::PermissionConsequence {
                            action: action.into(),
                            resource: path_text(path),
                        });
                    }
                    if sha256(content.as_bytes()) != *before_sha256 {
                        consequences.push(grapt_permission::PermissionConsequence {
                            action: "fs.modify".into(),
                            resource: path_text(from),
                        });
                    }
                    continue;
                }
                PatchStep::Delete { path, .. } => ("fs.delete", vec![path]),
                PatchStep::Rename { from, to, .. } => ("fs.move", vec![from, to]),
            };
            consequences.extend(paths.into_iter().map(|path| {
                grapt_permission::PermissionConsequence {
                    action: action.to_owned(),
                    resource: path_text(path),
                }
            }));
        }
        consequences
    }
}

pub(super) fn prepare(root: &Path, input: &BoundedToolInput) -> Result<PreparedEffect, PatchError> {
    let plan = plan(root, input)?;
    Ok(prepare_plan(root, plan))
}

fn prepare_plan(root: &Path, plan: PatchPlan) -> PreparedEffect {
    let mut paths = Vec::new();
    for step in &plan.0 {
        match step {
            PatchStep::Create { path, .. }
            | PatchStep::Update { path, .. }
            | PatchStep::MultiUpdate { path, .. }
            | PatchStep::TextPatchWrite { path, .. }
            | PatchStep::MakeDirectory { path }
            | PatchStep::Delete { path, .. } => paths.push(path.clone()),
            PatchStep::Rename { from, to, .. } | PatchStep::TextPatchMove { from, to, .. } => {
                paths.push(from.clone());
                paths.push(to.clone());
            }
        }
    }
    let resource = paths
        .iter()
        .map(|path| path_text(path))
        .collect::<Vec<_>>()
        .join(", ");
    PreparedEffect {
        target: EffectTarget::Coding(CodingTarget::Patch(plan)),
        capability: paths::planned_write_capability(root, paths.iter()),
        action: PATCH_TOOL.to_owned(),
        resource,
    }
}

/// Claim every path a non-update step touches, refusing any already claimed
/// by an earlier step or an update group (including a step's own two paths).
fn claim_paths(
    occupied: &mut BTreeSet<PathBuf>,
    groups: &std::collections::BTreeMap<PathBuf, usize>,
    step: &PatchStep,
    index: usize,
) -> Result<(), PatchError> {
    for path in step.paths() {
        if occupied.contains(path) || groups.contains_key(path) {
            return Err(PatchError::RepeatedPath {
                index: index + 1,
                path: (*path).clone(),
            });
        }
    }
    for path in step.paths() {
        occupied.insert((*path).clone());
    }
    Ok(())
}

fn plan(root: &Path, input: &BoundedToolInput) -> Result<PatchPlan, PatchError> {
    let args: PatchArguments = decode(input)?;
    let mut occupied = BTreeSet::new();
    let mut groups: Vec<UpdateGroup> = Vec::new();
    let mut group_by_path: std::collections::BTreeMap<PathBuf, usize> =
        std::collections::BTreeMap::new();
    let mut pending = Vec::new();
    // Only a contiguous run of updates to one path may coalesce: any other
    // operation closes the run, so a later update to the same path is a
    // repeated path rather than a reordered hunk.
    let mut open_group: Option<usize> = None;
    for (index, operation) in args.operations.0.into_iter().enumerate() {
        match operation {
            PatchOperation::Update {
                path,
                before_sha256,
                old_text,
                new_text,
            } => {
                let target = source(root, &path, &before_sha256)?;
                if occupied.contains(&target) {
                    return Err(PatchError::RepeatedPath {
                        index: index + 1,
                        path: target,
                    });
                }
                let group_index = match group_by_path.get(&target) {
                    Some(&group) if open_group == Some(group) => {
                        if !groups[group]
                            .before_sha256
                            .eq_ignore_ascii_case(&before_sha256)
                        {
                            return Err(PatchError::RepeatedPath {
                                index: index + 1,
                                path: target,
                            });
                        }
                        groups[group].hunks.push((old_text, new_text));
                        group
                    }
                    Some(_) => {
                        return Err(PatchError::RepeatedPath {
                            index: index + 1,
                            path: target,
                        });
                    }
                    None => {
                        let group = groups.len();
                        group_by_path.insert(target.clone(), group);
                        groups.push(UpdateGroup {
                            path: target,
                            before_sha256,
                            hunks: vec![(old_text, new_text)],
                        });
                        group
                    }
                };
                open_group = Some(group_index);
                pending.push(PendingStep::Update(group_index));
            }
            PatchOperation::Create { path, content } => {
                let step = PatchStep::Create {
                    path: destination(root, &path)?,
                    content,
                };
                claim_paths(&mut occupied, &group_by_path, &step, index)?;
                open_group = None;
                pending.push(PendingStep::Step(step));
            }
            PatchOperation::Delete {
                path,
                before_sha256,
            } => {
                let step = PatchStep::Delete {
                    path: source(root, &path, &before_sha256)?,
                    before_sha256,
                };
                claim_paths(&mut occupied, &group_by_path, &step, index)?;
                open_group = None;
                pending.push(PendingStep::Step(step));
            }
            PatchOperation::Rename {
                from,
                to,
                before_sha256,
            } => {
                let step = PatchStep::Rename {
                    from: source(root, &from, &before_sha256)?,
                    to: destination(root, &to)?,
                    before_sha256,
                };
                claim_paths(&mut occupied, &group_by_path, &step, index)?;
                open_group = None;
                pending.push(PendingStep::Step(step));
            }
        }
    }
    Ok(PatchPlan(
        finalize_update_groups(root, groups, pending)?,
        InputFormat::Operations,
    ))
}

impl PatchStep {
    fn paths(&self) -> Vec<&PathBuf> {
        match self {
            Self::Create { path, .. }
            | Self::Update { path, .. }
            | Self::MultiUpdate { path, .. }
            | Self::TextPatchWrite { path, .. }
            | Self::MakeDirectory { path }
            | Self::Delete { path, .. } => {
                vec![path]
            }
            Self::Rename { from, to, .. } | Self::TextPatchMove { from, to, .. } => vec![from, to],
        }
    }

    fn label(&self, root: &Path) -> String {
        self.paths()
            .iter()
            .filter_map(|path| path.strip_prefix(root).ok())
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(" -> ")
    }
}

/// Shared workspace directory creation. A concurrent creator is harmless
/// only if the resulting component is itself a real directory. Return true
/// only for a directory created by this call, for partial-effect reporting.
pub(super) fn create_parent(root: &Path, path: &Path) -> Result<bool, PatchError> {
    recheck_parent(root, path)?;
    match std::fs::create_dir(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let meta = std::fs::symlink_metadata(path)?;
            if meta.is_dir() && !is_link(&meta) {
                Ok(false)
            } else {
                Err(PatchError::Changed {
                    what: "parent directory",
                    when: "after authorization",
                })
            }
        }
        Err(error) => Err(PatchError::io("parent directory creation refused")(error)),
    }
}

fn destination(root: &Path, requested: &str) -> Result<PathBuf, PatchError> {
    if requested.len() > 256 {
        return Err(PatchError::Exceeds {
            what: "patch path",
            bound: "256 bytes",
        });
    }
    // Operations-based patches cannot plan new parent directories. This
    // is a preflight requirement, distinct from a stale write approval.
    match write_target(root, requested)? {
        WriteTarget::New(path, missing) => match missing.into_iter().next() {
            Some(parent) => Err(PatchError::MissingParent(parent)),
            None => Ok(path),
        },
        WriteTarget::Existing(_) => Err(WriteError::TargetExists.into()),
    }
}

pub(super) fn source(root: &Path, requested: &str, expected: &str) -> Result<PathBuf, PatchError> {
    if requested.len() > 256 {
        return Err(PatchError::Exceeds {
            what: "patch path",
            bound: "256 bytes",
        });
    }
    if expected.len() != 64 || !expected.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(PatchError::InvalidBeforeHash);
    }
    let (path, bytes) = source_content(root, requested)?;
    let actual = sha256(&bytes);
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(PatchError::StaleHash {
            requested: requested.into(),
            expected: expected.into(),
            actual,
        });
    }
    Ok(path)
}

fn source_content(root: &Path, requested: &str) -> Result<(PathBuf, Vec<u8>), PatchError> {
    if requested.len() > 256 {
        return Err(PatchError::Exceeds {
            what: "patch path",
            bound: "256 bytes",
        });
    }
    let relative = relative_path(root, requested)?;
    grapt_tools::local::reject_links(root, relative)?;
    let path = crate::tools::paths::resolve_existing_typed(root, requested, true)?;
    let metadata = std::fs::symlink_metadata(&path)
        .map_err(PatchError::io("patch source metadata unavailable"))?;
    if !metadata.is_file() || is_link(&metadata) {
        return Err(PatchError::MustBeRegular("patch source"));
    }
    if metadata.len() > FILE_EFFECT_MAX_BYTES {
        return Err(PatchError::ByteBound("patch source file"));
    }
    let bytes = grapt_tools::local::read_below(root, &path, FILE_EFFECT_MAX_BYTES)
        .map_err(PatchError::read("patch source"))?;
    if bytes.len() as u64 > FILE_EFFECT_MAX_BYTES {
        return Err(PatchError::ByteBound("patch source file"));
    }
    Ok((path, bytes))
}

pub(in crate::tools) fn sha256(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(super) fn run(
    root: &Path,
    expected: &PatchPlan,
    input: &BoundedToolInput,
) -> Result<Vec<u8>, PatchError> {
    run_steps(
        root,
        &replan(root, expected, input)?,
        |root, step, index| apply(root, step, index, &mut Progress::default()),
    )
}

/// Repeat the entire preflight after permission. No operation starts if a
/// source changed or a destination appeared while the approval was pending.
fn replan(
    root: &Path,
    expected: &PatchPlan,
    input: &BoundedToolInput,
) -> Result<PatchPlan, PatchError> {
    let fresh = match expected.1 {
        InputFormat::Operations => plan(root, input)?,
        InputFormat::TextPatch => apply_patch::plan(root, input)?,
    };
    if &fresh != expected {
        return Err(PatchError::Changed {
            what: "patch plan",
            when: "after authorization",
        });
    }
    Ok(fresh)
}

fn run_steps(
    root: &Path,
    fresh: &PatchPlan,
    mut effect: impl FnMut(&Path, &PatchStep, usize) -> Result<(), PatchError>,
) -> Result<Vec<u8>, PatchError> {
    let display = display::prepare(root, fresh);
    // Postimage hashes derive from the approved plan before any effect runs;
    // after an effect the preimage hashes no longer match. They are added
    // beside (never instead of) the full display diffs in the stored receipt.
    let planned = receipt::planned_images(root, fresh).ok();
    let postimages = planned
        .as_ref()
        .map(|planned| planned.postimages(usize::MAX, &[]));
    let mut applied = Vec::new();
    // A coalesced multi-hunk step stands for several submitted operations;
    // track the 1-based operation number so failure indices name the
    // caller's operation, not the coalesced step.
    let mut operation = 1usize;
    for (index, step) in fresh.0.iter().enumerate() {
        #[cfg(feature = "loopback-provider-testkit")]
        interruption_barrier(root, index)?;
        let label = step.label(root);
        let count = match step {
            PatchStep::MultiUpdate { updates, .. } => updates.len(),
            _ => 1,
        };
        if let Err(error) = effect(root, step, index) {
            let recovery = match fresh.1 {
                InputFormat::Operations => "Inspect files and read hashes before a new patch; unchanged retry refuses stale/occupied paths",
                InputFormat::TextPatch => "Inspect files before retrying; a new patch may overwrite completed additions",
            };
            return Err(PatchError::Partial {
                index: operation,
                label,
                source: Box::new(error),
                applied,
                recovery,
            });
        }
        for _ in 0..count {
            applied.push(label.clone());
        }
        operation += count;
    }
    let mut output = serde_json::json!({"applied":applied,"complete":true});
    match display {
        Ok(mut files) => {
            if let Some(postimages) = &postimages {
                for file in &mut files {
                    let relative = file
                        .get("relativePath")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned);
                    let hash = relative.as_deref().and_then(|relative| {
                        postimages
                            .iter()
                            .find(|(path, _)| path_text(path) == relative)
                            .and_then(|(_, bytes)| *bytes)
                            .map(sha256)
                    });
                    if let (Some(hash), Some(object)) = (hash, file.as_object_mut()) {
                        object.insert("sha256".into(), serde_json::Value::String(hash));
                    }
                }
            }
            output["files"] = files.into();
        }
        Err(reason) => {
            output["diffUnavailable"] = reason
                .to_string()
                .chars()
                .take(256)
                .collect::<String>()
                .into()
        }
    }
    encode_output(&output)
}

// Feature-gated process fixture: hold operation two only after operation one
// has returned. The real runner's effects-started and recovery owner stay in use.
#[cfg(feature = "loopback-provider-testkit")]
fn interruption_barrier(root: &Path, index: usize) -> Result<(), PatchError> {
    use std::io::Write;
    if index != 1 || std::env::var_os("GRAPT_NT_PATCH_INTERRUPTION") != Some("1".into()) {
        return Ok(());
    }
    let mut marker = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(root.join(".grapt-nt-patch-entered"))
        .map_err(PatchError::io("patch fixture marker unavailable"))?;
    marker
        .write_all(b"first-operation-applied\n")
        .and_then(|()| marker.sync_all())
        .map_err(PatchError::io("patch fixture marker write failed"))?;
    for _ in 0..3_000 {
        if root
            .join(".grapt-nt-patch-release")
            .try_exists()
            .map_err(PatchError::io("patch fixture release unavailable"))?
        {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Err(PatchError::FixturePollsExhausted)
}

#[cfg(test)]
pub(super) fn fail_after_first_for_test(
    root: &Path,
    input: &BoundedToolInput,
) -> Result<Vec<u8>, PatchError> {
    let fresh = plan(root, input)?;
    run_steps(root, &fresh, |root, step, index| {
        if index == 1 {
            Err(PatchError::InjectedStepFailure)
        } else {
            apply(root, step, index, &mut Progress::default())
        }
    })
}

#[cfg(test)]
thread_local! {
    /// Fails the next create right after it opens its file, before any bytes.
    pub(in crate::tools::coding) static CREATE_WRITE_FAULT: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn injected_create_fault() -> Result<(), PatchError> {
    if CREATE_WRITE_FAULT.with(|fault| fault.replace(false)) {
        return Err(PatchError::InjectedCreateWriteFailure);
    }
    Ok(())
}

/// What a failing step had already done to the workspace.
#[derive(Default)]
pub(in crate::tools::coding) struct Progress {
    /// Files already holding this step's planned bytes.
    pub written: Vec<PathBuf>,
    /// A file was created but its bytes may be incomplete.
    pub uncertain: bool,
}

fn apply(
    root: &Path,
    step: &PatchStep,
    index: usize,
    progress: &mut Progress,
) -> Result<(), PatchError> {
    match step {
        PatchStep::TextPatchWrite { .. }
        | PatchStep::TextPatchMove { .. }
        | PatchStep::MakeDirectory { .. } => {
            apply_patch::filesystem::apply(root, step, index, progress)
        }
        PatchStep::Create { path, content } => {
            create_observed(root, path, content.as_bytes(), None, progress).map(|_| ())
        }
        PatchStep::Update {
            path,
            before_sha256,
            old_text,
            new_text,
        } => {
            recheck_source(root, path, before_sha256)?;
            let content = edited_content(root, path, before_sha256, old_text, new_text)?;
            atomic_replace(
                root,
                path,
                content.as_bytes(),
                "patch",
                &format!("nt-{index}"),
                &|| recheck_source(root, path, before_sha256),
            )
        }
        PatchStep::MultiUpdate {
            path,
            before_sha256,
            updates,
        } => {
            recheck_source(root, path, before_sha256)?;
            let content = edited_multi_content(root, path, before_sha256, updates)?;
            atomic_replace(
                root,
                path,
                content.as_bytes(),
                "patch",
                &format!("nt-{index}"),
                &|| recheck_source(root, path, before_sha256),
            )
        }
        PatchStep::Delete {
            path,
            before_sha256,
        } => {
            recheck_source(root, path, before_sha256)?;
            std::fs::remove_file(path).map_err(PatchError::io("delete failed"))
        }
        PatchStep::Rename {
            from,
            to,
            before_sha256,
        } => {
            recheck_source(root, from, before_sha256)?;
            recheck_parent(root, to)?;
            // hard_link is create-new: unlike std::fs::rename on Unix it
            // cannot overwrite a destination that appears after preflight.
            // A crash or failed remove may leave both names; the next run
            // refuses the occupied destination and surfaces that state.
            std::fs::hard_link(from, to)
                .map_err(PatchError::io("rename destination creation failed"))?;
            progress.written.push(to.clone());
            std::fs::remove_file(from).map_err(PatchError::io(
                "rename source removal failed; both names may exist",
            ))
        }
    }
}

pub(super) fn decode<T: for<'de> Deserialize<'de>>(
    input: &BoundedToolInput,
) -> Result<T, PatchError> {
    serde_json::from_slice(input.as_bytes()).map_err(PatchError::InvalidInput)
}

pub(super) fn encode_output(value: &serde_json::Value) -> Result<Vec<u8>, PatchError> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > OUTPUT_BYTES {
        return Err(PatchError::ByteBound("coding output"));
    }
    Ok(bytes)
}
