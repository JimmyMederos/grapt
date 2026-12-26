//! Optional formatting of planned edit bytes before synchronous live publication.
//! Commands see disposable copies; only verified replacements enter the receipt.
mod process;
use grapt_extensions::tool_config::formatting as config;
mod receipts;
use super::*;
use crate::application::read_projection::blocking;
use coding::patch::{FileExecution, PlannedSteps};
pub(super) use config::Settings;
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(super) struct Context<'a> {
    pub root: &'a Path,
    pub service: &'a Path,
    pub credentials: &'a [String],
    pub settings: Result<Settings, config::SettingsError>,
    pub cancellation: &'a ToolCancellation,
    pub process_owner: Option<(&'a Arc<TerminalRegistry>, &'a SessionId)>,
}

pub(super) struct Prepared {
    originals: receipts::Originals,
    outputs: BTreeMap<PathBuf, (config::Name, Vec<u8>)>,
    feedback: Vec<Value>,
}

impl Context<'_> {
    pub(super) async fn prepare(self, planned: &PlannedSteps) -> Prepared {
        let originals = blocking(|| self.preimages(planned));
        let mut prepared = Prepared {
            originals,
            outputs: BTreeMap::new(),
            feedback: Vec::new(),
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let mut attempts = 0;
        match &self.settings {
            Err(reason) => prepared.feedback.push(json!({"error":reason.to_string()})),
            Ok(settings) => {
                'files: for (relative, content) in planned.postimages(usize::MAX, &[]) {
                    let Some(before) = content else { continue };
                    for (name, entry) in &settings.0 {
                        if entry.disabled || !matches_extension(relative, entry) {
                            continue;
                        }
                        if attempts == 32
                            || tokio::time::Instant::now() >= deadline
                            || self.cancellation.cancelled_by().is_some()
                        {
                            prepared.feedback.push(json!({"error":"formatting stopped at cancellation or the 32-command/30-second call bound; remaining edit bytes retained"}));
                            break 'files;
                        }
                        attempts += 1;
                        let result =
                            process::format(&self, relative, before, entry, deadline).await;
                        match result {
                            Ok(after) => {
                                prepared
                                    .outputs
                                    .insert(relative.to_path_buf(), (name.clone(), after));
                                break;
                            }
                            Err(reason) => prepared.feedback.push(
                                json!({"path":relative,"formatter":name.as_str(),"error":reason.to_string()}),
                            ),
                        }
                    }
                }
            }
        }
        prepared
    }
}

impl Prepared {
    /// No await separates live mutation, formatter publication and its receipt.
    pub(super) fn apply(
        mut self,
        root: &Path,
        planned: &PlannedSteps,
        execution: &mut FileExecution,
    ) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut images = BTreeMap::new();
        if execution.output.is_err() {
            return images;
        }
        let edited = planned.postimages(usize::MAX, &[]);
        let mut diff_budget = 48 * 1024;
        for (relative, (name, after)) in self.outputs {
            let result = edited
                .get(relative.as_path())
                .and_then(|bytes| *bytes)
                .ok_or(PublicationError::MissingPlannedPostimage)
                .and_then(|before| publish(root, &relative, before, &after));
            match result {
                Ok(()) => {
                    let mut file =
                        receipts::metadata(&relative, self.originals.get(&relative), &after);
                    let size = file.to_string().len();
                    if size > diff_budget {
                        file = json!({"relativePath":relative,"patchOmitted":true,"countsAvailable":false,"diff":null,"omittedReason":"formatter diff feedback byte bound"});
                    } else {
                        diff_budget -= size;
                    }
                    if let Some(object) = file.as_object_mut() {
                        object.insert("sha256".into(), coding::patch::sha256(&after).into());
                    }
                    self.feedback.push(json!({"path":relative,"formatter":name.as_str(),"formatted":true,"changed":edited.get(relative.as_path()).and_then(|bytes| *bytes) != Some(after.as_slice()),"file":file}));
                    images.insert(relative, after);
                }
                Err(reason) => self.feedback.push(
                    json!({"path":relative,"formatter":name.as_str(),"error":reason.to_string()}),
                ),
            }
        }
        if !self.feedback.is_empty() {
            if let Ok(output) = &mut execution.output {
                match receipts::annotate(output, self.feedback, &images) {
                    Ok(bytes) => *output = bytes,
                    Err(reason) => output.extend_from_slice(
                        format!("\nFormatter feedback encoding failed after the edit: {reason}")
                            .as_bytes(),
                    ),
                }
            }
        }
        images
    }
}

fn publish(
    root: &Path,
    relative: &Path,
    before: &[u8],
    after: &[u8],
) -> Result<(), PublicationError> {
    let path = relative.to_str().ok_or(PublicationError::PathNotUtf8)?;
    coding::file_effects::PreparedFile::edit(
        root.join(relative),
        path.into(),
        before.to_vec(),
        after.to_vec(),
        Vec::new(),
    )
    .run(root, None)?
    .output?;
    Ok(())
}

fn matches_extension(path: &Path, entry: &config::Entry) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|name| {
            entry
                .extensions
                .iter()
                .any(|extension| name.ends_with(extension))
        })
}

#[derive(Debug, thiserror::Error)]
enum PublicationError {
    #[error("formatter planned postimage absent")]
    MissingPlannedPostimage,
    #[error("formatter path is not UTF-8")]
    PathNotUtf8,
    #[error("{0}")]
    FileEffect(#[from] coding::patch::PatchError),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::coding::patch;
    use crate::tools::tests::Scratch;

    #[test]
    fn multi_file_formatter_preserves_postimage_hashes() -> Result<(), String> {
        let (scratch, service) = (Scratch::new()?, Scratch::new()?);
        let root = &scratch.0;
        let line = "formatted-line-0123456789abcdef0123456789\n";
        let files_in: Vec<_> = (1..=10)
            .map(|i| {
                (
                    PathBuf::from(format!("c_{i}.txt")),
                    format!("{i}:{line}").repeat(320).into_bytes(),
                )
            })
            .collect();
        let ops: Vec<_> = (1..=10)
            .map(|i| json!({"op": "create", "path": format!("c_{i}.txt"), "content": format!("e{i}\n")}))
            .collect();
        let raw = serde_json::to_vec(&json!({"operations": ops})).map_err(|e| e.to_string())?;
        let plan_in = grapt_runtime::BoundedToolInput::new(raw).map_err(|e| e.to_string())?;
        let EffectTarget::Coding(coding::CodingTarget::Patch(plan)) =
            prepare_effect(root, PATCH_TOOL, &plan_in, &BTreeMap::new())?.target
        else {
            return Err("patch".into());
        };
        let planned = patch::planned_files(root, &plan, &plan_in).map_err(|e| e.to_string())?;
        let mut exec =
            patch::run_observed(root, &plan, &plan_in, None).map_err(|e| e.to_string())?;
        let cfg = r#"{"formatter":{"fmt":{"command":["true"],"extensions":[".txt"]}}}"#;
        std::fs::write(service.0.join("grapt.json"), cfg).map_err(|e| e.to_string())?;
        let settings = config::Settings::load(root, &service.0).map_err(|e| e.to_string())?;
        let name = settings.0.into_keys().next().ok_or("fmt")?;
        let originals = files_in
            .iter()
            .take(9)
            .map(|(p, _)| (p.clone(), Ok(Vec::new())))
            .collect();
        let outputs = files_in
            .iter()
            .map(|(p, b)| (p.clone(), (name.clone(), b.clone())))
            .collect();
        Prepared {
            originals,
            outputs,
            feedback: Vec::new(),
        }
        .apply(root, &planned, &mut exec);
        let out = exec.output.map_err(|e| e.to_string())?;
        let val: Value = serde_json::from_slice(&out).map_err(|e| e.to_string())?;
        let files = val["files"].as_array().ok_or("files")?;
        for (rel, bytes) in &files_in {
            let key = rel.to_string_lossy();
            let row = files
                .iter()
                .find(|f| f["relativePath"] == key.as_ref())
                .ok_or("row")?;
            assert_eq!(row["sha256"], patch::sha256(bytes));
        }
        assert!(files
            .iter()
            .any(|f| f["omittedReason"] == "formatter diff feedback byte bound"));
        assert!(files
            .iter()
            .any(|f| f["omittedReason"] == "formatter diff preimage absent"));
        Ok(())
    }
}
