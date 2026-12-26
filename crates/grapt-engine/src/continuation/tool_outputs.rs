//! Bounded assembly of durable tool terminal rows into model-visible outputs.

use std::collections::{HashMap, HashSet};

use grapt_provider::{CodexToolText, InputImages};
use grapt_store::artifact::{ArtifactStore, FilesystemArtifactStore, ReadBudget};
use grapt_store::event::session_tool_terminal::{StoredTerminal, ToolTerminalFact};
use grapt_types::{
    CaptureDisposition, ToolCallId, ToolExecution, ToolFailureReason, ToolTerminalOutcome,
};

use super::artifact_reads::{
    self, fetch_bytes_bounded, tool_artifact_read_bound, ArtifactReadError, OutputReads,
};
use super::output_bounding;
use super::rows::{
    charge_recent, StoredCall, StoredOutput, WindowError, MAX_TRUNCATED_RESULT_BYTES,
    TOOL_ERROR_LABEL, TOOL_OUTPUT_MAX_UNITS, TOOL_RESULT_LABEL,
};
use super::tool_policies::{
    both_ends, codemode_owns, display_failure_text, has_image_receipt,
    helper_failure_public_detail, native_failure_public_detail, public_missing_skill_detail,
    NATIVE_FAILURE_MAX_BYTES, READ_TOOL, VIEW_IMAGE_TOOL,
};

/// An unknown effect no longer quarantines the Session, so its model-visible
/// line carries the warning that replaces the quarantine.
const UNKNOWN_EFFECT_NOTICE: &str = "Tool failed: EffectUnknown. Its effect state is unknown: it may have partly applied or may still be running. Verify the current state before continuing; do not repeat it blindly.";

/// The failure line of an output whose recorded artifact cannot be read.
pub const UNREADABLE: &str = "The recorded tool output is unavailable or corrupt";

pub fn failure_line(reason: ToolFailureReason) -> String {
    match reason {
        ToolFailureReason::EffectUnknown => UNKNOWN_EFFECT_NOTICE.to_owned(),
        reason => format!("Tool failed: {reason:?}"),
    }
}

#[derive(Debug)]
pub struct RawStoredOutput {
    pub seq: u64,
    pub call: ToolCallId,
    pub output: String,
    pub error: Option<String>,
    pub failure_reason: Option<ToolFailureReason>,
    pub capture_failed: bool,
}

/// Decoded fields of one `permission.asked.2` event row.
#[derive(Debug)]
pub enum PermissionAskRow {
    Asked {
        action: String,
        source: Option<serde_json::Value>,
    },
    Ignored,
}

/// Irreducible product-owned hooks injected into durable continuation reads
/// without widening `grapt-engine`'s crate dependencies.
pub trait ToolOutputFormatHost {
    fn builtin_tools(&self) -> &'static [&'static str];
    fn decode_permission_ask(
        &self,
        value: &serde_json::Value,
    ) -> Result<Option<PermissionAskRow>, Box<dyn std::error::Error + Send + Sync + 'static>>;
    fn replay_image(
        &self,
        receipt: &str,
    ) -> Result<(CodexToolText, InputImages), Box<dyn std::error::Error + Send + Sync + 'static>>;
    fn codemode_public_cause(&self, reason: ToolFailureReason, prefix: &str) -> Option<String>;
    fn report_diagnostic(&self, message: String);
}

#[derive(Debug, thiserror::Error)]
pub enum ToolOutputAssemblyError {
    #[error("{0}")]
    ArtifactUnreadable(#[from] ArtifactReadError),
    #[error("{0}")]
    OutputTooLarge(#[source] grapt_provider::CodexToolTextTooLarge),
    #[error("{0}")]
    PreviewTooLarge(#[from] output_bounding::OutputBoundingError),
    #[error("CodeMode cause read bound invalid")]
    InvalidCodeModeReadBudget,
    #[error("{label} artifact read bound is zero")]
    ZeroArtifactBudget { label: String },
    #[error("tool output artifact is not UTF-8")]
    InvalidOutputUtf8(#[source] std::str::Utf8Error),
}

impl From<ToolOutputAssemblyError> for WindowError {
    fn from(error: ToolOutputAssemblyError) -> Self {
        Self::Tool(Box::new(error))
    }
}

pub fn assemble_outputs(
    host: &dyn ToolOutputFormatHost,
    rows: Vec<(u64, StoredTerminal)>,
    artifacts: &FilesystemArtifactStore,
    budget: Option<(&mut usize, &[StoredCall])>,
    context_calls: Option<&[StoredCall]>,
    project_preview: bool,
) -> Result<Vec<StoredOutput>, WindowError> {
    assemble_raw_outputs(
        host,
        rows,
        artifacts,
        budget,
        context_calls,
        project_preview,
    )?
    .into_iter()
    .map(|raw| {
        Ok(StoredOutput {
            seq: raw.seq,
            call: raw.call,
            output: CodexToolText::try_new(raw.output)
                .map_err(ToolOutputAssemblyError::OutputTooLarge)?,
            error: raw.error,
            failure_reason: raw.failure_reason,
        })
    })
    .collect()
}

struct OutputCallIndex<'a> {
    /// Local calls eligible for single-pass pre-transmission output bounding.
    local_calls: HashMap<&'a ToolCallId, &'a str>,
    /// Local edit/write/patch/apply_patch calls whose clean success receipts may
    /// be compacted for the model. The stored artifact stays rich; only the
    /// `project_preview` projection strips diff text.
    compact_calls: HashMap<&'a ToolCallId, &'a str>,
    native_calls: HashMap<ToolCallId, (String, Option<String>)>,
    skill_calls: HashSet<ToolCallId>,
    helper_calls: HashSet<ToolCallId>,
    image_calls: HashMap<ToolCallId, bool>,
    codemode_calls: HashSet<ToolCallId>,
}

impl<'a> OutputCallIndex<'a> {
    fn build(
        budget_calls: Option<&'a [StoredCall]>,
        context_calls: Option<&'a [StoredCall]>,
        project_preview: bool,
    ) -> Self {
        let local_calls = if project_preview {
            context_calls
                .into_iter()
                .flatten()
                .filter(|call| call.execution == ToolExecution::Local)
                .filter_map(|call| Some((&call.call, call.tool.as_ref()?.as_str())))
                .collect()
        } else {
            HashMap::new()
        };
        let compact_calls = if project_preview {
            context_calls
                .into_iter()
                .flatten()
                .filter(|call| call.execution == ToolExecution::Local)
                .filter_map(|call| {
                    let tool = call.tool.as_ref()?.as_str();
                    matches!(tool, "edit" | "write" | "patch" | "apply_patch")
                        .then_some((&call.call, tool))
                })
                .collect()
        } else {
            HashMap::new()
        };
        let native_calls = budget_calls.map_or_else(HashMap::new, |calls| {
            calls
                .iter()
                .filter(|call| call.execution == ToolExecution::Local)
                .filter_map(|call| {
                    let name = call.tool.as_ref()?.as_str();
                    matches!(
                        name,
                        "shell"
                            | "exec_command"
                            | "write_stdin"
                            | "request_sandbox_access"
                            | "read"
                    )
                    .then(|| {
                        (
                            call.call.clone(),
                            (
                                name.to_owned(),
                                call.permission_tool
                                    .as_ref()
                                    .map(|tool| tool.as_str().to_owned()),
                            ),
                        )
                    })
                })
                .collect()
        });
        let owned_calls = |name: &str| {
            budget_calls.map_or_else(HashSet::new, |calls| {
                calls
                    .iter()
                    .filter(|call| {
                        call.execution == ToolExecution::Local
                            && call.tool.as_ref().is_some_and(|tool| tool.as_str() == name)
                            && call
                                .permission_tool
                                .as_ref()
                                .is_none_or(|tool| tool.as_str() == name)
                    })
                    .map(|call| call.call.clone())
                    .collect()
            })
        };
        let skill_calls = owned_calls("skill");
        let helper_calls = owned_calls("subagent");
        let image_calls = image_call_index(budget_calls);
        let codemode_calls = context_calls
            .or(budget_calls)
            .map_or_else(HashSet::new, |calls| {
                calls
                    .iter()
                    .filter(|call| {
                        codemode_owns(
                            call.tool.as_ref().map_or("", |tool| tool.as_str()),
                            call.execution,
                            call.permission_tool.as_ref().map(|tool| tool.as_str()),
                        )
                    })
                    .map(|call| call.call.clone())
                    .collect()
            });
        Self {
            local_calls,
            compact_calls,
            native_calls,
            skill_calls,
            helper_calls,
            image_calls,
            codemode_calls,
        }
    }
}

fn codemode_public_cause(
    host: &dyn ToolOutputFormatHost,
    artifacts: &FilesystemArtifactStore,
    artifact: Option<&grapt_types::ToolTerminalArtifact>,
    failure_reason: Option<ToolFailureReason>,
) -> Result<Option<String>, ToolOutputAssemblyError> {
    match (artifact, failure_reason) {
        (Some(artifact), Some(reason)) => {
            // Artifact reads verify a whole chunk before exposing a prefix.
            let bound = ReadBudget::new(65_536)
                .ok_or(ToolOutputAssemblyError::InvalidCodeModeReadBudget)?;
            // An unreadable cause loses its detail, never the turn.
            let prefix = match artifacts.fetch(artifact.reference(), 0, bound) {
                Ok(page) => {
                    artifact_reads::note_prefix_dependency(artifact.reference(), 65_536);
                    Some(page)
                }
                Err(_) => {
                    artifact_reads::note_uncacheable();
                    None
                }
            };
            let prefix = prefix.as_ref().map_or(&[][..], |page| page.bytes());
            Ok(host.codemode_public_cause(
                reason,
                &String::from_utf8_lossy(&prefix[..prefix.len().min(2048)]),
            ))
        }
        (None, Some(reason)) => Ok(host.codemode_public_cause(reason, "")),
        _ => Ok(None),
    }
}

fn resolve_budgeted_error(
    reads: &OutputReads<'_>,
    index: &OutputCallIndex<'_>,
    fact: &ToolTerminalFact,
    public_cause: Option<String>,
    error: &str,
    budget: &mut usize,
) -> Result<String, WindowError> {
    let call = fact.call();
    let (artifact, failure_reason) = match fact.outcome() {
        ToolTerminalOutcome::Failed { reason, detail } => (detail.as_ref(), Some(*reason)),
        _ => (None, None),
    };
    // Only a complete small diagnostic from the owned skill action is eligible;
    // arbitrary artifact text stays private.
    let detail = if let Some(cause) = public_cause {
        Some(cause)
    } else if let Some(artifact) = artifact {
        if failure_reason == Some(ToolFailureReason::EffectFailed)
            && index.skill_calls.contains(call)
            && artifact.reference().length() <= 1024
        {
            let text = reads.text(
                artifact.reference(),
                artifact.disposition(),
                "skill failure",
            )?;
            public_missing_skill_detail(text.as_str()).map(str::to_owned)
        } else if failure_reason == Some(ToolFailureReason::EffectFailed)
            && index.helper_calls.contains(call)
        {
            let text = reads.text(
                artifact.reference(),
                artifact.disposition(),
                "helper failure",
            )?;
            helper_failure_public_detail(text.as_str())
                .map(|text| both_ends(text, MAX_TRUNCATED_RESULT_BYTES).into_owned())
        } else if let Some((tool, action)) = index.native_calls.get(call).filter(|_| {
            matches!(
                failure_reason,
                Some(
                    ToolFailureReason::EffectFailed
                        | ToolFailureReason::EffectUnknown
                        | ToolFailureReason::AuthorityUnavailable
                        | ToolFailureReason::InfrastructureFailed
                        | ToolFailureReason::ApprovalUnavailable
                )
            ) && artifact.reference().length() <= NATIVE_FAILURE_MAX_BYTES as u64
        }) {
            let text = reads.text(
                artifact.reference(),
                artifact.disposition(),
                "native failure",
            )?;
            native_failure_public_detail(tool, action.as_deref(), true, text.as_str())
                .map(str::to_owned)
        } else {
            None
        }
    } else {
        None
    };
    let detail = detail
        .filter(|text| !text.is_empty())
        .map(|text| display_failure_text(&text).into_owned());
    let charge = TOOL_ERROR_LABEL
        .len()
        .checked_add(error.len())
        .and_then(|value| value.checked_add(detail.as_ref().map_or(0, |text| text.len() + 1)))
        .and_then(|value| value.checked_add(1))
        .ok_or("recent tool outputs overflow the request context bound")?;
    charge_recent(
        budget,
        charge,
        "recent tool outputs exceed the request context bound",
    )?;
    Ok(detail.unwrap_or_default())
}

fn resolve_budgeted_success(
    host: &dyn ToolOutputFormatHost,
    reads: &OutputReads<'_>,
    image_calls: &HashMap<ToolCallId, bool>,
    call: &ToolCallId,
    artifact: &grapt_types::ToolTerminalArtifact,
    budget: &mut usize,
) -> Result<String, WindowError> {
    let reference = artifact.reference();
    let charged_units = if reference.length() <= TOOL_OUTPUT_MAX_UNITS as u64 {
        reference.length() as usize
    } else {
        MAX_TRUNCATED_RESULT_BYTES
    };
    let charge = TOOL_RESULT_LABEL
        .len()
        .checked_add(charged_units)
        .and_then(|value| value.checked_add(1))
        .ok_or("recent tool outputs overflow the request context bound")?;
    charge_recent(
        budget,
        charge,
        "recent tool outputs exceed the request context bound",
    )?;
    let bytes = read_first_chunk(reads, reference, artifact.disposition(), "tool output")?;
    let text = String::from_utf8(bytes)
        .map_err(|error| ToolOutputAssemblyError::InvalidOutputUtf8(error.utf8_error()))?;
    // A notice standing in for an unreadable output is no receipt.
    if !reads.unreadable()
        && image_calls
            .get(call)
            .is_some_and(|proven| *proven || has_image_receipt(&text))
    {
        let full = reads.text(reference, artifact.disposition(), "image output")?;
        // A later chunk can fail after the first verified.
        if reads.unreadable() {
            Ok(full.as_str().to_owned())
        } else {
            match host.replay_image(full.as_str()) {
                Ok((description, _)) => Ok(description.as_str().to_owned()),
                // A receipt that does not parse is a lost output, as one failing its digest is.
                Err(error) => {
                    host.report_diagnostic(format!(
                        "native image receipt of {call} is corrupt: {error}"
                    ));
                    Ok(reads.notice("image output"))
                }
            }
        }
    } else {
        Ok(text)
    }
}

pub fn assemble_raw_outputs(
    host: &dyn ToolOutputFormatHost,
    rows: Vec<(u64, StoredTerminal)>,
    artifacts: &FilesystemArtifactStore,
    mut budget: Option<(&mut usize, &[StoredCall])>,
    context_calls: Option<&[StoredCall]>,
    project_preview: bool,
) -> Result<Vec<RawStoredOutput>, WindowError> {
    let builtins = host.builtin_tools();
    let index = OutputCallIndex::build(
        budget.as_ref().map(|(_, calls)| *calls),
        context_calls,
        project_preview,
    );
    let mut outputs = Vec::new();
    for (seq, data) in rows {
        let StoredTerminal::Readable(fact) = data else {
            continue;
        };
        let reads = OutputReads::new(artifacts);
        let (artifact, error, failure_reason) = match fact.outcome() {
            ToolTerminalOutcome::Completed { output } => (output.as_ref(), None, None),
            ToolTerminalOutcome::Failed { reason, detail } => {
                (detail.as_ref(), Some(failure_line(*reason)), Some(*reason))
            }
            ToolTerminalOutcome::Cancelled { by } => {
                (None, Some(format!("Tool cancelled: {by:?}")), None)
            }
            ToolTerminalOutcome::ResultMissing => {
                (None, Some("The tool result is missing".to_owned()), None)
            }
        };
        let public_cause = if index.codemode_calls.contains(fact.call()) {
            codemode_public_cause(host, artifacts, artifact, failure_reason)?
        } else {
            None
        };
        let text = match budget.as_mut() {
            Some((budget, _)) => match (artifact, &error) {
                (_, Some(error)) => {
                    resolve_budgeted_error(&reads, &index, &fact, public_cause, error, budget)?
                }
                (Some(artifact), None) => resolve_budgeted_success(
                    host,
                    &reads,
                    &index.image_calls,
                    fact.call(),
                    artifact,
                    budget,
                )?,
                (None, None) => String::new(),
            },
            None if public_cause.is_some() => public_cause.unwrap_or_default(),
            None => match artifact {
                Some(artifact) => {
                    reads.string(artifact.reference(), artifact.disposition(), "tool output")?
                }
                None => String::new(),
            },
        };
        let error = error.or_else(|| reads.unreadable().then(|| UNREADABLE.to_owned()));
        let text = match &error {
            Some(error) if text.is_empty() => error.clone(),
            Some(error) => format!("{error}\n{text}"),
            None => text,
        };
        let text = if error.is_some() {
            display_failure_text(&text).into_owned()
        } else {
            text
        };
        let artifact_id = artifact.map(|value| value.reference().id());
        let output_text = project_preview_output(
            &index,
            fact.call(),
            artifact_id,
            text,
            builtins,
            error.is_some(),
            project_preview,
        )?;
        outputs.push(RawStoredOutput {
            capture_failed: matches!(
                fact.outcome(),
                ToolTerminalOutcome::Failed {
                    reason: ToolFailureReason::CaptureFailed,
                    ..
                }
            ),
            seq,
            call: fact.call().clone(),
            output: output_text,
            error,
            failure_reason,
        });
    }
    Ok(outputs)
}

fn project_preview_output(
    index: &OutputCallIndex<'_>,
    call: &ToolCallId,
    artifact_id: Option<&grapt_types::ArtifactId>,
    text: String,
    builtins: &[&str],
    is_error: bool,
    project_preview: bool,
) -> Result<String, ToolOutputAssemblyError> {
    if !project_preview {
        return Ok(text);
    }
    // Model-facing projection only: a clean edit/patch/apply_patch success
    // keeps its identity and counts without echoing the diff text the model
    // just inserted. UI/history reads keep the stored artifact intact.
    let text = if !is_error {
        if let Some(&tool) = index.compact_calls.get(call) {
            compact_edit_receipt(tool, &text).unwrap_or(text)
        } else {
            text
        }
    } else {
        text
    };
    let bounded = if let Some(&tool) = index.local_calls.get(call) {
        output_bounding::project_str(tool, call, artifact_id, &text, builtins, is_error)?
    } else {
        output_bounding::bound_hard_cap(call, artifact_id, &text)?
    };
    Ok(bounded.as_str().to_owned())
}

/// Compact a clean edit/write/patch/apply_patch success receipt for the model.
///
/// Only verbose `files[].diff` and `files[].patch` payloads are removed in
/// place; all other fields (`filePath`, `undoUnavailable`, `diagnostics`, and
/// any unrecognized fields) are preserved intact. A receipt is kept whole when
/// it carries errors or partial/unavailable state, when a patch variant lacks
/// explicit `complete: true`, when a formatter produced feedback, or when no
/// non-null diff/patch payload was present to remove.
fn compact_edit_receipt(tool: &str, text: &str) -> Option<String> {
    let mut value: serde_json::Value = serde_json::from_str(text).ok()?;
    let object = value.as_object_mut()?;
    if object.contains_key("diffUnavailable")
        || object.contains_key("partial")
        || object.contains_key("error")
        || object.contains_key("errors")
        || object.get("ok") == Some(&serde_json::Value::Bool(false))
    {
        return None;
    }
    let requires_complete = matches!(tool, "patch" | "apply_patch");
    match object.get("complete") {
        Some(serde_json::Value::Bool(true)) => {}
        Some(_) => return None,
        None if requires_complete => return None,
        None => {}
    }
    if object
        .get("formatting")
        .is_some_and(|v| !v.is_null() && v.as_array().is_none_or(|entries| !entries.is_empty()))
    {
        return None;
    }
    let files = object.get_mut("files")?.as_array_mut()?;
    let mut stripped = false;
    for file in files {
        let file = file.as_object_mut()?;
        if file.contains_key("error")
            || file.contains_key("errors")
            || file.get("ok") == Some(&serde_json::Value::Bool(false))
        {
            return None;
        }
        if file.remove("diff").is_some_and(|v| !v.is_null()) {
            stripped = true;
        }
        if file.remove("patch").is_some_and(|v| !v.is_null()) {
            stripped = true;
        }
    }
    if !stripped {
        return None;
    }
    serde_json::to_string(&value).ok()
}

fn read_first_chunk(
    reads: &OutputReads<'_>,
    reference: &grapt_types::ArtifactRef,
    disposition: CaptureDisposition,
    label: &str,
) -> Result<Vec<u8>, ToolOutputAssemblyError> {
    if !disposition.is_complete() {
        return Err(artifact_reads::ArtifactReadError::Truncated {
            label: label.to_owned(),
        }
        .into());
    }
    let max_bytes = tool_artifact_read_bound();
    if reference.length() > max_bytes as u64 {
        return Err(artifact_reads::ArtifactReadError::DeclaredTooLarge {
            label: label.to_owned(),
        }
        .into());
    }
    const FIRST_CHUNK_BYTES: u64 = 65_536;
    let (artifacts, unreadable) = (reads.artifacts, || reads.notice(label).into_bytes());
    if reference.length() <= FIRST_CHUNK_BYTES {
        return Ok(
            fetch_bytes_bounded(artifacts, reference, disposition, label, max_bytes)?
                .unwrap_or_else(|_| unreadable()),
        );
    }
    let budget = ReadBudget::new(FIRST_CHUNK_BYTES).ok_or_else(|| {
        ToolOutputAssemblyError::ZeroArtifactBudget {
            label: label.to_owned(),
        }
    })?;
    let (page, used_budget) = match artifacts.fetch(reference, 0, budget) {
        Ok(page) => (page, FIRST_CHUNK_BYTES),
        Err(grapt_store::artifact::FetchError::BudgetTooSmall { minimum }) => {
            if minimum > max_bytes as u64 {
                return Err(artifact_reads::ArtifactReadError::DeclaredTooLarge {
                    label: label.to_owned(),
                }
                .into());
            }
            let retry = ReadBudget::new(minimum).ok_or_else(|| {
                ToolOutputAssemblyError::ZeroArtifactBudget {
                    label: label.to_owned(),
                }
            })?;
            match artifacts.fetch(reference, 0, retry) {
                Ok(page) => (page, minimum),
                Err(_) => {
                    artifact_reads::note_uncacheable();
                    return Ok(unreadable());
                }
            }
        }
        Err(_) => {
            artifact_reads::note_uncacheable();
            return Ok(unreadable());
        }
    };
    artifact_reads::note_prefix_dependency(reference, used_budget);
    let bytes = page.bytes().to_vec();
    match std::str::from_utf8(&bytes) {
        Ok(_) => Ok(bytes),
        Err(error) => Ok(bytes[..error.valid_up_to()].to_vec()),
    }
}

fn image_call_index(budget_calls: Option<&[StoredCall]>) -> HashMap<ToolCallId, bool> {
    // Only native calls may interpret their output as our image receipt.
    // Explicit read provenance on `view_image` makes missing/damaged markers
    // corruption (`true`), while multimodal `read` requires the receipt prefix
    // (`false`) so normal text reads are never misclassified as corrupt images.
    budget_calls.map_or_else(HashMap::new, |calls| {
        calls
            .iter()
            .filter_map(|call| {
                if call.execution != ToolExecution::Local {
                    return None;
                }
                let tool = call.tool.as_ref()?.as_str();
                match tool {
                    VIEW_IMAGE_TOOL => match call.permission_tool.as_ref().map(|t| t.as_str()) {
                        Some("read") => Some((call.call.clone(), true)),
                        None => Some((call.call.clone(), call.image_read.is_some())),
                        Some(_) => None,
                    },
                    READ_TOOL => match call.permission_tool.as_ref().map(|t| t.as_str()) {
                        Some("read") => Some((call.call.clone(), false)),
                        None if call.image_read.is_some() => Some((call.call.clone(), false)),
                        _ => None,
                    },
                    _ => None,
                }
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::continuation::rows::{MAX_RECENT_MATERIALIZATION_BYTES, TOOL_ERROR_LABEL};
    use grapt_provider::ToolName;
    use grapt_store::event::session_tool_terminal;

    struct TestToolOutputHost;

    impl ToolOutputFormatHost for TestToolOutputHost {
        fn builtin_tools(&self) -> &'static [&'static str] {
            &["read", "shell", "skill", "edit", "patch", "apply_patch"]
        }

        fn decode_permission_ask(
            &self,
            _value: &serde_json::Value,
        ) -> Result<Option<PermissionAskRow>, Box<dyn std::error::Error + Send + Sync + 'static>>
        {
            Ok(Some(PermissionAskRow::Ignored))
        }

        fn replay_image(
            &self,
            _receipt: &str,
        ) -> Result<(CodexToolText, InputImages), Box<dyn std::error::Error + Send + Sync + 'static>>
        {
            Err("unexpected image replay in test".into())
        }

        fn codemode_public_cause(
            &self,
            _reason: ToolFailureReason,
            _prefix: &str,
        ) -> Option<String> {
            None
        }

        fn report_diagnostic(&self, _message: String) {}
    }

    fn assert_failure_case(
        artifacts: &FilesystemArtifactStore,
        tool: &str,
        action: Option<&str>,
        text: &str,
        expected: Option<&str>,
    ) -> Result<(), String> {
        let captured = artifacts
            .capture(
                std::io::Cursor::new(text.as_bytes()),
                grapt_store::artifact::CaptureBound::new(65_536, 65_536).ok_or("capture bound")?,
                grapt_store::artifact::ArtifactKind::CapturedOutput,
                grapt_store::artifact::Sensitivity::Ordinary,
            )
            .map_err(|e| e.to_string())?;
        let call = ToolCallId::new("call_skill_recovery").ok_or("call")?;
        let fact = session_tool_terminal::ToolTerminalFact::new(
            grapt_types::PhysicalAttemptId::new("pat_skill_recovery").ok_or("attempt")?,
            call.clone(),
            ToolTerminalOutcome::Failed {
                reason: ToolFailureReason::EffectFailed,
                detail: Some(
                    grapt_types::ToolTerminalArtifact::new(
                        captured.reference().clone(),
                        captured.disposition(),
                    )
                    .ok_or("terminal artifact")?,
                ),
            },
        );
        let calls = vec![StoredCall {
            seq: 1,
            identity_seq: None,
            message: "msg_skill_recovery".parse().map_err(|e| format!("{e}"))?,
            call,
            tool: Some(ToolName::new(tool).ok_or("tool")?),
            permission_tool: action
                .map(|name| ToolName::new(name).ok_or("action"))
                .transpose()?,
            arguments: CodexToolText::try_new("{}".to_owned()).map_err(|e| e.to_string())?,
            execution: ToolExecution::Local,
            image_read: None,
        }];
        let mut remaining = MAX_RECENT_MATERIALIZATION_BYTES;
        let outputs = assemble_outputs(
            &TestToolOutputHost,
            vec![(2, StoredTerminal::Readable(fact.clone()))],
            artifacts,
            Some((&mut remaining, &calls)),
            None,
            false,
        )
        .map_err(|e| e.to_string())?;
        let output = outputs.first().ok_or("output missing")?.output.as_str();
        if let Some(expected) = expected {
            assert!(output.contains(expected), "{output}");
        } else {
            assert_eq!(output, "Tool failed: EffectFailed");
        }
        assert!(!output.contains("PRIVATE"));
        assert!(!output.contains(r"\\?\"));
        assert_eq!(
            MAX_RECENT_MATERIALIZATION_BYTES - remaining,
            TOOL_ERROR_LABEL.len() + output.len() + 1
        );
        let mut exhausted = 0;
        assert!(assemble_outputs(
            &TestToolOutputHost,
            vec![(2, StoredTerminal::Readable(fact))],
            artifacts,
            Some((&mut exhausted, &calls)),
            None,
            false
        )
        .is_err());
        Ok(())
    }

    #[test]
    fn recent_skill_failure_retains_recovery_and_charges_it_without_foreign_text(
    ) -> Result<(), String> {
        let root =
            std::env::temp_dir().join(format!("grapt-engine-skill-failure-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let artifacts = FilesystemArtifactStore::open(
            &root,
            b"skill-failure".to_vec(),
            Box::new(grapt_store::SystemClock),
        )
        .map_err(|e| e.to_string())?;
        let detail = "Skill not found in the installed catalog. Nearest available skills: skill-creator. Use {} to list skills or query to search; use an exact installed id to load. A repository helper script is not automatically a skill; run its documented command instead.";
        let native = "shell failed (timeout)\nCause: shell timed out after 30000 ms\nStderr tail: last failure\nNext: Check effects before retrying.";
        let helper = "stopped at its time limit\nchild session: ses_child\noperation: sop_child\npartial report: found it";
        let long = format!("{helper}{}the conclusion", "é".repeat(8_000));
        let cut = both_ends(&long, MAX_TRUNCATED_RESULT_BYTES).into_owned();
        assert!(cut.starts_with(helper) && cut.ends_with("the conclusion"));
        for (tool, action, text, expected) in [
            ("subagent", Some("subagent"), helper.to_owned(), Some(helper)),
            ("subagent", Some("subagent"), long, Some(cut.as_str())),
            ("subagent", Some("mcp_foreign"), helper.to_owned(), None),
            // Recorded before the product masked what it quotes.
            ("subagent", Some("subagent"), "the child did not succeed: PRIVATE".to_owned(), None),
            ("skill", Some("skill"), detail.to_owned(), Some(detail)),
            ("skill", None, detail.to_owned(), Some(detail)),
            ("skill", Some("mcp_foreign"), detail.to_owned(), None),
            ("mcp_skill", Some("skill"), detail.to_owned(), None),
            ("skill", Some("skill"), format!("{detail} PRIVATE"), None),
            ("shell", Some("shell"), native.to_owned(), Some(native)),
            ("mcp_shell", Some("shell"), native.to_owned(), None),
            ("shell", None, native.to_owned(), Some(native)),
            ("shell", Some("mcp_foreign"), native.to_owned(), None),
            (
                "read",
                None,
                "read failed (preparation)\nCause: coding path is outside the workspace rooted at \\\\?\\C:\\work\nStderr tail: not applicable\nNext: Use shell/ssh for other trees.".to_owned(),
                Some(r"rooted at C:\work"),
            ),
            (
                "read",
                Some("read"),
                "read failed (read)\nCause: binary file\nStderr tail: not applicable\nNext: Choose a text file.".to_owned(),
                Some("binary file"),
            ),
        ] {
            assert_failure_case(&artifacts, tool, action, &text, expected)?;
        }
        drop(artifacts);
        std::fs::remove_dir_all(root).map_err(|e| e.to_string())?;
        Ok(())
    }

    fn completed_output(
        artifacts: &FilesystemArtifactStore,
        tool: &str,
        id: &str,
        text: &str,
        project_preview: bool,
    ) -> Result<String, String> {
        let captured = artifacts
            .capture(
                std::io::Cursor::new(text.as_bytes()),
                grapt_store::artifact::CaptureBound::new(65_536, 65_536).ok_or("capture bound")?,
                grapt_store::artifact::ArtifactKind::CapturedOutput,
                grapt_store::artifact::Sensitivity::Ordinary,
            )
            .map_err(|e| e.to_string())?;
        let call = ToolCallId::new(id).ok_or("call")?;
        let fact = session_tool_terminal::ToolTerminalFact::new(
            grapt_types::PhysicalAttemptId::new(format!("pat_{id}")).ok_or("attempt")?,
            call.clone(),
            ToolTerminalOutcome::Completed {
                output: Some(
                    grapt_types::ToolTerminalArtifact::new(
                        captured.reference().clone(),
                        captured.disposition(),
                    )
                    .ok_or("terminal artifact")?,
                ),
            },
        );
        let calls = vec![StoredCall {
            seq: 1,
            identity_seq: None,
            message: format!("msg_{id}").parse().map_err(|e| format!("{e}"))?,
            call,
            tool: Some(ToolName::new(tool).ok_or("tool")?),
            permission_tool: None,
            arguments: CodexToolText::try_new("{}".to_owned()).map_err(|e| e.to_string())?,
            execution: ToolExecution::Local,
            image_read: None,
        }];
        let outputs = assemble_outputs(
            &TestToolOutputHost,
            vec![(2, StoredTerminal::Readable(fact))],
            artifacts,
            None,
            Some(&calls),
            project_preview,
        )
        .map_err(|e| e.to_string())?;
        outputs
            .first()
            .map(|output| output.output.as_str().to_owned())
            .ok_or_else(|| "no projected output".into())
    }

    fn inserted_lines() -> String {
        (1..=128).map(|n| format!("inserted line {n}\n")).collect()
    }

    fn write_receipt(inserted: &str) -> String {
        serde_json::json!({
            "path": "big.rs",
            "bytes": inserted.len(),
            "created": false,
            "overwritten": true,
            "beforeBytes": 12,
            "files": [{
                "type": "update", "relativePath": "big.rs", "filePath": "big.rs",
                "patch": format!("--- big.rs\n+++ big.rs\n@@ -1,1 +1,128 @@\n-PLACEHOLDER\n+{inserted}"),
                "additions": 128, "deletions": 1, "patchOmitted": false
            }]
        })
        .to_string()
    }

    fn edit_receipt(inserted: &str) -> String {
        serde_json::json!({
            "path": "big.rs",
            "beforeBytes": 11,
            "afterBytes": inserted.len(),
            "sha256": "a".repeat(64),
            "exactReplacements": 1,
            "files": [{
                "type": "update", "relativePath": "big.rs", "filePath": "big.rs",
                "patch": format!("--- big.rs\n+++ big.rs\n@@ -1,1 +1,128 @@\n-PLACEHOLDER\n+{inserted}"),
                "additions": 128, "deletions": 1, "patchOmitted": false
            }]
        })
        .to_string()
    }

    fn patch_receipt(inserted: &str) -> String {
        serde_json::json!({
            "applied": ["big.rs"], "complete": true,
            "files": [{
                "relativePath": "big.rs", "patchOmitted": false, "countsAvailable": true,
                "additions": 128, "deletions": 1, "sha256": "b".repeat(64),
                "diff": {"firstLine": 1, "oldText": "PLACEHOLDER\n", "newText": inserted,
                         "omittedOldLines": 0, "omittedNewLines": 0}
            }]
        })
        .to_string()
    }

    fn compact_artifacts(label: &str) -> Result<FilesystemArtifactStore, String> {
        let root = std::env::temp_dir().join(format!(
            "grapt-engine-compact-{label}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        FilesystemArtifactStore::open(
            &root,
            b"compact-receipt".to_vec(),
            Box::new(grapt_store::SystemClock),
        )
        .map_err(|e| e.to_string())
    }

    #[test]
    fn preview_compacts_128_line_edit_patch_and_apply_patch_receipts() -> Result<(), String> {
        let artifacts = compact_artifacts("preview")?;
        let inserted = inserted_lines();
        for (tool, id, receipt) in [
            ("edit", "call_compact_edit", edit_receipt(&inserted)),
            ("write", "call_compact_write", write_receipt(&inserted)),
            ("patch", "call_compact_patch", patch_receipt(&inserted)),
            (
                "apply_patch",
                "call_compact_apply",
                patch_receipt(&inserted),
            ),
        ] {
            let projected = completed_output(&artifacts, tool, id, &receipt, true)?;
            assert!(
                projected.len() < 300,
                "{tool} preview not compact: {}",
                projected.len()
            );
            assert!(
                !projected.contains("inserted line 127"),
                "{tool}: {projected}"
            );
            let value: serde_json::Value =
                serde_json::from_str(&projected).map_err(|e| e.to_string())?;
            assert_eq!(value["files"][0]["relativePath"], "big.rs");
            assert_eq!(value["files"][0]["additions"], 128);
            assert_eq!(value["files"][0]["deletions"], 1);
            assert!(
                value["files"][0].get("diff").is_none() && value["files"][0].get("patch").is_none()
            );
            if tool == "edit" {
                assert_eq!(value["sha256"], "a".repeat(64));
                assert_eq!(value["exactReplacements"], 1);
            } else if tool == "write" {
                assert_eq!(value["created"], false);
                assert_eq!(value["overwritten"], true);
                assert_eq!(value["beforeBytes"], 12);
            } else {
                assert_eq!(value["complete"], true);
                assert_eq!(value["files"][0]["sha256"], "b".repeat(64));
            }
        }
        Ok(())
    }

    #[test]
    fn non_preview_preserves_full_diff_and_patch_for_ui_consumers() -> Result<(), String> {
        let artifacts = compact_artifacts("nonpreview")?;
        let inserted = inserted_lines();
        for (tool, id, receipt) in [
            ("edit", "call_rich_edit", edit_receipt(&inserted)),
            ("write", "call_rich_write", write_receipt(&inserted)),
            ("patch", "call_rich_patch", patch_receipt(&inserted)),
            ("apply_patch", "call_rich_apply", patch_receipt(&inserted)),
        ] {
            let projected = completed_output(&artifacts, tool, id, &receipt, false)?;
            assert_eq!(
                projected, receipt,
                "{tool} UI read must keep the stored artifact"
            );
            assert!(projected.contains("inserted line 127"));
        }
        Ok(())
    }

    #[test]
    fn preview_preserves_formatter_diff_and_incomplete_receipts() -> Result<(), String> {
        let artifacts = compact_artifacts("formatter")?;
        let inserted = inserted_lines();
        // A formatter changed the file after the edit: its diff must reach
        // the model even in preview projection.
        let mut formatted = serde_json::from_str::<serde_json::Value>(&patch_receipt(&inserted))
            .map_err(|e| e.to_string())?;
        formatted["formatting"] = serde_json::json!([{
            "path": "big.rs", "formatter": "test-fmt", "formatted": true, "changed": true,
            "file": {"relativePath": "big.rs", "patchOmitted": false, "countsAvailable": true,
                     "additions": 128, "deletions": 1,
                     "diff": {"firstLine": 1, "oldText": "PLACEHOLDER\n",
                              "newText": format!("{inserted}formatted marker\n"),
                              "omittedOldLines": 0, "omittedNewLines": 0}}
        }]);
        let receipt = formatted.to_string();
        let projected = completed_output(&artifacts, "patch", "call_fmt_patch", &receipt, true)?;
        assert!(projected.contains("formatted marker"), "{projected}");
        assert!(projected.contains("\"formatting\""), "{projected}");

        // An incomplete receipt is kept whole as well.
        let mut incomplete = serde_json::from_str::<serde_json::Value>(&patch_receipt(&inserted))
            .map_err(|e| e.to_string())?;
        incomplete["complete"] = serde_json::Value::Bool(false);
        let receipt = incomplete.to_string();
        let projected =
            completed_output(&artifacts, "patch", "call_incomplete_patch", &receipt, true)?;
        assert_eq!(projected, receipt);

        // A patch receipt missing explicit `complete: true` is kept whole.
        let mut missing_complete =
            serde_json::from_str::<serde_json::Value>(&patch_receipt(&inserted))
                .map_err(|e| e.to_string())?;
        missing_complete
            .as_object_mut()
            .ok_or("object")?
            .remove("complete");
        let receipt = missing_complete.to_string();
        let projected =
            completed_output(&artifacts, "patch", "call_missing_complete", &receipt, true)?;
        assert_eq!(projected, receipt);

        // Error-bearing receipts (top-level or per-file `ok: false`) are kept whole.
        let mut errored = serde_json::from_str::<serde_json::Value>(&edit_receipt(&inserted))
            .map_err(|e| e.to_string())?;
        errored["error"] = serde_json::json!("hook failed");
        let receipt = errored.to_string();
        let projected = completed_output(&artifacts, "edit", "call_err_edit", &receipt, true)?;
        assert_eq!(projected, receipt);

        let mut file_failed = serde_json::from_str::<serde_json::Value>(&patch_receipt(&inserted))
            .map_err(|e| e.to_string())?;
        file_failed["files"][0]["ok"] = serde_json::Value::Bool(false);
        let receipt = file_failed.to_string();
        let projected =
            completed_output(&artifacts, "patch", "call_file_ok_false", &receipt, true)?;
        assert_eq!(projected, receipt);

        // Unrecognized fields and `files[].filePath` survive compaction intact.
        let mut extra = serde_json::from_str::<serde_json::Value>(&edit_receipt(&inserted))
            .map_err(|e| e.to_string())?;
        extra["customNote"] = serde_json::json!("keep-me");
        let projected = completed_output(
            &artifacts,
            "edit",
            "call_extra_edit",
            &extra.to_string(),
            true,
        )?;
        let parsed: serde_json::Value =
            serde_json::from_str(&projected).map_err(|e| e.to_string())?;
        assert_eq!(parsed["customNote"], "keep-me");
        assert_eq!(parsed["files"][0]["filePath"], "big.rs");
        assert!(parsed["files"][0].get("patch").is_none());
        Ok(())
    }
}
