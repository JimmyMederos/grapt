// Copyright 2025 OpenAI. Licensed under Apache-2.0.
// . Modified for durable history paging.
//! Stable model-only preview budget helpers and test entrypoints backed by
//! [`super::output_bounding`]; stored output and history stay exact.

#[cfg(any(test, feature = "testkit"))]
use grapt_provider::CodexToolText;
use grapt_store::session_event_queries::boundary::PreviewBudget;
#[cfg(any(test, feature = "testkit"))]
use grapt_types::ToolCallId;

use super::output_bounding;

pub const MAX_BYTES: usize = output_bounding::SHELL_CAP_BYTES;

#[cfg(any(test, feature = "testkit"))]
pub type ShellPreviewError = output_bounding::OutputBoundingError;

pub fn is_previewed_tool(tool: &str, builtin_tools: &[&str]) -> bool {
    output_bounding::is_previewed_tool(tool, builtin_tools)
}

pub fn unpreviewed_builtin_tools(builtin_tools: &'static [&'static str]) -> Vec<&'static str> {
    if builtin_tools.is_empty() {
        return Vec::new();
    }
    let mut unpreviewed = Vec::with_capacity(builtin_tools.len());
    for &tool in builtin_tools {
        if !is_previewed_tool(tool, builtin_tools) {
            unpreviewed.push(tool);
        }
    }
    unpreviewed
}

pub fn preview_budget<'a>(unpreviewed: &'a [&'static str]) -> PreviewBudget<'a> {
    PreviewBudget {
        cap: MAX_BYTES,
        unpreviewed_tools: unpreviewed,
    }
}

/// Parse a structured sandbox enforcement receipt from a captured shell output
/// or failure payload (delegates to [`output_bounding::sandbox_receipt`]).
pub(super) fn sandbox_receipt(raw: &str) -> Option<serde_json::Value> {
    output_bounding::sandbox_receipt(raw)
}

#[cfg(any(test, feature = "testkit"))]
pub fn project(
    tool: &str,
    call: &ToolCallId,
    output: &CodexToolText,
    builtin_tools: &[&str],
) -> Result<CodexToolText, ShellPreviewError> {
    output_bounding::project(tool, call, None, output, builtin_tools, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_BUILTINS: &[&str] = &["read", "shell", "exec_command", "write_stdin", "read_lines"];

    #[test]
    fn preview_preserves_utf8_ends_and_names_exact_history_recovery() -> Result<(), String> {
        let text = format!("HEAD{}TAIL\nExit code: 7", "界😀e\u{0301}".repeat(8000));
        let output = CodexToolText::try_new(text.clone()).map_err(|e| e.to_string())?;
        let call = ToolCallId::new("preview-call").ok_or("call")?;
        let projected = project("shell", &call, &output, TEST_BUILTINS)?;
        assert!(projected.as_str().len() <= MAX_BYTES);
        assert!(projected.as_str().starts_with("HEAD"));
        assert!(projected.as_str().ends_with("TAIL\nExit code: 7"));
        assert!(projected
            .as_str()
            .contains("history({\"call\":\"preview-call\",\"offset\":"));
        assert_eq!(output.as_str(), text);
        assert_eq!(project("read", &call, &output, TEST_BUILTINS)?, output);
        let bounded_lines = project("read_lines", &call, &output, TEST_BUILTINS)?;
        assert!(bounded_lines.as_str().len() <= output_bounding::DOCUMENT_CAP_BYTES);
        assert_eq!(
            project("shell", &call, &projected, TEST_BUILTINS)?,
            projected
        );
        Ok(())
    }

    #[test]
    fn off_mode_shell_receipts_preserve_plain_model_output() -> Result<(), String> {
        let text = "hello\n\nCommand exited with code 0.";
        let stored =
            serde_json::json!({"output":text,"enforcement":{"kind":"harness_only"},"ran":true})
                .to_string();
        let output = CodexToolText::try_new(stored.clone()).map_err(|e| e.to_string())?;
        let call = ToolCallId::new("off-shell").ok_or("call")?;
        assert_eq!(
            project("shell", &call, &output, TEST_BUILTINS)?.as_str(),
            text
        );
        assert_eq!(output.as_str(), stored);
        Ok(())
    }

    #[test]
    fn long_and_escaped_valid_call_ids_never_refuse_a_bounded_preview() -> Result<(), String> {
        let output = CodexToolText::try_new(format!("HEAD{}TAIL", "x".repeat(40000)))
            .map_err(|e| e.to_string())?;
        for id in [
            "c".repeat(2048),
            "\"\\OFFSET".repeat(2048),
            "c".repeat(65536),
        ] {
            let call = ToolCallId::new(&id).ok_or("long call id")?;
            let preview = project("shell", &call, &output, TEST_BUILTINS)?;
            assert!(preview.as_str().len() <= MAX_BYTES);
            assert!(preview.as_str().starts_with("HEAD"));
            assert!(preview.as_str().ends_with("TAIL"));
            if id.len() == 2048 {
                assert!(preview.as_str().contains(&id));
            } else {
                assert!(preview.as_str().contains("history({}) to list"));
            }
            assert_eq!(project("shell", &call, &preview, TEST_BUILTINS)?, preview);
        }
        Ok(())
    }
}
