use grapt_session::AssistantMessage;
use grapt_types::SessionId;
use serde_json::{json, Value};

use crate::application::{
    application_read::ApplicationRead,
    public_content::{public_content, PUBLIC_CONTENT_BYTES},
    ServerApplication,
};
use crate::continuation;
use crate::public_terminal::{public_terminal, terminal_fragments};
use crate::tools;
use crate::usage;

mod image_failure;

#[cfg(test)]
thread_local! {
    /// History rows rendered from durable state on this thread: what a page
    /// read cost, for the paging witnesses.
    pub(crate) static RENDERED_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Count one history row rendered from durable state.
pub(super) fn rendered_row() {
    #[cfg(test)]
    RENDERED_ROWS.with(|rows| rows.set(rows.get() + 1));
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ToolStateJsonError {
    #[error("{0}")]
    Receipt(#[from] tools::sandbox::ReceiptError),
    #[error("{0}")]
    ImageReplay(#[from] tools::image::ImageReplayError),
    #[error("{0}")]
    Attachment(#[from] continuation::files::AttachmentError),
    #[error("{0}")]
    Encode(#[from] serde_json::Error),
}

#[cfg(test)]
impl From<ToolStateJsonError> for String {
    fn from(error: ToolStateJsonError) -> Self {
        error.to_string()
    }
}

#[cfg(test)]
impl From<AssistantJsonError> for String {
    fn from(error: AssistantJsonError) -> Self {
        error.to_string()
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum AssistantJsonError {
    #[error("{0}")]
    Read(String),
    #[error("assistant message {0} has no typed opening commit")]
    MissingOpening(String),
    #[error("request metadata is not an object")]
    MetadataNotObject,
    #[error("{0}")]
    Artifact(#[from] crate::application::ArtifactReadError),
    #[error("{0}")]
    ToolProjection(#[from] continuation::ToolHistoryError),
    #[error("{0}")]
    CachedToolProjection(String),
    #[error("tool {0} has no durable commit position")]
    MissingToolCommit(String),
    #[error("tool projection did not take the typed tool path")]
    UnexpectedToolKind,
    #[error("opaque content reached text projection")]
    UnexpectedOpaqueKind,
    #[error("{0}")]
    ToolState(#[from] ToolStateJsonError),
    #[error("{0}")]
    Encode(#[from] serde_json::Error),
}

impl ServerApplication {
    pub(crate) fn assistant_json(
        &self,
        session: &SessionId,
        message: &AssistantMessage,
    ) -> Result<String, AssistantJsonError> {
        let (session, message) = (session.clone(), message.clone());
        // A pooled snapshot on file stores: carry checks and artifact reads
        // never occupy the writer.
        self.read_blocking(
            move |read| read.assistant_json_with_tools(&session, &message, None, false),
            AssistantJsonError::Read,
        )
    }
}

impl ApplicationRead<'_, '_> {
    pub(super) fn assistant_json_with_tools(
        &self,
        session: &SessionId,
        message: &AssistantMessage,
        projections: Option<&continuation::ToolProjections>,
        cache_diagnostics: bool,
    ) -> Result<String, AssistantJsonError> {
        rendered_row();
        let created_ms = message
            .opened
            .as_ref()
            .map(|committed| committed.created_ms)
            .ok_or_else(|| {
                AssistantJsonError::MissingOpening(message.message.as_str().to_owned())
            })?;
        let (usage, observed_usage) = usage::history_usage(&message.usage)?;
        let mut request_metadata = if cache_diagnostics {
            self.app()
                .executor
                .cache_request_metadata(session, &message.attempt)
        } else {
            None
        }
        .unwrap_or_else(|| json!({}));
        let catalog = self.app().catalog_snapshot();
        request_metadata
            .as_object_mut()
            .ok_or(AssistantJsonError::MetadataNotObject)?
            .insert(
                "estimatedCost".into(),
                assistant_estimated_cost(&catalog, message),
            );
        let request_metadata = crate::application::metadata_bound::bounded(request_metadata);
        let request_metadata = format!(",\"metadata\":{request_metadata}");
        let content = self.render_assistant_content(session, message, projections)?;
        let (finish, error) = public_terminal(&message.terminal);

        let id = serde_json::to_string(message.message.as_str())?;
        let (agent, model) = match &message.selection {
            Some(selection) => {
                let mut model = json!({"providerID":selection.provider().as_str(),"id":selection.model().as_str()});
                if let Some(variant) = selection.variant() {
                    model["variant"] = json!(variant.as_str());
                }
                (selection.agent().as_str(), model)
            }
            None => (
                "default",
                json!({"providerID":catalog.provider,"id":catalog.model}),
            ),
        };
        let agent = serde_json::to_string(agent)?;
        let model = serde_json::to_string(&model)?;

        let tokens = match usage {
            Some(usage) => format!(
                ",\"tokens\":{{\"input\":{}.0,\"output\":{}.0,\"reasoning\":{}.0,\"cache\":{{\"read\":{}.0,\"write\":{}.0}}}}",
                usage.input,
                usage.output,
                usage.reasoning,
                usage.cache_read,
                usage.cache_write,
            ),
            None => String::new(),
        };
        let (finish, error) = terminal_fragments(finish, error)?;
        // V3 records actual settlement separately from preallocated event identity.
        // Legacy v2 retains its original wire behavior: no historic instant is invented.
        let completed = match &message.terminal_committed {
            Some(position) => {
                let observed = message
                    .completed_at
                    .map(|at| at.as_millis())
                    .unwrap_or(position.created_ms);
                format!(",\"completed\":{observed}.0")
            }
            None => String::new(),
        };
        Ok(format!(
            "{{\"type\":\"assistant\",\"id\":{id},\"time\":{{\"created\":{created_ms}.0{completed}}},\"agent\":{agent},\"model\":{model},\"content\":[{}],\"observedUsage\":{observed_usage}{request_metadata}{finish}{tokens}{error}}}",
            content.join(","),
        ))
    }

    fn render_assistant_content(
        &self,
        session: &SessionId,
        message: &AssistantMessage,
        projections: Option<&continuation::ToolProjections>,
    ) -> Result<Vec<String>, AssistantJsonError> {
        let mut content = Vec::new();
        let Some(items) = &message.content else {
            return Ok(content);
        };
        for held in items.items() {
            if matches!(held.item.kind(), grapt_types::ContentKind::Opaque) {
                continue;
            }
            let durable_text = self.app().read_artifact(held.item.payload())?;
            if let grapt_types::ContentKind::Tool { call } = held.item.kind() {
                let individual;
                let projection = match projections.and_then(|projections| projections.get(call)) {
                    Some(projection) => projection.as_ref().map_err(|error| {
                        AssistantJsonError::CachedToolProjection(error.to_string())
                    })?,
                    None => {
                        individual = continuation::project_tool(
                            self.inbox().store(),
                            self.app().executor.artifacts(),
                            session,
                            call,
                        )?;
                        &individual
                    }
                };
                let tool_created_ms = held
                    .committed
                    .as_ref()
                    .map(|position| position.created_ms)
                    .ok_or_else(|| AssistantJsonError::MissingToolCommit(call.to_string()))?;
                let call = serde_json::to_string(call.as_str())?;
                let name = serde_json::to_string(&projection.name)?;
                let state = tool_state_json(
                    projection,
                    self.app().executor.artifacts(),
                    message.terminal.is_some(),
                )?;
                content.push(format!(
                    "{{\"type\":\"tool\",\"id\":{call},\"name\":{name},\"state\":{state},\"time\":{{\"created\":{tool_created_ms}}}}}"
                ));
                continue;
            }
            let public_text = public_content(&durable_text);
            let public_truncated = public_text.len() < durable_text.len();
            let kind = match held.item.kind() {
                grapt_types::ContentKind::Text => "text",
                grapt_types::ContentKind::Reasoning => "reasoning",
                grapt_types::ContentKind::Tool { .. } => {
                    return Err(AssistantJsonError::UnexpectedToolKind);
                }
                grapt_types::ContentKind::Opaque => {
                    return Err(AssistantJsonError::UnexpectedOpaqueKind);
                }
            };
            let text = serde_json::to_string(public_text)?;
            let capture = match held.disposition {
                grapt_types::CaptureDisposition::Complete => "complete",
                grapt_types::CaptureDisposition::TruncatedAtBoundary { .. } => "truncated",
            };
            let state = serde_json::to_string(&json!({
                "durableCapture": capture,
                "durableBytes": durable_text.len(),
                "publicProjection": if public_truncated { "truncated" } else { "complete" },
                "publicBoundBytes": PUBLIC_CONTENT_BYTES,
            }))?;
            content.push(format!(
                "{{\"type\":\"{kind}\",\"text\":{text},\"state\":{state}}}"
            ));
        }
        Ok(content)
    }
}

/// Estimate one settled assistant row's API-equivalent cost: pinned rates
/// first, then the shared catalog estimate when the model is not in the pinned
/// snapshot and its provider is a configured non-subscription API account.
fn assistant_estimated_cost(
    catalog: &crate::application::CatalogProjection,
    message: &AssistantMessage,
) -> Value {
    let pinned = grapt_engine::usage_accounting::pricing::assistant_cost(message)
        .unwrap_or_else(|_| json!({"status":"unavailable", "reason":"usage-unavailable"}));
    if pinned.get("status").and_then(Value::as_str) != Some("unavailable")
        || pinned.get("reason").and_then(Value::as_str) != Some("model-price-unavailable")
    {
        return pinned;
    }
    let Some(selection) = &message.selection else {
        return pinned;
    };
    if catalog
        .protocols
        .get(selection.provider())
        .is_none_or(|family| *family == grapt_provider::ProtocolFamily::ChatGptCodex)
    {
        return pinned;
    }
    let Ok(usage) = grapt_types::usage::reconcile_recorded_usage(&message.usage) else {
        return pinned;
    };
    match crate::application::catalog_estimate(
        catalog,
        selection.provider(),
        selection.model(),
        &usage,
    )
    .ok()
    .flatten()
    {
        Some(amount) => json!({
            "status": "estimated",
            "usd": amount.amount(),
            "policy": "imported-catalog-usd-per-million",
            "scope": "assistant-message-api-equivalent",
        }),
        None => pinned,
    }
}

/// Whether a settled call's output is our image receipt: a local image read
/// proven by its read permission or its explicit local identity, or, for an
/// old auto-approved call with neither, by the receipt marker.
fn native_image_receipt(projection: &continuation::ToolProjection) -> bool {
    grapt_engine::continuation::tool_policies::is_native_image_receipt(
        projection.name.as_str(),
        projection.execution,
        projection
            .permission_tool
            .as_ref()
            .map(|tool| tool.as_str()),
        projection.image_read.is_some(),
        tools::image::has_receipt(&projection.output),
    ) && projection.settled
        && projection.error.is_none()
}

/// Bytes of a failure's text that reach the public view.
const PUBLIC_FAILURE_DETAIL_BYTES: usize = 2 * 1024;

/// One bounded public result view for live delivery and history hydration.
pub(crate) fn tool_state_json(
    projection: &continuation::ToolProjection,
    artifacts: &grapt_store::artifact::FilesystemArtifactStore,
    step_terminal: bool,
) -> Result<String, ToolStateJsonError> {
    let failure_source = eligible_public_failure_detail(projection)
        .map(|detail| crate::path_display::failure_text(&detail).into_owned());
    let failure_detail = failure_source.as_deref().and_then(|detail| {
        let mut end = detail.len().min(PUBLIC_FAILURE_DETAIL_BYTES);
        while !detail.is_char_boundary(end) {
            end = end.checked_sub(1)?;
        }
        Some(&detail[..end])
    });
    let image_description;
    let execution_receipt = (projection.execution == grapt_types::ToolExecution::Local
        && matches!(
            projection.name.as_str(),
            "shell" | "exec_command" | "write_stdin" | "request_sandbox_access"
        ))
    .then(|| tools::sandbox::project_receipt(&projection.output, PUBLIC_CONTENT_BYTES))
    .flatten()
    .transpose()?;
    let public_output = if native_image_receipt(projection) {
        image_description = tools::image::replay(&projection.output)?.0;
        image_description.as_str()
    } else if projection.error.is_some() {
        failure_detail.unwrap_or("")
    } else if let Some(receipt) = &execution_receipt {
        receipt.as_str()
    } else {
        public_content(&projection.output)
    };
    let attachments = projection
        .files
        .iter()
        .map(|file| continuation::files::content(file, artifacts))
        .collect::<Result<Vec<_>, _>>()?
        .join(",");
    let public_projection = if projection.error.is_some() && failure_detail.is_none() {
        "excluded"
    } else if public_output.len()
        < failure_source
            .as_deref()
            .map_or(projection.output.len(), str::len)
    {
        "truncated"
    } else {
        "complete"
    };
    let parts = StateParts {
        input: serde_json::to_string(&projection.input)?,
        output: serde_json::to_string(public_output)?,
        attachment_suffix: if attachments.is_empty() {
            String::new()
        } else {
            format!(",{attachments}")
        },
        error_content: error_content(failure_detail, &attachments)?,
        metadata: public_metadata(projection, public_projection)?,
    };
    Ok(state_json(
        projection,
        step_terminal,
        failure_detail,
        &parts,
    )?)
}

/// The encoded pieces one tool state is assembled from.
struct StateParts {
    input: String,
    output: String,
    attachment_suffix: String,
    error_content: String,
    metadata: String,
}

/// The `content` member of a failed state: its bounded detail, then any
/// attachments, or nothing when there are neither.
fn error_content(
    failure_detail: Option<&str>,
    attachments: &str,
) -> Result<String, serde_json::Error> {
    let error_text = failure_detail
        .map(|detail| {
            serde_json::to_string(detail)
                .map(|detail| format!("{{\"type\":\"text\",\"text\":{detail}}}"))
        })
        .transpose()?;
    let error_items = error_text
        .into_iter()
        .chain((!attachments.is_empty()).then(|| attachments.to_owned()))
        .collect::<Vec<_>>()
        .join(",");
    Ok(if error_items.is_empty() {
        String::new()
    } else {
        format!(",\"content\":[{error_items}]")
    })
}

/// The bounded, encoded metadata describing what the public view kept.
fn public_metadata(
    projection: &continuation::ToolProjection,
    public_projection: &str,
) -> Result<String, serde_json::Error> {
    let mut metadata = json!({
        "durableCapture": "complete",
        "durableBytes": projection.output.len(),
        "publicProjection": public_projection,
        "publicBoundBytes": if projection.error.is_some() {
            PUBLIC_FAILURE_DETAIL_BYTES
        } else {
            PUBLIC_CONTENT_BYTES
        },
    });
    if projection.name == tools::EDIT_TOOL && projection.settled && projection.error.is_none() {
        // A malformed receipt loses only its file list, never the page.
        let receipt = serde_json::from_str::<Value>(&projection.output).ok();
        if let Some(files) = receipt.as_ref().and_then(|receipt| receipt.get("files")) {
            metadata["files"] = files.clone();
        }
    }
    if let Some(reason) = &projection.input_invalid {
        metadata["inputError"] = Value::String(format!("Invalid tool arguments: {reason}"));
    }
    if let Some(progress) = &projection.progress {
        metadata["toolCalls"] = serde_json::to_value(progress.calls())?;
    }
    let metadata = crate::application::metadata_bound::bounded(metadata);
    serde_json::to_string(&metadata)
}

/// The state object for the tool's lifecycle point: failed, completed,
/// still running, or interrupted with no outcome.
fn state_json(
    projection: &continuation::ToolProjection,
    step_terminal: bool,
    failure_detail: Option<&str>,
    parts: &StateParts,
) -> Result<String, serde_json::Error> {
    let StateParts {
        input,
        output,
        attachment_suffix,
        error_content,
        metadata,
    } = parts;
    let state = match &projection.error {
        Some(message) => {
            let public_error = crate::path_display::failure_text(failure_detail.unwrap_or(message));
            let error = serde_json::to_string(
                &json!({"type":"ToolFailed","message":public_error}),
            )?;
            format!("{{\"status\":\"error\",\"input\":{input},\"error\":{error}{error_content},\"metadata\":{metadata}}}")
        }
        None if projection.settled => format!(
            "{{\"status\":\"completed\",\"input\":{input},\"content\":[{{\"type\":\"text\",\"text\":{output}}}{attachment_suffix}],\"metadata\":{metadata}}}"
        ),
        None if !step_terminal => format!(
            "{{\"status\":\"running\",\"input\":{input},\"metadata\":{metadata}}}"
        ),
        None => {
            // What the user can do next depends on whether the effect can have
            // happened; only an ask that was never granted proves it did not.
            let message = if projection.never_ran {
                "This tool was interrupted before it ran: its permission was never granted, so nothing was changed. Send a message to continue."
            } else {
                "This tool was interrupted before it reported an outcome, so it may have run. Check its effect, then send a message to continue."
            };
            let error = serde_json::to_string(
                &json!({"type":"ToolOutcomeUnavailable","message":message}),
            )?;
            format!("{{\"status\":\"error\",\"input\":{input},\"error\":{error},\"metadata\":{metadata}}}")
        }
    };
    Ok(state)
}

/// Only failures with durable typed provenance owned by this product are public.
/// A text prefix is content validation, never provenance: an MCP server can
/// return the same bytes but cannot become a builtin tool or mint a typed
/// AuthorityUnavailable terminal through the permission runner.
fn eligible_public_failure_detail(projection: &continuation::ToolProjection) -> Option<String> {
    if projection.failure_reason == Some(grapt_types::ToolFailureReason::PlanMode) {
        return Some(grapt_permission::session_mode::REFUSAL.to_owned());
    }
    let generic = projection.error.as_deref()?;
    if tools::codemode_failure::owns(
        &projection.name,
        projection.execution,
        projection
            .permission_tool
            .as_ref()
            .map(|tool| tool.as_str()),
    ) {
        let detail = projection
            .output
            .strip_prefix(generic)
            .and_then(|text| text.strip_prefix('\n'))
            .unwrap_or("");
        return tools::codemode_failure::public(projection.failure_reason?, detail);
    }
    borrowed_public_failure_detail(projection, generic).map(str::to_owned)
}

fn borrowed_public_failure_detail<'a>(
    projection: &'a continuation::ToolProjection,
    generic: &str,
) -> Option<&'a str> {
    let detail = projection
        .output
        .strip_prefix(generic)?
        .strip_prefix('\n')?;
    if matches!(
        projection.failure_reason,
        Some(
            grapt_types::ToolFailureReason::EffectFailed
                | grapt_types::ToolFailureReason::EffectUnknown
                | grapt_types::ToolFailureReason::AuthorityUnavailable
                | grapt_types::ToolFailureReason::InfrastructureFailed
                | grapt_types::ToolFailureReason::ApprovalUnavailable
        )
    ) {
        if let Some(detail) = tools::native_failure::public_detail(
            &projection.name,
            projection
                .permission_tool
                .as_ref()
                .map(|tool| tool.as_str()),
            projection.execution == grapt_types::ToolExecution::Local,
            detail,
        ) {
            return Some(detail);
        }
    }
    if projection.failure_reason == Some(grapt_types::ToolFailureReason::EffectFailed)
        && projection.execution == grapt_types::ToolExecution::Local
    {
        if let Some(public) = tools::public_failure::detail(
            &projection.name,
            projection
                .permission_tool
                .as_ref()
                .map(|tool| tool.as_str()),
            detail,
        ) {
            return Some(public);
        }
    }
    if projection.name == tools::image::TOOL {
        return image_failure::detail(projection, detail);
    }
    match projection.failure_reason {
        Some(grapt_types::ToolFailureReason::EffectFailed)
            if matches!(projection.name.as_str(),
                tools::WRITE_TOOL | tools::GLOB_TOOL | tools::GREP_TOOL |
                tools::READ_LINES_TOOL | tools::LIST_TOOL | tools::PATCH_TOOL) =>
        {
            Some(detail)
        }
        // Plan can fail before authorization. Publish only its complete fixed
        // validation messages, never an input-bearing provider/MCP suffix.
        Some(grapt_types::ToolFailureReason::EffectFailed)
            if projection.name == "skill" && detail == "tool preparation failed: skill discovery and loading are exclusive; omit id/file to search, or omit query/cursor to load" => { Some(detail) }
        Some(grapt_types::ToolFailureReason::EffectFailed)
            if projection.name == "skill" && projection.execution == grapt_types::ToolExecution::Local
                && projection.permission_tool.as_ref().is_none_or(|tool| tool.as_str() == "skill") =>
        {
            tools::public_missing_skill_detail(detail)
        }
        // Only what the product composes for a helper that did not finish: it
        // masks each part it quotes before recording it. Any other failure of
        // this tool, and a row recorded before that, stays generic.
        Some(grapt_types::ToolFailureReason::EffectFailed)
            if projection.name == tools::SUBAGENT_TOOL
                && projection.execution == grapt_types::ToolExecution::Local
                && projection
                    .permission_tool
                    .as_ref()
                    .is_none_or(|tool| tool.as_str() == tools::SUBAGENT_TOOL) =>
        {
            grapt_engine::continuation::tool_policies::helper_failure_public_detail(detail)
        }
        Some(grapt_types::ToolFailureReason::EffectFailed)
            if projection.name == tools::PLAN_TOOL && matches!(detail,
                "tool preparation failed: at most one plan step may be in_progress"
                | "tool preparation failed: plan requires at most 64 nonempty steps of 1024 bytes and explanation of 4096 bytes"
            ) => { Some(detail) }
        Some(grapt_types::ToolFailureReason::EffectFailed)
            if projection.name == tools::APPLY_PATCH_TOOL && projection.execution == grapt_types::ToolExecution::Local && projection.permission_tool
                .as_ref().is_some_and(|tool| tool.as_str() == "patch") => { Some(detail) }
        Some(grapt_types::ToolFailureReason::EffectFailed)
            if projection.name == tools::HISTORY_TOOL
                && detail.starts_with("tool preparation failed: ") =>
        {
            Some(detail)
        }
        Some(grapt_types::ToolFailureReason::AuthorityUnavailable)
            if matches!(
                detail,
                tools::PERMISSION_REJECTED_DETAIL | tools::LEGACY_PERMISSION_REJECTED_DETAIL
            ) || detail.starts_with(tools::PERMISSION_REJECTED_REASON) =>
        {
            Some(detail)
        }
        _ => None,
    }
}

#[cfg(test)]
mod recovery_tests;

/// The producer path the live failure used: a settled edit receipt whose diff
/// previews, and an active call's nested tool progress, each over the reader's
/// bound. Every generated state must stay readable, name what went, and keep
/// the fields that explain it.
#[cfg(test)]
mod metadata_bound_tests {
    use serde_json::{json, Value};

    use super::tool_state_json;
    use crate::continuation;
    use crate::tools;

    fn artifact_store(
        name: &str,
    ) -> Result<
        (
            std::path::PathBuf,
            grapt_store::artifact::FilesystemArtifactStore,
        ),
        String,
    > {
        let root = std::env::temp_dir().join(format!("grapt-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let artifacts = grapt_store::artifact::FilesystemArtifactStore::open(
            root.join("artifacts"),
            b"metadata-bound".to_vec(),
            Box::new(grapt_store::SystemClock),
        )
        .map_err(|error| error.to_string())?;
        Ok((root, artifacts))
    }

    fn edit_receipt(preview: &str) -> String {
        json!({
            "files": [
                {"relativePath": "a.rs", "diff": {"oldText": preview, "newText": preview}},
                {"relativePath": "b.rs", "diff": {"oldText": preview, "newText": preview}},
            ],
        })
        .to_string()
    }

    #[test]
    fn oversized_edit_receipt_is_bounded_and_marked_in_tool_state() -> Result<(), String> {
        let (root, artifacts) = artifact_store("metadata-bound-edit")?;
        let preview = "x".repeat(5_000);
        let state = tool_state_json(
            &continuation::ToolProjection {
                execution: grapt_types::ToolExecution::Local,
                name: tools::EDIT_TOOL.to_owned(),
                permission_tool: None,
                image_read: None,
                input: json!({"path": "a.rs"}),
                input_invalid: None,
                output: edit_receipt(&preview),
                error: None,
                failure_reason: None,
                settled: true,
                never_ran: false,
                progress: None,
                files: Vec::new(),
            },
            &artifacts,
            true,
        )?;
        serde_json::from_str::<grapt_api::wire::SessionMessageToolStateCompletedDto>(&state)
            .map_err(|error| format!("reader refused the bounded tool state: {error}"))?;
        let state: Value = serde_json::from_str(&state).map_err(|error| error.to_string())?;
        assert!(state["metadata"].get("files").is_none());
        assert_eq!(
            state["metadata"][crate::application::metadata_bound::DROPPED]["omitted"][0],
            "files"
        );
        assert_eq!(state["metadata"]["durableCapture"], "complete");
        drop(artifacts);
        std::fs::remove_dir_all(root).map_err(|error| error.to_string())?;
        Ok(())
    }

    #[test]
    fn oversized_nested_tool_calls_are_bounded_and_marked_in_tool_state() -> Result<(), String> {
        let (root, artifacts) = artifact_store("metadata-bound-calls")?;
        let calls = (0..40)
            .map(|index| {
                grapt_api::wire::ToolProgressEntry::new(
                    "read",
                    grapt_api::wire::ToolProgressStatus::Running,
                )
                .and_then(|entry| entry.with_message(&format!("{} {index}", "d".repeat(400))))
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(str::to_owned)?;
        let progress = grapt_api::wire::ToolProgressMetadata::new(calls).map_err(str::to_owned)?;
        let state = tool_state_json(
            &continuation::ToolProjection {
                execution: grapt_types::ToolExecution::Local,
                name: "read".to_owned(),
                permission_tool: None,
                image_read: None,
                input: json!({}),
                input_invalid: None,
                output: "done".to_owned(),
                error: None,
                failure_reason: None,
                settled: true,
                never_ran: false,
                progress: Some(progress),
                files: Vec::new(),
            },
            &artifacts,
            true,
        )?;
        serde_json::from_str::<grapt_api::wire::SessionMessageToolStateCompletedDto>(&state)
            .map_err(|error| format!("reader refused the bounded tool state: {error}"))?;
        let state: Value = serde_json::from_str(&state).map_err(|error| error.to_string())?;
        assert!(state["metadata"].get("toolCalls").is_none());
        assert_eq!(
            state["metadata"][crate::application::metadata_bound::DROPPED]["omitted"][0],
            "toolCalls"
        );
        assert_eq!(state["status"], "completed");
        drop(artifacts);
        std::fs::remove_dir_all(root).map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Nothing optional explains an over-budget projection: the tool state
    /// keeps the marker alone, still says why, and stays readable.
    #[test]
    fn an_unexplained_over_budget_projection_keeps_only_the_marker() -> Result<(), String> {
        let (root, artifacts) = artifact_store("metadata-bound-fallback")?;
        let state = tool_state_json(
            &continuation::ToolProjection {
                execution: grapt_types::ToolExecution::Local,
                name: "read".to_owned(),
                permission_tool: None,
                image_read: None,
                input: json!({}),
                input_invalid: Some("r".repeat(9_000)),
                output: "done".to_owned(),
                error: None,
                failure_reason: None,
                settled: true,
                never_ran: false,
                progress: None,
                files: Vec::new(),
            },
            &artifacts,
            true,
        )?;
        serde_json::from_str::<grapt_api::wire::SessionMessageToolStateCompletedDto>(&state)
            .map_err(|error| format!("reader refused the bounded tool state: {error}"))?;
        let state: Value = serde_json::from_str(&state).map_err(|error| error.to_string())?;
        let marker = &state["metadata"][crate::application::metadata_bound::DROPPED];
        assert!(marker["reason"].is_string(), "the marker says why");
        assert_eq!(marker["omitted"], json!([]));
        assert_eq!(state["status"], "completed");
        drop(artifacts);
        std::fs::remove_dir_all(root).map_err(|error| error.to_string())?;
        Ok(())
    }

    #[test]
    fn estimated_cost_refuses_subscription_and_unconfigured_providers() -> Result<(), String> {
        use grapt_provider::ProtocolFamily;
        use grapt_types::{
            AgentId, AttemptUsage, MessageId, ModelId, PhysicalAttemptId, ProjectId, ProviderId,
            StepNumber, TokenCount, UsageField, UsageObservationPhase,
        };
        let field = |n| {
            TokenCount::new(n)
                .map(UsageField::reported)
                .map_err(|e| e.to_string())
        };
        let attempt = PhysicalAttemptId::new("pat_cost").ok_or("attempt")?;
        let openai = ProviderId::new("openai").ok_or("provider")?;
        let message = grapt_session::AssistantMessage {
            message: "msg_cost".parse::<MessageId>().map_err(|e| e.to_string())?,
            step: StepNumber::new(1).ok_or("step")?,
            attempt: attempt.clone(),
            usage_attempt: attempt,
            opened_at_seq: 1,
            selection: Some(
                grapt_store::event::session_message::AssistantSelection::new(
                    AgentId::new("default").ok_or("agent")?,
                    openai.clone(),
                    ModelId::new("gpt-5.4-mini").ok_or("model")?,
                    None,
                ),
            ),
            opened: None,
            content: None,
            terminal: None,
            terminal_committed: None,
            completed_at: None,
            updated_ms: None,
            updated: None,
            usage: vec![grapt_types::RecordedAttemptUsage::V2(
                AttemptUsage::observed(
                    field(1_000)?,
                    field(1_000)?,
                    field(100)?,
                    UsageField::ABSENT,
                    field(0)?,
                    field(0)?,
                    UsageField::ABSENT,
                    UsageObservationPhase::Terminal,
                ),
            )],
        };
        let project = ProjectId::new("prj_cost").ok_or("project")?;
        let make_catalog = |protocols| crate::application::CatalogProjection {
            accounts: Default::default(),
            protocols,
            inventory: None,
            cached_catalog: None,
            project: project.clone(),
            directory: "/work".into(),
            provider: "openai".into(),
            model: "gpt-5.4-mini".into(),
            default_effort: None,
            credential_record: None,
            service_tiers: Default::default(),
            unavailable: Default::default(),
        };
        let unavailable = json!({"status": "unavailable", "reason": "model-price-unavailable"});
        // Active ChatGptCodex subscription provider stays unavailable.
        let codex = make_catalog(std::collections::BTreeMap::from([(
            openai.clone(),
            ProtocolFamily::ChatGptCodex,
        )]));
        assert_eq!(
            super::assistant_estimated_cost(&codex, &message),
            unavailable
        );
        // Removed / unconfigured provider stays unavailable.
        let removed = make_catalog(std::collections::BTreeMap::new());
        assert_eq!(
            super::assistant_estimated_cost(&removed, &message),
            unavailable
        );
        // Configured API provider estimates via imported catalog policy.
        let api = make_catalog(std::collections::BTreeMap::from([(
            openai,
            ProtocolFamily::OpenAiResponses,
        )]));
        let estimated = super::assistant_estimated_cost(&api, &message);
        assert_eq!(estimated["status"], "estimated");
        assert_eq!(estimated["policy"], "imported-catalog-usd-per-million");
        assert!(estimated["usd"].as_f64().is_some_and(|v| v > 0.0));
        Ok(())
    }
}
