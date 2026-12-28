// Copyright 2025 OpenAI.
// SPDX-License-Identifier: Apache-2.0
//! Pure tool-history replay, call-syntax, failure-classification and display
//! policies shared across continuation assembly and product projections.

use std::borrow::Cow;

use grapt_provider::{CodexInputItem, CodexToolText, CodexToolTextTooLarge, ToolName};
use grapt_types::{ToolCallId, ToolExecution};

use super::shell_preview::sandbox_receipt;

pub const VIEW_IMAGE_TOOL: &str = "view_image";
pub const EXECUTE_TOOL: &str = "execute";
pub const READ_TOOL: &str = "read";
pub const EDIT_TOOL: &str = "edit";
pub const WRITE_TOOL: &str = "write";
pub const SHELL_TOOL: &str = "shell";
pub const EXEC_COMMAND_TOOL: &str = "exec_command";
pub const WRITE_STDIN_TOOL: &str = "write_stdin";
pub const SANDBOX_ACCESS_TOOL: &str = "request_sandbox_access";

pub const SANDBOX_WRITE_ACTION: &str = "sandbox.write";
pub const SANDBOX_MSYS_ACTION: &str = "sandbox.msys_unconfined";

pub const NATIVE_FAILURE_MAX_BYTES: usize = 2048;

pub const SKILL_MISSING_PREFIX: &str =
    "Skill not found in the installed catalog. Nearest available skills: ";
pub const SKILL_MISSING_NEXT: &str = ". Use {} to list skills or query to search; use an exact installed id to load. A repository helper script is not automatically a skill; run its documented command instead.";
pub const SKILL_SUGGESTIONS: usize = 3;
pub const SKILL_ID_CHARS: usize = 96;

/// Notes the harness adds after a tool's own output: its heading after text and its key in a JSON object.
#[derive(Debug)]
pub struct ResultNotes {
    pub key: &'static str,
    /// Followed by a JSON array of strings, which ends the output.
    pub heading: &'static str,
}

/// What was corrected in the model's call before it ran.
pub const CORRECTIONS: ResultNotes = ResultNotes {
    key: "autoCorrected",
    heading: "\n\n[Auto-corrected]\n",
};

/// What lifecycle hooks said about the call. These follow any corrections.
pub const HOOKS: ResultNotes = ResultNotes {
    key: "hookAnnotations",
    heading: "\n\n[Lifecycle hook annotations]\n",
};

impl ResultNotes {
    /// `text` without these notes at its end. A heading not followed by a JSON
    /// array of strings to the end is the tool's own output, and stays.
    pub fn strip<'a>(&self, text: &'a str) -> &'a str {
        match text.rsplit_once(self.heading) {
            Some((before, after)) if serde_json::from_str::<Vec<String>>(after.trim()).is_ok() => {
                before
            }
            _ => text,
        }
    }
}

/// `text` without its closing notes.
pub(crate) fn without_notes(text: &str) -> &str {
    CORRECTIONS.strip(HOOKS.strip(text))
}

/// Older auto-approved MCP calls can share `view_image` without a permission
/// question. Recognize our captured representation before decoding it; this
/// marker does not grant authority or make a failure detail public.
pub fn has_image_receipt(output: &str) -> bool {
    output.starts_with("{\"kind\":\"secode-image-")
}

/// Whether a completed local tool output should be interpreted as Grapt's
/// native `secode-image-v1` receipt.
///
/// - `view_image` expects an image receipt whenever local provenance holds (or,
///   for legacy auto-approved v1 calls without explicit identity, when the
///   receipt marker is present).
/// - Multimodal `read` only interprets outputs starting with the unforgeable
///   `secode-image-` receipt prefix when local provenance is proven (`read`
///   permission or explicit v2 local identity). Plain text `read` outputs
///   always begin with line numbers or a `[sha256 for patch: ...]` footer and
///   can never forge this prefix.
pub fn is_native_image_receipt(
    tool: &str,
    execution: ToolExecution,
    permission_tool: Option<&str>,
    has_local_image_provenance: bool,
    has_receipt_prefix: bool,
) -> bool {
    if execution != ToolExecution::Local {
        return false;
    }
    match tool {
        VIEW_IMAGE_TOOL => match permission_tool {
            Some("read") => true,
            Some(_) => false,
            None => has_local_image_provenance || has_receipt_prefix,
        },
        READ_TOOL => {
            has_receipt_prefix
                && match permission_tool {
                    Some("read") => true,
                    Some(_) => false,
                    None => has_local_image_provenance,
                }
        }
        _ => false,
    }
}

/// Whether `tool` with `execution` and `permission` belongs to local CodeMode.
pub fn codemode_owns(tool: &str, execution: ToolExecution, permission: Option<&str>) -> bool {
    tool == EXECUTE_TOOL
        && execution == ToolExecution::Local
        && permission.is_none_or(|tool| tool == EXECUTE_TOOL)
}

pub fn valid_skill_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= SKILL_ID_CHARS
        && id
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ':' | '.' | '/'))
}

pub fn public_missing_skill_detail(detail: &str) -> Option<&str> {
    let ids = detail
        .strip_prefix(SKILL_MISSING_PREFIX)?
        .strip_suffix(SKILL_MISSING_NEXT)?;
    (ids == "(none)"
        || (ids.split(", ").count() <= SKILL_SUGGESTIONS && ids.split(", ").all(valid_skill_id)))
    .then_some(detail)
}

fn native_failure_builtin(tool: &str) -> bool {
    matches!(
        tool,
        SHELL_TOOL | READ_TOOL | EXEC_COMMAND_TOOL | WRITE_STDIN_TOOL | SANDBOX_ACCESS_TOOL
    )
}

const HELPER_SESSION: &str = "\nchild session: ";
const HELPER_OPERATION: &str = "\noperation: ";

/// How the product reports a helper that did not finish: why, and where its
/// work is. `reason` is masked by the caller, as is whatever it appends.
pub fn helper_failure(
    reason: &str,
    session: &grapt_types::SessionId,
    operation: &grapt_types::SubagentOperationId,
) -> String {
    format!("{reason}{HELPER_SESSION}{session}{HELPER_OPERATION}{operation}")
}

/// `detail` when [`helper_failure`] composed it, which only a masked report is.
pub fn helper_failure_public_detail(detail: &str) -> Option<&str> {
    let (_reason, place) = detail.split_once(HELPER_SESSION)?;
    let (session, rest) = place.split_once(HELPER_OPERATION)?;
    session.parse::<grapt_types::SessionId>().ok()?;
    let operation = rest.lines().next()?;
    let named = !operation.is_empty() && !operation.contains(char::is_whitespace);
    named.then_some(detail)
}

/// `text` within `bytes`: whole, or its beginning and its end around a note
/// that the middle was left out. A report says why first and concludes last.
pub fn both_ends(text: &str, bytes: usize) -> std::borrow::Cow<'_, str> {
    const NOTE: &str = "\n[... truncated ...]\n";
    if text.len() <= bytes {
        return text.into();
    }
    let kept = bytes.saturating_sub(NOTE.len()) / 2;
    let head = &text[..text.floor_char_boundary(kept)];
    let tail = &text[text.ceil_char_boundary(text.len() - kept)..];
    format!("{head}{NOTE}{tail}").into()
}

pub fn native_failure_public_detail<'a>(
    tool: &str,
    action: Option<&str>,
    local: bool,
    detail: &'a str,
) -> Option<&'a str> {
    if !native_failure_builtin(tool)
        || !local
        || detail.len() > NATIVE_FAILURE_MAX_BYTES
        || detail.chars().any(|c| c.is_control() && c != '\n')
    {
        return None;
    }
    let owned = match (tool, action) {
        (READ_TOOL, Some("read" | "list"))
        | (
            SHELL_TOOL | EXEC_COMMAND_TOOL | WRITE_STDIN_TOOL | SANDBOX_ACCESS_TOOL,
            Some("shell"),
        )
        | (WRITE_STDIN_TOOL, Some("shell.poll"))
        | (SHELL_TOOL | EXEC_COMMAND_TOOL, Some(SANDBOX_MSYS_ACTION)) => true,
        (SANDBOX_ACCESS_TOOL, Some(SANDBOX_WRITE_ACTION)) => true,
        // Auto-allow does not create a permission-question fact. Dispatch owns
        // these reserved builtin names before considering plugin/MCP routes.
        (_, None) => true,
        _ => false,
    };
    if !owned {
        return None;
    }
    if matches!(
        tool,
        SHELL_TOOL | EXEC_COMMAND_TOOL | WRITE_STDIN_TOOL | SANDBOX_ACCESS_TOOL
    ) && sandbox_receipt(detail).is_some()
    {
        return Some(detail);
    }
    if matches!(
        detail,
        "approval unavailable (headless): no matching approver is attached; no effect ran"
            | "approval connection lost: no matching approver remains; no effect ran"
    ) {
        return Some(detail);
    }
    let header = detail.lines().next()?;
    let class = header
        .strip_prefix(tool)?
        .strip_prefix(" failed (")?
        .strip_suffix(')')?;
    if !matches!(
        class,
        "preparation" | "timeout" | "exit" | "spawn" | "read" | "execution"
    ) {
        return None;
    }
    (detail.contains("\nCause: ")
        && detail.contains("\nStderr tail: ")
        && detail.contains("\nNext: "))
    .then_some(detail)
}

/// Display-only Windows device path simplification. Canonical paths and
/// persisted tool results stay intact.
pub fn display_failure_text(text: &str) -> Cow<'_, str> {
    if !text.contains(r"\\?\") {
        return Cow::Borrowed(text);
    }
    Cow::Owned(text.replace(r"\\?\UNC\", r"\\").replace(r"\\?\", ""))
}

/// Recover provider-neutral text syntax from the builtin's committed JSON input.
/// Arbitrary plugin/MCP argument shapes cannot impersonate a text call.
pub fn context_call(
    call: ToolCallId,
    tool: ToolName,
    arguments: CodexToolText,
    permission_tool: Option<&str>,
) -> Result<CodexInputItem, CodexToolTextTooLarge> {
    if tool.as_str() == "apply_patch" && permission_tool.is_none_or(|action| action == "patch") {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(arguments.as_str()) {
            if let Some(text) = value
                .as_object()
                .filter(|fields| fields.len() == 1)
                .and_then(|fields| fields.get("input"))
                .and_then(serde_json::Value::as_str)
            {
                return Ok(CodexInputItem::TextToolCall {
                    call,
                    tool,
                    input: CodexToolText::try_new(text.to_owned())?,
                });
            }
        }
    }
    Ok(CodexInputItem::ToolCall {
        call,
        tool,
        arguments,
    })
}

/// Whether a recorded ask belongs to the tool call it names: its own name, or
/// an action `tools::prepare_effect` asks its calls under, read back by
/// `tool_history::tool_name` (`fs.modify` reads as `edit`; a missing path asks
/// as a `list` of its parent; plan mode asks its read-only Git `shell` as
/// `read`). A missing pair refuses every replay of the call.
pub fn tool_matches_permission(tool: &ToolName, action: &ToolName) -> bool {
    tool == action
        || matches!(
            (tool.as_str(), action.as_str()),
            ("read_history", "history")
                | ("view_image" | "read_pdf" | "read_notebook", "read")
                | ("read" | "read_lines" | "glob" | "grep", "list")
                | ("apply_patch", "patch")
                | ("edit_notebook", "edit")
                | ("web_fetch", "webfetch")
                | ("memory", "memory.read" | "memory.write")
                | ("exec_command", "shell")
                | ("shell", "read")
                | ("request_sandbox_access", "sandbox.write")
                | (
                    "exec_command" | "shell" | "request_sandbox_access",
                    SANDBOX_MSYS_ACTION
                )
                | ("write_stdin", "shell" | "shell.poll")
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_paths_are_simplified_only_in_the_display_copy() {
        let original = r"outside \\?\C:\work; remote \\?\UNC\server\share\file";
        assert_eq!(
            display_failure_text(original),
            r"outside C:\work; remote \\server\share\file"
        );
        assert!(original.contains(r"\\?\"));
        assert!(matches!(
            display_failure_text(r"C:\work /mnt/work"),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn registry_recovers_text_calls_without_reclassifying_other_tools() -> Result<(), String> {
        let call = ToolCallId::new("call_text").ok_or("call")?;
        let input = CodexToolText::try_new(serde_json::json!({"input":"patch\nλ"}).to_string())
            .map_err(|e| e.to_string())?;
        for (name, permission_tool, text) in [
            ("apply_patch", Some("patch"), true),
            ("apply_patch", Some("apply_patch"), false),
            ("apply_patch", None, true),
            ("mcp_echo", Some("mcp_echo"), false),
            ("mcp_echo", None, false),
            ("apply_patch", Some("read"), false),
        ] {
            let result = context_call(
                call.clone(),
                ToolName::new(name).ok_or("tool")?,
                input.clone(),
                permission_tool,
            )
            .map_err(|error| error.to_string())?;
            assert_eq!(matches!(result, CodexInputItem::TextToolCall { .. }), text);
        }
        Ok(())
    }

    #[test]
    fn every_native_ask_replays_and_foreign_pairs_conflict() -> Result<(), String> {
        for (tool, action, expected) in [
            ("web_fetch", "webfetch", true),
            ("memory", "memory.read", true),
            ("memory", "memory.write", true),
            ("edit_notebook", "edit", true),
            ("grep", "list", true),
            ("read", "list", true),
            ("request_sandbox_access", SANDBOX_MSYS_ACTION, true),
            ("apply_patch", "patch", true),
            ("read_history", "history", true),
            ("write_stdin", "shell.poll", true),
            ("exec_command", "shell", true),
            ("shell", "read", true),
            ("exec_command", "read", false),
            ("web_fetch", "read", false),
            ("mcp.web_fetch", "webfetch", false),
            ("memory", "edit", false),
            ("list", "read", false),
            ("exec_command", "shell.poll", false),
            ("mcp.apply_patch", "patch", false),
            ("plugin.apply_patch", "patch", false),
            ("apply_patch", "read", false),
            ("write_stdin", "read", false),
            ("mcp_stdio", "shell.poll", false),
            ("read_history", "read", false),
            ("mcp.read_history", "history", false),
        ] {
            let name = ToolName::new(tool).ok_or("tool")?;
            let action = ToolName::new(action).ok_or("action")?;
            assert_eq!(
                tool_matches_permission(&name, &action),
                expected,
                "{tool} {action:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn native_image_receipt_distinguishes_view_image_multimodal_read_and_spoofs() {
        assert!(is_native_image_receipt(
            VIEW_IMAGE_TOOL,
            ToolExecution::Local,
            Some("read"),
            false,
            false
        ));
        assert!(is_native_image_receipt(
            VIEW_IMAGE_TOOL,
            ToolExecution::Local,
            None,
            true,
            false
        ));
        assert!(!is_native_image_receipt(
            VIEW_IMAGE_TOOL,
            ToolExecution::ProviderHosted,
            Some("read"),
            true,
            true
        ));
        assert!(is_native_image_receipt(
            READ_TOOL,
            ToolExecution::Local,
            Some("read"),
            false,
            true
        ));
        assert!(is_native_image_receipt(
            READ_TOOL,
            ToolExecution::Local,
            None,
            true,
            true
        ));
        assert!(!is_native_image_receipt(
            READ_TOOL,
            ToolExecution::Local,
            Some("read"),
            true,
            false
        ));
        assert!(!is_native_image_receipt(
            READ_TOOL,
            ToolExecution::Local,
            None,
            false,
            true
        ));
        assert!(!is_native_image_receipt(
            READ_TOOL,
            ToolExecution::ProviderHosted,
            Some("read"),
            true,
            true
        ));
        assert!(!is_native_image_receipt(
            SHELL_TOOL,
            ToolExecution::Local,
            Some("read"),
            true,
            true
        ));
    }

    #[test]
    fn a_cut_keeps_both_ends_inside_its_bound() {
        for text in ["a".repeat(100), "é".repeat(50), "\u{1F600}".repeat(25)] {
            assert_eq!(both_ends(&text, 100), text);
            for bytes in 30..100 {
                let cut = both_ends(&text, bytes);
                assert!(cut.len() <= bytes, "{} exceeds {bytes}", cut.len());
                let ends = cut.split_once("\n[... truncated ...]\n");
                assert!(ends.is_some_and(|(head, tail)| {
                    !head.is_empty() && text.starts_with(head) && text.ends_with(tail)
                }));
            }
        }
    }
}
