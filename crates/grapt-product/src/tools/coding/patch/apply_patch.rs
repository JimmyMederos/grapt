//! Copyright 2025 OpenAI.
//! Licensed under Apache-2.0; see licenses/openai-codex.
//! Modified by Grapt: bounded matching and the existing governed patch executor.
//! Text patch parsing and matching through the existing governed patch path.
use super::*;
use grapt_tools::local::patch::{parse_patch, updated, Hunk};

pub(super) mod filesystem;

pub(in crate::tools) const DESCRIPTION: &str = "Apply *** Begin Patch ... *** End Patch text with Add/Update/Delete File, optional Move to and @@ contexts. Workspace only; ≤ 16 hunks/64 new directories/256 KiB. Adds overwrite; moves may replace destinations. Snapshots rechecked after permission.";

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(in crate::tools) struct Arguments {
    input: NonEmptyString,
}
impl ToolArguments for Arguments {
    const TOOL_NAME: &'static str = APPLY_PATCH_TOOL;
    fn provider_schema() -> String {
        serde_json::json!({"type":"object","additionalProperties":false,"required":["input"],"properties":{"input":{"type":"string","minLength":1}}}).to_string()
    }
}

pub(in crate::tools) fn definition() -> grapt_provider::ToolDefinition {
    let mut definition = crate::tools::arguments::tool_definition::<Arguments>(DESCRIPTION);
    definition.input_format = grapt_provider::ToolInputFormat::Text {
        grammar: grapt_tools::local::patch::GRAMMAR.into(),
    };
    definition
}

pub(in crate::tools) fn prepare(
    root: &Path,
    input: &BoundedToolInput,
) -> Result<PreparedEffect, PatchError> {
    Ok(prepare_plan(root, plan(root, input)?))
}

/// Use the executor's bounded parser, without reading any file contents.
pub(in crate::tools) fn requested_paths(input: &BoundedToolInput) -> Option<Vec<PathBuf>> {
    let args: Arguments = decode(input).ok()?;
    let parsed = parse_patch(args.input.as_str()).ok()?;
    if parsed.environment_id.is_some() || parsed.hunks.is_empty() {
        return None;
    }
    let mut paths = Vec::new();
    for hunk in parsed.hunks {
        match hunk {
            Hunk::Add { path, .. } | Hunk::Delete { path } => paths.push(path),
            Hunk::Update {
                path, move_path, ..
            } => {
                paths.push(path);
                paths.extend(move_path);
            }
        }
    }
    Some(paths)
}

pub(super) fn plan(root: &Path, input: &BoundedToolInput) -> Result<PatchPlan, PatchError> {
    let args: Arguments = decode(input)?;
    let parsed = parse_patch(args.input.as_str())?;
    if parsed.environment_id.is_some() {
        return Err(PatchError::AlternateEnvironment);
    }
    if parsed.hunks.is_empty() {
        return Err(PatchError::EmptyHunks);
    }
    let mut state = filesystem::Planner::new(root);
    for hunk in parsed.hunks {
        match hunk {
            Hunk::Add { path, contents } => state.add(text_path(&path)?, contents)?,
            Hunk::Delete { path } => state.delete(text_path(&path)?)?,
            Hunk::Update {
                path,
                move_path,
                chunks,
            } => {
                let requested = text_path(&path)?;
                let (path, bytes) = state.source(requested)?;
                let before = String::from_utf8(bytes).map_err(PatchError::TextSourceUtf8)?;
                let content =
                    updated(&before, requested, &chunks).map_err(PatchError::TextUpdate)?;
                if let Some(moved) = move_path {
                    state.move_to(path, before.as_bytes(), text_path(&moved)?, content)?;
                } else {
                    state.update(requested, content)?;
                }
            }
        }
    }
    Ok(PatchPlan(state.finish(), InputFormat::TextPatch))
}
fn text_path(path: &Path) -> Result<&str, PatchError> {
    path.to_str().ok_or(PatchError::NotUtf8("patch path"))
}
#[cfg(test)]
mod tests {
    mod effects;
}
