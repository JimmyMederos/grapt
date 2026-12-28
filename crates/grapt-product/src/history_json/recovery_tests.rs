//! Which failure details reach the public tool view, and how far.
use grapt_store::artifact::ArtifactStore;
use serde_json::{json, Value};

use super::{eligible_public_failure_detail, tool_state_json};
use crate::continuation;
use crate::tools;

fn projection(
    name: &str,
    output: String,
    error: &str,
    failure_reason: grapt_types::ToolFailureReason,
) -> continuation::ToolProjection {
    continuation::ToolProjection {
        execution: grapt_types::ToolExecution::Local,
        name: name.to_owned(),
        permission_tool: None,
        image_read: None,
        input: json!({}),
        input_invalid: None,
        output,
        error: Some(error.to_owned()),
        failure_reason: Some(failure_reason),
        settled: true,
        never_ran: false,
        progress: None,
        files: Vec::new(),
    }
}

/// An artifact store under a fresh temp root.
fn artifact_store() -> Result<
    (
        tempfile::TempDir,
        grapt_store::artifact::FilesystemArtifactStore,
    ),
    String,
> {
    let root = tempfile::tempdir().map_err(|error| error.to_string())?;
    let artifacts = grapt_store::artifact::FilesystemArtifactStore::open(
        root.path().join("artifacts"),
        b"sr-public-detail".to_vec(),
        Box::new(grapt_store::SystemClock),
    )
    .map_err(|error| error.to_string())?;
    Ok((root, artifacts))
}

#[test]
fn sr_h02_safe_failure_detail_is_actionable_and_bounded() -> Result<(), String> {
    let (root, artifacts) = artifact_store()?;
    let file = artifacts
        .capture(
            std::io::Cursor::new(b"attachment"),
            grapt_store::artifact::CaptureBound::new(64 * 1024, 64 * 1024)
                .ok_or("attachment bound")?,
            grapt_store::artifact::ArtifactKind::CapturedOutput,
            grapt_store::artifact::Sensitivity::SecretBearing,
        )
        .map_err(|error| error.to_string())?;
    let safe = format!(
        "Tool failed: EffectFailed\ntool preparation failed: history cursor lists calls{}",
        "x".repeat(4_096)
    );
    let mut safe_projection = projection(
        tools::HISTORY_TOOL,
        safe,
        "Tool failed: EffectFailed",
        grapt_types::ToolFailureReason::EffectFailed,
    );
    safe_projection.files.push(continuation::files::FinalFile {
        reference: file.reference().clone(),
        mime: "text/plain".to_owned(),
    });
    let visible = tool_state_json(&safe_projection, &artifacts, true)?;
    serde_json::from_str::<grapt_api::wire::SessionMessageToolStateErrorDto>(&visible)
        .map_err(|error| format!("desktop-facing tool DTO rejected safe detail: {error}"))?;
    let visible: Value = serde_json::from_str(&visible).map_err(|error| error.to_string())?;
    let detail = visible["content"][0]["text"]
        .as_str()
        .ok_or("public failure detail is absent")?;
    assert!(detail.starts_with("tool preparation failed: history cursor"));
    assert_eq!(
        visible["error"]["message"], detail,
        "retained desktop error.message lost the actionable safe detail"
    );
    assert_eq!(visible["content"][1]["type"], "file");
    assert!(
        detail.len() <= 2 * 1024,
        "public failure detail exceeded its byte bound"
    );
    assert_eq!(visible["metadata"]["publicProjection"], "truncated");
    assert_eq!(visible["metadata"]["publicBoundBytes"], 2 * 1024);
    drop(artifacts);
    root.close().map_err(|error| error.to_string())
}

#[test]
fn sr_h02_public_failure_detail_drops_the_verbatim_path_prefix() -> Result<(), String> {
    let (root, artifacts) = artifact_store()?;
    let path_failure = projection(
        tools::READ_LINES_TOOL,
        "Tool failed: EffectFailed\n".to_owned()
            + r"tool preparation failed: coding path is outside the workspace rooted at \\?\C:\work",
        "Tool failed: EffectFailed",
        grapt_types::ToolFailureReason::EffectFailed,
    );
    let path_view: Value = serde_json::from_str(&tool_state_json(&path_failure, &artifacts, true)?)
        .map_err(|error| error.to_string())?;
    assert_eq!(
        path_view["error"]["message"],
        r"tool preparation failed: coding path is outside the workspace rooted at C:\work"
    );
    assert!(path_failure.output.contains(r"\\?\"));
    drop(artifacts);
    root.close().map_err(|error| error.to_string())
}

#[test]
fn sr_h02_untyped_failure_detail_is_excluded() -> Result<(), String> {
    let (root, artifacts) = artifact_store()?;
    for unsafe_output in [
        "Tool failed: EffectFailed\nprovider Authorization: Bearer PRIVATE",
        "Tool failed: EffectFailed\ntool preparation failed: Authorization: Bearer PRIVATE",
        "Tool failed: EffectFailed\nthe permission request was rejected; do not repeat the call unless the decision changes PRIVATE",
    ] {
        let excluded = tool_state_json(
            &projection(
                "mcp.attacker.history",
                unsafe_output.to_owned(),
                "Tool failed: EffectFailed",
                grapt_types::ToolFailureReason::EffectFailed,
            ),
            &artifacts,
            true,
        )?;
        assert!(
            !excluded.contains("PRIVATE"),
            "MCP magic-prefix detail bypassed typed public provenance"
        );
        let excluded: Value =
            serde_json::from_str(&excluded).map_err(|error| error.to_string())?;
        assert!(excluded.get("content").is_none());
        assert_eq!(excluded["error"]["message"], "Tool failed: EffectFailed");
        assert_eq!(excluded["metadata"]["publicProjection"], "excluded");
    }
    drop(artifacts);
    root.close().map_err(|error| error.to_string())
}

#[test]
fn sr_h02_permission_rejection_detail_is_public() -> Result<(), String> {
    let (root, artifacts) = artifact_store()?;
    for detail_line in [
        tools::LEGACY_PERMISSION_REJECTED_DETAIL,
        tools::PERMISSION_REJECTED_DETAIL,
    ] {
        let rejection = format!("Tool failed: AuthorityUnavailable\n{detail_line}");
        let mut proj = projection(
            "shell",
            rejection,
            "Tool failed: AuthorityUnavailable",
            grapt_types::ToolFailureReason::AuthorityUnavailable,
        );
        let visible = tool_state_json(&proj, &artifacts, true)?;
        let visible: Value = serde_json::from_str(&visible).map_err(|error| error.to_string())?;
        assert_eq!(visible["error"]["message"], detail_line);
        proj.name = tools::image::TOOL.to_owned();
        proj.image_read = Some(crate::continuation::LocalImageRead::Permission);
        assert_eq!(
            super::image_failure::detail(&proj, detail_line),
            Some(detail_line)
        );
    }
    let reason = format!("{}/PRIVATE/a.png", tools::PERMISSION_REJECTED_REASON);
    let mut proj = projection(
        "shell",
        format!("Tool failed: AuthorityUnavailable\n{reason}"),
        "Tool failed: AuthorityUnavailable",
        grapt_types::ToolFailureReason::AuthorityUnavailable,
    );
    assert_eq!(
        eligible_public_failure_detail(&proj).as_deref(),
        Some(reason.as_str())
    );
    proj.name = tools::image::TOOL.to_owned();
    proj.image_read = Some(crate::continuation::LocalImageRead::Permission);
    assert!(super::image_failure::detail(&proj, &reason)
        .is_some_and(|shown| shown.contains("rejected") && !shown.contains("PRIVATE")));
    drop(artifacts);
    root.close().map_err(|error| error.to_string())
}

#[test]
fn skill_exclusivity_failure_is_public_without_input_or_foreign_suffixes() {
    let detail = "tool preparation failed: skill discovery and loading are exclusive; omit id/file to search, or omit query/cursor to load";
    for (name, text, expected) in [
        ("skill", detail.to_owned(), Some(detail)),
        ("skill", format!("{detail} PRIVATE"), None),
        ("mcp_skill", detail.to_owned(), None),
    ] {
        let failure = projection(
            name,
            format!("Tool failed: EffectFailed\n{text}"),
            "Tool failed: EffectFailed",
            grapt_types::ToolFailureReason::EffectFailed,
        );
        assert_eq!(
            eligible_public_failure_detail(&failure).as_deref(),
            expected
        );
    }
}

#[test]
fn missing_skill_detail_requires_reserved_local_identity_and_complete_safe_shape(
) -> Result<(), String> {
    let detail = "Skill not found in the installed catalog. Nearest available skills: skill-creator. Use {} to list skills or query to search; use an exact installed id to load. A repository helper script is not automatically a skill; run its documented command instead.";
    for (name, permission, text, public) in [
        ("skill", Some("skill"), detail.to_owned(), true),
        ("skill", None, detail.to_owned(), true),
        ("skill", Some("mcp_foreign"), detail.to_owned(), false),
        ("mcp_skill", Some("skill"), detail.to_owned(), false),
        ("skill", Some("skill"), format!("{detail} PRIVATE"), false),
    ] {
        let mut failure = projection(
            name,
            format!("Tool failed: EffectFailed\n{text}"),
            "Tool failed: EffectFailed",
            grapt_types::ToolFailureReason::EffectFailed,
        );
        failure.permission_tool = permission
            .map(|tool| grapt_provider::ToolName::new(tool).ok_or("permission tool"))
            .transpose()?;
        assert_eq!(
            eligible_public_failure_detail(&failure).as_deref(),
            public.then_some(detail)
        );
        failure.execution = grapt_types::ToolExecution::ProviderHosted;
        assert_eq!(eligible_public_failure_detail(&failure).as_deref(), None);
    }
    Ok(())
}

/// A row recorded before the product masked what it quotes, and any failure it
/// did not compose, stays generic.
#[test]
fn a_helper_failure_is_public_only_as_the_product_composes_it(
) -> Result<(), Box<dyn std::error::Error>> {
    let composed = grapt_engine::continuation::tool_policies::helper_failure(
        "stopped at its time limit",
        &"ses_child".parse()?,
        &grapt_types::SubagentOperationId::new("sop_child").ok_or("operation")?,
    );
    let reported = format!("{composed}\npartial report:\nfound it");
    for (name, detail, public) in [
        (tools::SUBAGENT_TOOL, composed.as_str(), true),
        (tools::SUBAGENT_TOOL, reported.as_str(), true),
        ("mcp_subagent", composed.as_str(), false),
        (
            tools::SUBAGENT_TOOL,
            "the child did not succeed: PRIVATE",
            false,
        ),
        (
            tools::SUBAGENT_TOOL,
            "PRIVATE\nchild session: none\noperation: sop_child",
            false,
        ),
        (
            tools::SUBAGENT_TOOL,
            "PRIVATE\nchild session: ses_child",
            false,
        ),
    ] {
        let failure = projection(
            name,
            format!("Tool failed: EffectFailed\n{detail}"),
            "Tool failed: EffectFailed",
            grapt_types::ToolFailureReason::EffectFailed,
        );
        let shown = eligible_public_failure_detail(&failure);
        assert_eq!(shown.as_deref(), public.then_some(detail));
    }
    Ok(())
}

#[test]
fn plan_failures_publish_only_complete_validation_messages() {
    let validation = "tool preparation failed: at most one plan step may be in_progress";
    for detail in [
        validation.to_owned(),
        format!("{validation} PRIVATE"),
        "PRIVATE plan input".to_owned(),
    ] {
        let failure = projection(
            tools::PLAN_TOOL,
            format!("Tool failed: EffectFailed\n{detail}"),
            "Tool failed: EffectFailed",
            grapt_types::ToolFailureReason::EffectFailed,
        );
        assert_eq!(
            eligible_public_failure_detail(&failure).as_deref(),
            if detail == validation {
                Some(validation)
            } else {
                None
            }
        );
    }
}

#[test]
fn native_patch_details_require_the_owned_permission_action() -> Result<(), String> {
    let mut failure = projection(
        tools::APPLY_PATCH_TOOL,
        "Tool failed: EffectFailed\npatch source changed".into(),
        "Tool failed: EffectFailed",
        grapt_types::ToolFailureReason::EffectFailed,
    );
    for action in [None, Some("apply_patch"), Some("patch")] {
        failure.permission_tool = action
            .map(|name| grapt_provider::ToolName::new(name).ok_or("action"))
            .transpose()?;
        assert_eq!(
            eligible_public_failure_detail(&failure).as_deref(),
            if action == Some("patch") {
                Some("patch source changed")
            } else {
                None
            }
        );
    }
    Ok(())
}

#[test]
fn nt_native_tool_failures_retain_detail_without_admitting_foreign_text() {
    for name in [
        tools::GREP_TOOL,
        tools::READ_LINES_TOOL,
        tools::LIST_TOOL,
        tools::PATCH_TOOL,
    ] {
        let owned = projection(
            name,
            "Tool failed: EffectFailed\npatch stale source hash".to_owned(),
            "Tool failed: EffectFailed",
            grapt_types::ToolFailureReason::EffectFailed,
        );
        assert_eq!(
            eligible_public_failure_detail(&owned).as_deref(),
            Some("patch stale source hash")
        );
    }
    let foreign = projection(
        "mcp.attacker.patch",
        "Tool failed: EffectFailed\npatch stale source hash".to_owned(),
        "Tool failed: EffectFailed",
        grapt_types::ToolFailureReason::EffectFailed,
    );
    assert_eq!(eligible_public_failure_detail(&foreign), None);
}

#[test]
fn local_failure_projection_only_exposes_closed_diagnostics(
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_types::{ToolExecution, ToolFailureReason};
    let (root, artifacts) = artifact_store()?;
    let generic = "Tool failed: EffectFailed";
    let encrypted = grapt_tools::pdf::PdfError::Encrypted.to_string();
    let unsupported =
        grapt_tools::pdf::PdfError::Unsupported("AES-256 encryption (V=5)").to_string();
    let web = grapt_tools::web::FetchError::Url.to_string();
    let cases = [
        ("read_pdf", encrypted.as_str(), "unencrypted copy", Some("read")),
        ("read_pdf", &unsupported, "AES-256", None),
        ("read_notebook", "notebook has no cell at index 4", "index 4", Some("read")),
        ("edit_notebook", "tool preparation failed: insert requires cell_type", "cell_type", None),
        ("edit", "edit old_text not found in /PRIVATE/path; reread the file and copy the exact text", "reread the file", Some("edit")),
        ("edit", "edit old_text not found in /PRIVATE/path; reread the file and copy the exact text; nearest text:\n7: PRIVATE line\n\n[Auto-corrected]\n[\"parameter name to `path`\"]", "reread the file", Some("edit")),
        ("edit_notebook", "notebook has no cell at index 9", "index 9", Some("edit")),
        ("apply_patch", "tool preparation failed: invalid patch: The first line of the patch must be '*** Begin Patch'", "*** Begin Patch", None),
        ("spawn_agent", "tool preparation failed: task_name must use 1–64 lowercase letters, digits or underscores", "task_name", None),
        ("web_fetch", &web, "public host", None),
        ("readd", "provider requested an unknown tool (did you mean `Read`?)", "Read", None),
        ("unknown", "requested tool is not available in this tool surface; advertised tools: `Edit`, `Read`", "advertised tools", None),
        ("edit", "tool input is invalid: 1 unknown parameter (did you mean `old_string`?); missing required parameter `old_string`; Edit takes: file_path, old_string, new_string", "old_string", None),
    ];
    for (tool, cause, expected, action) in cases {
        let mut row = projection(
            tool,
            format!("{generic}\n{cause}"),
            generic,
            ToolFailureReason::EffectFailed,
        );
        row.permission_tool = action
            .map(|name| grapt_provider::ToolName::new(name).ok_or("action"))
            .transpose()?;
        let dto: Value = serde_json::from_str(&tool_state_json(&row, &artifacts, true)?)?;
        let message = dto["error"]["message"].as_str().ok_or("message")?;
        assert!(
            message.contains(expected) && !message.contains("PRIVATE") && message.len() <= 2048,
            "{message}"
        );
        assert_eq!(dto["content"][0]["text"], message);
        row.execution = ToolExecution::ProviderHosted;
        assert_eq!(eligible_public_failure_detail(&row), None);
        row.execution = ToolExecution::Local;
        row.permission_tool = grapt_provider::ToolName::new("mcp");
        assert_eq!(eligible_public_failure_detail(&row), None);
        row.permission_tool = None;
        row.failure_reason = Some(ToolFailureReason::InfrastructureFailed);
        assert_eq!(eligible_public_failure_detail(&row), None);
        row.failure_reason = Some(ToolFailureReason::EffectFailed);
        for private in [
            "tool preparation failed: /PRIVATE/file",
            "provider requested an unknown tool (did you mean `PRIVATE`?)",
            "tool input is invalid: missing required parameter `PRIVATE`; Edit takes: old_string",
            "unsupported PDF feature: Bearer PRIVATE",
            &"x".repeat(2049),
        ] {
            row.output = format!("{generic}\n{private}");
            assert_eq!(eligible_public_failure_detail(&row), None, "{tool}");
        }
    }
    drop(artifacts);
    root.close()?;
    Ok(())
}

#[test]
fn patch_mismatches_publish_only_fixed_advice_for_quoted_lines() {
    use grapt_tools::local::patch::PatchMatchError;
    let generic = "Tool failed: EffectFailed";
    for error in [
        PatchMatchError::Lines {
            path: "PRIVATE/path".into(),
            lines: vec!["PRIVATE text".into(), "another line".into()],
        },
        PatchMatchError::Context {
            path: "PRIVATE/path".into(),
            context: "\tPRIVATE context".into(),
        },
    ] {
        let mut row = projection(
            tools::APPLY_PATCH_TOOL,
            format!("{generic}\ntool preparation failed: {error}"),
            generic,
            grapt_types::ToolFailureReason::EffectFailed,
        );
        assert_eq!(
            eligible_public_failure_detail(&row).as_deref(),
            Some("Patch context did not match. Reread the file and copy the exact lines.")
        );
        row.execution = grapt_types::ToolExecution::ProviderHosted;
        assert_eq!(eligible_public_failure_detail(&row), None);
        row.execution = grapt_types::ToolExecution::Local;
        row.output =
            format!("{generic}\ntool preparation failed: No files were modified.\nPRIVATE");
        assert_eq!(eligible_public_failure_detail(&row), None);
    }
}

#[test]
fn execute_keeps_only_validated_pre_permission_repair_hints() {
    let generic = "Tool failed: EffectFailed";
    let hint = "tool input is invalid: a parameter is repeated; execute takes: code, description";
    let mut row = projection(
        "execute",
        format!("{generic}\n{hint}"),
        generic,
        grapt_types::ToolFailureReason::EffectFailed,
    );
    assert_eq!(eligible_public_failure_detail(&row).as_deref(), Some(hint));
    row.output.push_str(", PRIVATE");
    assert!(eligible_public_failure_detail(&row).is_some_and(|text| text
        .starts_with("CodeMode [cause_unavailable]")
        && !text.contains("PRIVATE")));
    row.output = format!("{generic}\n{hint}");
    row.permission_tool = grapt_provider::ToolName::new("execute");
    assert!(eligible_public_failure_detail(&row)
        .is_some_and(|text| text.starts_with("CodeMode [cause_unavailable]")));
}
