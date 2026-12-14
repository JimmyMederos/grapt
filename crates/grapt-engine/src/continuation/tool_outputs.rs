//! Bounded assembly of durable tool terminal rows into model-visible outputs.

use std::collections::{HashMap, HashSet};

use grapt_provider::CodexToolText;
use grapt_store::artifact::{ArtifactStore, FilesystemArtifactStore, ReadBudget};
use grapt_store::event::session_tool_terminal::{StoredTerminal, ToolTerminalFact};
use grapt_types::{
    CaptureDisposition, ToolCallId, ToolExecution, ToolFailureReason, ToolTerminalOutcome,
};

use super::artifact_reads::{
    self, fetch_bytes_bounded, tool_artifact_read_bound, ArtifactReadError, OutputReads,
};
use super::recent;
use super::rows::{StoredCall, StoredOutput};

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

/// Product-owned tool formatting policies injected into durable output assembly.
pub trait ToolOutputFormatHost {
    fn is_previewed_tool(&self, tool: &str) -> bool;
    fn project_preview(
        &self,
        tool: &str,
        call: &ToolCallId,
        text: &str,
    ) -> Result<CodexToolText, Box<dyn std::error::Error + Send + Sync + 'static>>;
    fn image_tool_name(&self) -> &str;
    fn has_image_receipt(&self, text: &str) -> bool;
    fn replay_image_description(
        &self,
        text: &str,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync + 'static>>;
    fn codemode_owns(
        &self,
        tool: &str,
        execution: ToolExecution,
        permission_tool: Option<&str>,
    ) -> bool;
    fn codemode_public_cause(&self, reason: ToolFailureReason, prefix: &str) -> Option<String>;
    fn public_missing_skill_detail(&self, text: &str) -> Option<String>;
    fn native_failure_max_bytes(&self) -> usize;
    fn native_failure_public_detail(
        &self,
        tool: &str,
        action: Option<&str>,
        text: &str,
    ) -> Option<String>;
    fn format_failure_text(&self, text: &str) -> String;
    fn report_diagnostic(&self, message: String);
}

#[derive(Debug, thiserror::Error)]
pub enum ToolOutputAssemblyError {
    #[error("{0}")]
    ArtifactUnreadable(#[from] ArtifactReadError),
    #[error("{0}")]
    OutputTooLarge(#[source] grapt_provider::CodexToolTextTooLarge),
    #[error("{0}")]
    PreviewTooLarge(#[source] Box<dyn std::error::Error + Send + Sync + 'static>),
    #[error("CodeMode cause read bound invalid")]
    InvalidCodeModeReadBudget,
    #[error("{label} artifact read bound is zero")]
    ZeroArtifactBudget { label: String },
    #[error("tool output artifact is not UTF-8")]
    InvalidOutputUtf8(#[source] std::str::Utf8Error),
}

impl From<ToolOutputAssemblyError> for recent::WindowError {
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
) -> Result<Vec<StoredOutput>, recent::WindowError> {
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
        })
    })
    .collect()
}

struct OutputCallIndex<'a> {
    previewed_calls: HashMap<&'a ToolCallId, &'a str>,
    native_calls: HashMap<ToolCallId, (String, Option<String>)>,
    skill_calls: HashSet<ToolCallId>,
    image_calls: HashMap<ToolCallId, bool>,
    codemode_calls: HashSet<ToolCallId>,
}

impl<'a> OutputCallIndex<'a> {
    fn build(
        host: &dyn ToolOutputFormatHost,
        budget_calls: Option<&'a [StoredCall]>,
        context_calls: Option<&'a [StoredCall]>,
        project_preview: bool,
    ) -> Self {
        let previewed_calls = if project_preview {
            context_calls
                .into_iter()
                .flatten()
                .filter(|call| call.execution == ToolExecution::Local)
                .filter_map(|call| {
                    let tool = call.tool.as_ref()?.as_str();
                    host.is_previewed_tool(tool).then_some((&call.call, tool))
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
        let skill_calls = budget_calls.map_or_else(HashSet::new, |calls| {
            calls
                .iter()
                .filter(|call| {
                    call.execution == ToolExecution::Local
                        && call
                            .tool
                            .as_ref()
                            .is_some_and(|tool| tool.as_str() == "skill")
                        && call
                            .permission_tool
                            .as_ref()
                            .is_none_or(|tool| tool.as_str() == "skill")
                })
                .map(|call| call.call.clone())
                .collect()
        });
        let image_calls = image_call_index(host.image_tool_name(), budget_calls);
        let codemode_calls = context_calls
            .or(budget_calls)
            .map_or_else(HashSet::new, |calls| {
                calls
                    .iter()
                    .filter(|call| {
                        host.codemode_owns(
                            call.tool.as_ref().map_or("", |tool| tool.as_str()),
                            call.execution,
                            call.permission_tool.as_ref().map(|tool| tool.as_str()),
                        )
                    })
                    .map(|call| call.call.clone())
                    .collect()
            });
        Self {
            previewed_calls,
            native_calls,
            skill_calls,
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
            let prefix = artifacts.fetch(artifact.reference(), 0, bound);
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
    host: &dyn ToolOutputFormatHost,
    reads: &OutputReads<'_>,
    index: &OutputCallIndex<'_>,
    fact: &ToolTerminalFact,
    public_cause: Option<String>,
    error: &str,
    budget: &mut usize,
) -> Result<String, recent::WindowError> {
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
            host.public_missing_skill_detail(text.as_str())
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
            ) && artifact.reference().length() <= host.native_failure_max_bytes() as u64
        }) {
            let text = reads.text(
                artifact.reference(),
                artifact.disposition(),
                "native failure",
            )?;
            host.native_failure_public_detail(tool, action.as_deref(), text.as_str())
        } else {
            None
        }
    } else {
        None
    };
    let detail = detail
        .filter(|text| !text.is_empty())
        .map(|text| host.format_failure_text(&text));
    let charge = recent::TOOL_ERROR_LABEL
        .len()
        .checked_add(error.len())
        .and_then(|value| value.checked_add(detail.as_ref().map_or(0, |text| text.len() + 1)))
        .and_then(|value| value.checked_add(1))
        .ok_or("recent tool outputs overflow the request context bound")?;
    recent::charge_recent(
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
) -> Result<String, recent::WindowError> {
    let reference = artifact.reference();
    let charged_units = if reference.length() <= recent::TOOL_OUTPUT_MAX_UNITS as u64 {
        reference.length() as usize
    } else {
        recent::MAX_TRUNCATED_RESULT_BYTES
    };
    let charge = recent::TOOL_RESULT_LABEL
        .len()
        .checked_add(charged_units)
        .and_then(|value| value.checked_add(1))
        .ok_or("recent tool outputs overflow the request context bound")?;
    recent::charge_recent(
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
            .is_some_and(|proven| *proven || host.has_image_receipt(&text))
    {
        let full = reads.text(reference, artifact.disposition(), "image output")?;
        // A later chunk can fail after the first verified.
        if reads.unreadable() {
            Ok(full.as_str().to_owned())
        } else {
            match host.replay_image_description(full.as_str()) {
                Ok(description) => Ok(description),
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
) -> Result<Vec<RawStoredOutput>, recent::WindowError> {
    let index = OutputCallIndex::build(
        host,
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
                (_, Some(error)) => resolve_budgeted_error(
                    host,
                    &reads,
                    &index,
                    &fact,
                    public_cause,
                    error,
                    budget,
                )?,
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
            host.format_failure_text(&text)
        } else {
            text
        };
        let output_text = if let Some(tool) = index.previewed_calls.get(fact.call()) {
            host.project_preview(tool, fact.call(), &text)
                .map_err(ToolOutputAssemblyError::PreviewTooLarge)?
                .as_str()
                .to_owned()
        } else {
            text
        };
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
    let page = match artifacts.fetch(reference, 0, budget) {
        Ok(page) => page,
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
                Ok(page) => page,
                Err(_) => return Ok(unreadable()),
            }
        }
        Err(_) => return Ok(unreadable()),
    };
    let bytes = page.bytes().to_vec();
    match std::str::from_utf8(&bytes) {
        Ok(_) => Ok(bytes),
        Err(error) => Ok(bytes[..error.valid_up_to()].to_vec()),
    }
}

fn image_call_index(
    image_tool: &str,
    budget_calls: Option<&[StoredCall]>,
) -> HashMap<ToolCallId, bool> {
    // Only native calls may interpret their output as our image receipt.
    // Explicit read provenance also makes missing/damaged markers corruption.
    budget_calls.map_or_else(HashMap::new, |calls| {
        calls
            .iter()
            .filter_map(|call| {
                if call.execution != ToolExecution::Local
                    || call
                        .tool
                        .as_ref()
                        .is_none_or(|tool| tool.as_str() != image_tool)
                {
                    return None;
                }
                match call.permission_tool.as_ref().map(|tool| tool.as_str()) {
                    Some("read") => Some((call.call.clone(), true)),
                    None => Some((call.call.clone(), call.image_read.is_some())),
                    Some(_) => None,
                }
            })
            .collect()
    })
}
