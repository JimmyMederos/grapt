//! Approval display is captured from the same prepared effect and input that
//! the permission runner consumes. It never grants or changes authority.
//! Copyright 2025 OpenAI. Modified by Grapt: existing bounded ask metadata.
use super::*;
use grapt_api::wire::{OpenObject, PermissionPreviewDto, MAX_PERMISSION_PREVIEW_BYTES};
use serde_json::{json, Value};

const UNAVAILABLE_PREVIEW_REASON: &str =
    "Approval preview exceeds its byte bound; inspect the full requested resources.";

/// The preview is display-only, so it degrades instead of failing the effect:
/// the payload text is truncated with a marker that names the omitted bytes,
/// and when nothing fits the ask proceeds without a preview. The full effect
/// still applies after approval.
pub(super) fn metadata(
    root: &Path,
    prepared: &PreparedEffect,
    input: &BoundedToolInput,
    consequences: Option<&[grapt_permission::PermissionConsequence]>,
) -> Option<Value> {
    let consequences = consequences.map(grapt_permission::shown_consequences);
    let envelope = Envelope {
        tool: &prepared.action,
        consequences: consequences.as_deref(),
        degradation: degradation(prepared),
    };
    envelope.metadata(build(root, prepared, input).ok().flatten())
}

/// JSON bytes of each program path shown beside the reason.
const MAX_EXECUTABLE_BYTES: usize = 512;

/// Why this command asks to leave the sandbox, and what each answer allows.
fn degradation(prepared: &PreparedEffect) -> Option<Value> {
    let environment = match &prepared.target {
        EffectTarget::Shell { environment, .. } => environment,
        EffectTarget::TerminalExec(spec) => &spec.environment,
        _ => return None,
    };
    let reason = environment.msys_reason()?;
    let executables = environment.msys_executables().iter();
    Some(json!({
        "reason": reason,
        "advice": sandbox::msys::advice(reason),
        "scope": "Once: this command and all its children run without OS containment. Session: all Windows shell commands and their children run without OS filesystem or network restrictions until this Session ends.",
        "sessionOnly": true,
        "executables": executables
            .map(|path| grapt_permission::shorten(&path_text(path), MAX_EXECUTABLE_BYTES))
            .collect::<Vec<_>>(),
    }))
}

fn unavailable_preview() -> Value {
    json!({"type":"unavailable","reason":UNAVAILABLE_PREVIEW_REASON})
}

/// Everything that shares one metadata budget with the preview.
struct Envelope<'a> {
    tool: &'a str,
    consequences: Option<&'a [Value]>,
    degradation: Option<Value>,
}

impl Envelope<'_> {
    /// The wire shape and every bound are checked before a permission is
    /// persisted, so neither part can make a durable ask unreadable later:
    /// the preview is dropped first, then the reason beside it.
    fn metadata(&self, preview: Option<Value>) -> Option<Value> {
        let preview = preview
            .map(|preview| self.fit_preview(preview))
            .filter(|preview| self.fits(preview))
            .filter(|preview| {
                serde_json::from_value::<PermissionPreviewDto>(preview.clone()).is_ok()
            });
        if preview.is_none() && (self.degradation.is_none() || !self.decodes(None)) {
            return None;
        }
        Some(self.request(preview.as_ref()))
    }

    /// The preview payload is the part that yields: find the largest text that
    /// keeps the envelope decodable.
    fn fit_preview(&self, mut preview: Value) -> Value {
        if self.fits(&preview) {
            return preview;
        }
        let field = if preview.get("command").and_then(Value::as_str).is_some() {
            "command"
        } else if preview.get("patch").and_then(Value::as_str).is_some() {
            "patch"
        } else {
            return unavailable_preview();
        };
        let source = match preview[field].as_str() {
            Some(text) => text.to_owned(),
            None => return unavailable_preview(),
        };
        let mut lo = 0usize;
        let mut hi = source.len();
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            let mut candidate = preview.clone();
            candidate[field] = json!(truncate_text(&source, mid));
            if self.fits(&candidate) {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        preview[field] = json!(truncate_text(&source, lo));
        preview["truncated"] = json!(true);
        if self.fits(&preview) {
            return preview;
        }
        unavailable_preview()
    }

    fn request(&self, preview: Option<&Value>) -> Value {
        let mut request = json!({});
        if let Some(preview) = preview {
            request["approvalPreview"] = preview.clone();
        }
        if let Some(degradation) = &self.degradation {
            request["sandboxDegradation"] = degradation.clone();
        }
        request
    }

    /// The preview must fit both the shared metadata envelope and its own
    /// canonical byte bound; the payload yields to the stricter of the two.
    fn fits(&self, preview: &Value) -> bool {
        self.decodes(Some(preview))
            && serde_json::to_vec(preview)
                .is_ok_and(|bytes| bytes.len() <= MAX_PERMISSION_PREVIEW_BYTES)
    }

    /// Whether a client can read the whole ask with this preview, or none.
    fn decodes(&self, preview: Option<&Value>) -> bool {
        let envelope = json!({"tool":self.tool,
        "policy":{"ownerFloor":false,"removesFiles":false},
        "consequences":self.consequences,
        "request":self.request(preview)});
        serde_json::from_value::<OpenObject>(envelope).is_ok()
    }
}

/// Cut `source` to at most `keep_bytes` on a char boundary; when bytes are
/// dropped, a trailing marker names the omitted count exactly.
fn truncate_text(source: &str, keep_bytes: usize) -> String {
    let mut end = keep_bytes.min(source.len());
    while !source.is_char_boundary(end) {
        end -= 1;
    }
    if end == source.len() {
        return source.to_owned();
    }
    let mut shown = source[..end].to_owned();
    if !shown.is_empty() && !shown.ends_with('\n') {
        shown.push('\n');
    }
    shown.push_str(&format!("\u{2026} {} more bytes", source.len() - end));
    shown
}

pub(super) fn build(
    root: &Path,
    prepared: &PreparedEffect,
    input: &BoundedToolInput,
) -> Result<Option<Value>, PreviewError> {
    let shell = |command: &str, cwd: &Path, program: &Path| -> Result<Value, PreviewError> {
        let cwd = cwd.to_str().ok_or(PreviewError::CwdNotUtf8)?;
        let shell = program.to_str().ok_or(PreviewError::ShellNotUtf8)?;
        Ok(json!({"type":"shell", "command":command, "cwd":cwd, "shell":shell, "truncated":false}))
    };
    let shell_verdict =
        |environment: &super::shell_environment::Environment| -> Option<&'static str> {
            grapt_permission::command_safety::classify_call(
                &prepared.resource,
                terminal::resolved(&prepared.target).as_deref(),
                root.to_str(),
            )
            .map(grapt_permission::command_safety::Danger::describe)
            .or_else(|| environment.msys_reason())
        };
    let value = match &prepared.target {
        EffectTarget::Shell {
            command,
            program,
            environment,
            ..
        } => {
            let mut preview = shell(command, root, program)?;
            if let Some(verdict) = shell_verdict(environment) {
                preview["classifierVerdict"] = json!(verdict);
            }
            preview
        }
        EffectTarget::TerminalExec(spec) => {
            let mut preview = shell(&spec.command, &spec.cwd, &spec.program)?;
            if !spec.environment.write_targets().is_empty() {
                preview["classifierVerdict"] = json!("Requested write target; earlier effects may repeat. Containment remains enabled.");
            } else if let Some(verdict) = shell_verdict(&spec.environment) {
                preview["classifierVerdict"] = json!(verdict);
            }
            preview
        }
        EffectTarget::Edit(_) => {
            let args: EditArguments = decode_tool_input(input)?;
            let mut patch = format!(
                "--- {}\n+++ {}\n@@ replacement{} @@\n",
                args.path,
                args.path,
                if args.replace_all.unwrap_or(false) {
                    " (all exact matches)"
                } else {
                    ""
                }
            );
            marked(&mut patch, '-', args.old_text.as_str());
            marked(&mut patch, '+', &args.new_text);
            patch_value("replacement", &patch)
        }
        EffectTarget::Coding(coding::CodingTarget::Patch(_)) => {
            let value: Value = serde_json::from_slice(input.as_bytes())?;
            if let Some(text) = value.get("input").and_then(Value::as_str) {
                patch_value("apply-patch", text)
            } else {
                let operations = value
                    .get("operations")
                    .ok_or(PreviewError::MissingPatchOperations)?;
                patch_value("operations", &serde_json::to_string_pretty(operations)?)
            }
        }
        EffectTarget::Coding(
            coding::CodingTarget::Write { .. } | coding::CodingTarget::Overwrite { .. },
        ) => {
            let value: Value = serde_json::from_slice(input.as_bytes())?;
            let path = value
                .get("path")
                .and_then(Value::as_str)
                .ok_or(PreviewError::MissingWritePath)?;
            let content = value
                .get("content")
                .and_then(Value::as_str)
                .ok_or(PreviewError::MissingWriteContent)?;
            let mut patch = format!("+++ {path}\n@@ complete replacement content @@\n");
            marked(&mut patch, '+', content);
            patch_value("write", &patch)
        }
        _ => return Ok(None),
    };
    Ok(Some(value))
}

fn marked(output: &mut String, sign: char, text: &str) {
    for line in text.split_inclusive('\n') {
        output.push(sign);
        output.push_str(line);
        if !line.ends_with('\n') {
            output.push_str("\n\\ No newline at end of input\n");
        }
    }
}

fn patch_value(format: &str, text: &str) -> Value {
    json!({"type":"patch", "format":format, "patch":text, "truncated":false})
}

#[derive(Debug, thiserror::Error)]
pub(super) enum PreviewError {
    #[error("approval cwd is not UTF-8")]
    CwdNotUtf8,
    #[error("approval shell is not UTF-8")]
    ShellNotUtf8,
    #[error("patch operations missing")]
    MissingPatchOperations,
    #[error("write path missing")]
    MissingWritePath,
    #[error("write content missing")]
    MissingWriteContent,
    #[error("{0}")]
    Input(#[from] ToolInputError),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
}

#[cfg(test)]
#[path = "tests/approval_preview.rs"]
mod tests;
