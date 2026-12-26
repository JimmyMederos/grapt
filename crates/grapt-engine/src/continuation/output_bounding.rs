// Copyright 2025 OpenAI. Licensed under Apache-2.0.
// Modified by Grapt for unified pre-transmission result bounding and test receipts.
//! Deterministic pre-transmission bounding and structured test receipts for
//! model-facing tool outputs. Stored artifacts and UI/history reads stay exact.

use grapt_provider::{CodexToolText, MAX_CODEX_TOOL_TEXT_BYTES};
use grapt_types::{ArtifactId, ToolCallId};

mod test_receipts;
use test_receipts::{
    detect_clean_pass, is_failing_test_output, prioritize_test_failures, TestPassReceipt,
};

/// Base inline cap for shell, terminal, search/web, and external MCP/plugin tools.
pub const SHELL_CAP_BYTES: usize = 32 * 1024;
/// Inline cap for search, web fetch, LSP, and CodeMode execution outputs.
pub const SEARCH_CAP_BYTES: usize = 32 * 1024;
/// Inline cap for structured document/line-range readers (`read_lines`, `read_pdf`, `read_notebook`).
pub const DOCUMENT_CAP_BYTES: usize = 64 * 1024;
/// Hard backstop guaranteeing every projected tool output fits `CodexToolText`.
pub const HARD_CAP_BYTES: usize = MAX_CODEX_TOOL_TEXT_BYTES;

const INLINE_ID_BYTES: usize = SHELL_CAP_BYTES / 4;
const TEST_RECEIPT_MIN_BYTES: usize = 2 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum OutputBoundingError {
    #[error("{0}")]
    TextTooLarge(#[from] grapt_provider::CodexToolTextTooLarge),
}

#[cfg(test)]
impl From<OutputBoundingError> for String {
    fn from(error: OutputBoundingError) -> Self {
        error.to_string()
    }
}

pub fn is_shell_tool(tool: &str) -> bool {
    matches!(
        tool,
        "shell" | "exec_command" | "write_stdin" | "request_sandbox_access"
    )
}

/// Per-class pre-transmission byte cap for model-facing tool results.
///
/// `read` keeps its own 50 KiB window untouched unless an output somehow
/// exceeds `MAX_CODEX_TOOL_TEXT_BYTES`.
pub fn cap_for_tool(tool: &str, builtin_tools: &[&str]) -> usize {
    match tool {
        "shell" | "exec_command" | "write_stdin" | "request_sandbox_access" => SHELL_CAP_BYTES,
        "grep" | "glob" | "list" | "web_fetch" | "execute" | "lsp" => SEARCH_CAP_BYTES,
        "read_lines" | "read_pdf" | "read_notebook" => DOCUMENT_CAP_BYTES,
        other if !builtin_tools.contains(&other) => SHELL_CAP_BYTES,
        _ => HARD_CAP_BYTES,
    }
}

/// Whether `tool` is bounded within the base `SHELL_CAP_BYTES` preview budget
/// used by the SQL pre-projection declared-bytes guard.
pub fn is_previewed_tool(tool: &str, builtin_tools: &[&str]) -> bool {
    cap_for_tool(tool, builtin_tools) <= SHELL_CAP_BYTES
}

/// Parse a structured sandbox enforcement receipt from a captured shell output
/// or failure payload (mirrors `grapt_sandbox::receipt::receipt` without
/// pulling platform sandbox dependencies into `grapt-engine`).
pub(super) fn sandbox_receipt(raw: &str) -> Option<serde_json::Value> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    let enforcement = value.get("enforcement")?;
    match enforcement.get("kind")?.as_str()? {
        "harness_only" => {}
        "platform_sandbox" | "degraded"
            if matches!(
                enforcement.get("backend")?.as_str()?,
                "mxc" | "bwrap" | "seatbelt"
            ) => {}
        _ => return None,
    }
    value.get("ran")?;
    Some(value)
}

#[cfg(any(test, feature = "testkit"))]
pub fn project(
    tool: &str,
    call: &ToolCallId,
    artifact: Option<&ArtifactId>,
    output: &CodexToolText,
    builtin_tools: &[&str],
    is_error: bool,
) -> Result<CodexToolText, OutputBoundingError> {
    project_str(
        tool,
        call,
        artifact,
        output.as_str(),
        builtin_tools,
        is_error,
    )
}

/// Bound any raw output to the hard provider ceiling (`MAX_CODEX_TOOL_TEXT_BYTES`).
pub fn bound_hard_cap(
    call: &ToolCallId,
    artifact: Option<&ArtifactId>,
    raw: &str,
) -> Result<CodexToolText, OutputBoundingError> {
    if raw.len() <= HARD_CAP_BYTES {
        return CodexToolText::try_new(raw.to_owned()).map_err(OutputBoundingError::from);
    }
    let bounded = head_tail_bound(raw, HARD_CAP_BYTES, "Tool", call, artifact, false);
    CodexToolText::try_new(bounded).map_err(OutputBoundingError::from)
}

/// Project one tool output for model context on first transmission.
///
/// Pure and deterministic for a fixed durable terminal row, preserving prompt-
/// cache prefixes across every step in the same epoch.
pub fn project_str(
    tool: &str,
    call: &ToolCallId,
    artifact: Option<&ArtifactId>,
    raw: &str,
    builtin_tools: &[&str],
    is_error: bool,
) -> Result<CodexToolText, OutputBoundingError> {
    let cap = cap_for_tool(tool, builtin_tools).min(HARD_CAP_BYTES);

    // Terminal JSON envelopes (`exec_command` / `write_stdin` / `request_sandbox_access`):
    // bound the inner `output` field so valid JSON structure and cursor metadata survive.
    if matches!(
        tool,
        "exec_command" | "write_stdin" | "request_sandbox_access"
    ) {
        if let Some(projected) = project_terminal_envelope(tool, call, artifact, raw, cap, is_error)
        {
            return CodexToolText::try_new(projected).map_err(OutputBoundingError::from);
        }
    }

    // Off-mode `shell` receipts retain the plain model contract while the
    // immutable artifact keeps HarnessOnly metadata for history and UI.
    let receipt = (tool == "shell").then(|| sandbox_receipt(raw)).flatten();
    let plain = receipt.as_ref().and_then(|receipt| {
        let ended = receipt["status"] != "running";
        (ended && receipt["enforcement"]["kind"] == "harness_only" && receipt["ran"] == true)
            .then(|| receipt.get("output").and_then(serde_json::Value::as_str))
            .flatten()
    });
    let text = plain.unwrap_or(raw);
    let offset_zero = plain.is_some();

    if tool == "shell" {
        if let Some(projected) = project_shell_text(text, cap, call, artifact, is_error) {
            return CodexToolText::try_new(projected).map_err(OutputBoundingError::from);
        }
    }

    if text.len() <= cap {
        return CodexToolText::try_new(text.to_owned()).map_err(OutputBoundingError::from);
    }

    let label = if is_shell_tool(tool) { "Shell" } else { "Tool" };
    let bounded = head_tail_bound(text, cap, label, call, artifact, offset_zero);
    CodexToolText::try_new(bounded).map_err(OutputBoundingError::from)
}

fn project_terminal_envelope(
    tool: &str,
    call: &ToolCallId,
    artifact: Option<&ArtifactId>,
    raw: &str,
    cap: usize,
    is_error: bool,
) -> Option<String> {
    let mut value: serde_json::Value = serde_json::from_str(raw).ok()?;
    let object = value.as_object()?;
    let output_text = object.get("output")?.as_str()?.to_owned();
    let is_envelope = object.contains_key("output_cursor")
        || object.contains_key("status")
        || object.contains_key("session_id")
        || object.contains_key("ran");
    if !is_envelope {
        return None;
    }

    let exit_code = object.get("exit_code").and_then(serde_json::Value::as_i64);
    let clean_exited_zero = tool == "exec_command"
        && !is_error
        && object.get("status").and_then(serde_json::Value::as_str) == Some("exited")
        && object.get("done").and_then(serde_json::Value::as_bool) == Some(true)
        && object
            .get("has_more_output")
            .and_then(serde_json::Value::as_bool)
            == Some(false)
        && object
            .get("omitted_bytes")
            .and_then(serde_json::Value::as_u64)
            == Some(0)
        && object.get("cleanup").and_then(serde_json::Value::as_str) == Some("complete")
        && object
            .get("sandbox_notes")
            .is_none_or(|notes| notes.as_array().is_some_and(Vec::is_empty))
        && exit_code == Some(0);

    if clean_exited_zero && output_text.len() > TEST_RECEIPT_MIN_BYTES {
        if let Some(receipt) = detect_clean_pass(&output_text) {
            let formatted = format_pass_receipt(&receipt, call, artifact);
            if let Some(encoded) = encode_envelope_output(&mut value, &formatted, cap) {
                return Some(encoded);
            }
        }
    }

    if raw.len() <= cap {
        return Some(raw.to_owned());
    }

    let overhead = envelope_overhead(&mut value)?;
    if overhead.saturating_add(128) >= cap {
        return None;
    }

    let failing_tests =
        tool == "exec_command" && is_failing_test_output(&output_text, exit_code, is_error);

    let mut inner_cap = cap.saturating_sub(overhead);
    for _ in 0..8 {
        let candidate = if failing_tests {
            let guidance =
                history_guidance(call, artifact, Some(0), INLINE_ID_BYTES.min(inner_cap / 4));
            prioritize_test_failures(&output_text, inner_cap, &guidance).unwrap_or_else(|| {
                head_tail_bound(&output_text, inner_cap, "Shell", call, artifact, true)
            })
        } else {
            head_tail_bound(&output_text, inner_cap, "Shell", call, artifact, true)
        };
        if let Some(encoded) = encode_envelope_output(&mut value, &candidate, cap) {
            return Some(encoded);
        }
        let encoded_len = serde_json::to_string(&value).ok()?.len();
        let excess = encoded_len.saturating_sub(cap);
        if inner_cap <= 256 {
            break;
        }
        let next_cap = inner_cap.saturating_sub(excess.max(inner_cap / 4)).max(256);
        if next_cap == inner_cap {
            break;
        }
        inner_cap = next_cap;
    }
    None
}

fn envelope_overhead(value: &mut serde_json::Value) -> Option<usize> {
    value.as_object_mut()?.insert(
        "output".to_owned(),
        serde_json::Value::String(String::new()),
    );
    serde_json::to_string(value).ok().map(|s| s.len())
}

fn encode_envelope_output(
    value: &mut serde_json::Value,
    output: &str,
    cap: usize,
) -> Option<String> {
    value.as_object_mut()?.insert(
        "output".to_owned(),
        serde_json::Value::String(output.to_owned()),
    );
    let encoded = serde_json::to_string(value).ok()?;
    (encoded.len() <= cap).then_some(encoded)
}

fn project_shell_text(
    text: &str,
    cap: usize,
    call: &ToolCallId,
    artifact: Option<&ArtifactId>,
    is_error: bool,
) -> Option<String> {
    let (body, exit_code, has_shell_notice) = split_shell_status(text);
    if !is_error && !has_shell_notice && exit_code == Some(0) && body.len() > TEST_RECEIPT_MIN_BYTES
    {
        if let Some(receipt) = detect_clean_pass(body) {
            let formatted = format_pass_receipt(&receipt, call, artifact);
            if formatted.len() <= cap {
                return Some(formatted);
            }
        }
    }
    if text.len() > cap && is_failing_test_output(body, exit_code, is_error) {
        let guidance = history_guidance(call, artifact, Some(0), INLINE_ID_BYTES.min(cap / 4));
        if let Some(prioritized) = prioritize_test_failures(text, cap, &guidance) {
            if prioritized.len() <= cap {
                return Some(prioritized);
            }
        }
    }
    None
}

fn split_shell_status(text: &str) -> (&str, Option<i64>, bool) {
    let trimmed = text.trim_end_matches(['\n', '\r']);
    let has_notice = trimmed.contains("\n[stdout output bounded:")
        || trimmed.contains("\n[stderr output bounded:")
        || trimmed.contains("\n\n[shell:")
        || trimmed.contains("\n\n[sandbox:");
    if let Some((before, last)) = trimmed.rsplit_once('\n') {
        if let Some(code) = parse_exit_code_line(last.trim()) {
            let body = before.trim_end_matches(['\n', '\r']);
            return (body, Some(code), has_notice);
        }
    } else if let Some(code) = parse_exit_code_line(trimmed.trim()) {
        return ("", Some(code), has_notice);
    }
    (trimmed, None, has_notice)
}

fn parse_exit_code_line(line: &str) -> Option<i64> {
    if let Some(rest) = line.strip_prefix("Command exited with code ") {
        return rest.strip_suffix('.')?.parse().ok();
    }
    if let Some(rest) = line.strip_prefix("Exit code: ") {
        return rest.trim().parse().ok();
    }
    None
}

fn history_guidance(
    call: &ToolCallId,
    artifact: Option<&ArtifactId>,
    offset: Option<usize>,
    max_id_bytes: usize,
) -> String {
    let history_tool = crate::tool_lens::LensVocabulary::canonical();
    let history_name = history_tool.name_for("history");
    let call_json = (call.as_str().len() <= max_id_bytes)
        .then(|| serde_json::json!(call.as_str()).to_string())
        .filter(|encoded| encoded.len() <= max_id_bytes);
    let art_json = artifact.map(|id| serde_json::json!(id.as_str()).to_string());
    match (call_json, art_json, offset) {
        (Some(c), Some(a), Some(off)) => {
            format!("{history_name}({{\"call\":{c},\"artifact\":{a},\"offset\":{off}}})")
        }
        (Some(c), Some(a), None) => {
            format!("{history_name}({{\"call\":{c},\"artifact\":{a}}})")
        }
        (Some(c), None, Some(off)) => {
            format!("{history_name}({{\"call\":{c},\"offset\":{off}}})")
        }
        (Some(c), None, None) => format!("{history_name}({{\"call\":{c}}})"),
        (None, Some(a), Some(off)) => {
            format!("{history_name}({{\"artifact\":{a},\"offset\":{off}}})")
        }
        (None, Some(a), None) => format!("{history_name}({{\"artifact\":{a}}})"),
        (None, None, Some(off)) => format!(
            "{history_name}({{}}) to list this session's calls, then {history_name} with this call's id and byte offset {off}"
        ),
        (None, None, None) => format!("{history_name}({{}})"),
    }
}

fn head_tail_bound(
    text: &str,
    cap: usize,
    label: &str,
    call: &ToolCallId,
    artifact: Option<&ArtifactId>,
    offset_zero: bool,
) -> String {
    if text.len() <= cap {
        return text.to_owned();
    }
    let max_id_bytes = INLINE_ID_BYTES.min(cap / 4);
    let worst_offset = if offset_zero { 0 } else { text.len() };
    let worst_guidance = history_guidance(call, artifact, Some(worst_offset), max_id_bytes);
    let worst_marker = format!(
        "\n[{label} output shortened for model context: {} bytes omitted from {} captured bytes. Full captured output remains available. Recover with {worst_guidance}.]\n",
        text.len(),
        text.len()
    );
    if cap <= worst_marker.len() {
        let mut end = cap.min(text.len());
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        return text[..end].to_owned();
    }
    let budget = cap - worst_marker.len();
    let mut head = budget / 2;
    let mut tail = text.len() - (budget - head);
    while head > 0 && !text.is_char_boundary(head) {
        head -= 1;
    }
    while tail < text.len() && !text.is_char_boundary(tail) {
        tail += 1;
    }
    let offset = if offset_zero { 0 } else { head };
    let guidance = history_guidance(call, artifact, Some(offset), max_id_bytes);
    let marker = format!(
        "\n[{label} output shortened for model context: {} bytes omitted from {} captured bytes. Full captured output remains available. Recover with {guidance}.]\n",
        tail.saturating_sub(head),
        text.len()
    );
    format!("{}{marker}{}", &text[..head], &text[tail..])
}

fn format_pass_receipt(
    receipt: &TestPassReceipt,
    call: &ToolCallId,
    artifact: Option<&ArtifactId>,
) -> String {
    let guidance = history_guidance(call, artifact, None, INLINE_ID_BYTES);
    match artifact {
        Some(art) => format!(
            "{} passed (0 failed, {} skipped) · {} · artifact {} — use {} for full output",
            receipt.passed, receipt.skipped, receipt.runner, art, guidance
        ),
        None => format!(
            "{} passed (0 failed, {} skipped) · {} — use {} for full output",
            receipt.passed, receipt.skipped, receipt.runner, guidance
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUILTINS: &[&str] = &[
        "read",
        "shell",
        "exec_command",
        "write_stdin",
        "request_sandbox_access",
        "read_lines",
        "grep",
        "glob",
        "list",
        "web_fetch",
        "read_pdf",
        "read_notebook",
        "lsp",
        "edit",
        "write",
    ];

    fn call(id: &str) -> Result<ToolCallId, String> {
        ToolCallId::new(id).ok_or_else(|| "invalid call".to_owned())
    }

    fn art(id: &str) -> Result<ArtifactId, String> {
        ArtifactId::new(id).ok_or_else(|| "invalid artifact".to_owned())
    }

    #[test]
    fn clean_passing_test_runners_emit_structured_receipts_with_artifact() -> Result<(), String> {
        let c = call("call_test_pass")?;
        let a = art("art_pass_001")?;

        let mut cargo = String::from("   Compiling grapt-engine v0.1.0\n    Finished `test` profile\n     Running unittests src/lib.rs\n\nrunning 42 tests\n");
        for i in 0..40 {
            cargo.push_str(&format!(
                "test module::case_{i:03}_long_test_name_for_padding ... ok\n"
            ));
        }
        for i in 0..2 {
            cargo.push_str(&format!("test module::skip_{i} ... ignored\n"));
        }
        cargo.push_str("\ntest result: ok. 40 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out; finished in 0.42s\n\nCommand exited with code 0.");
        let out = project_str("shell", &c, Some(&a), &cargo, BUILTINS, false)?;
        assert_eq!(
            out.as_str(),
            "40 passed (0 failed, 2 skipped) · cargo test · artifact art_pass_001 — use history({\"call\":\"call_test_pass\",\"artifact\":\"art_pass_001\"}) for full output"
        );

        let mut nextest =
            String::from("    Finished `test` profile\n    Starting 50 tests across 2 binaries\n");
        for i in 0..50 {
            nextest.push_str(&format!(
                "        PASS [   0.005s] grapt-engine::lib suite::case_{i:03}_padding\n"
            ));
        }
        nextest.push_str("------------\n     Summary [   0.310s] 50 tests run: 50 passed, 1 skipped\n\nCommand exited with code 0.");
        let out = project_str("shell", &c, Some(&a), &nextest, BUILTINS, false)?;
        assert!(
            out.as_str().starts_with(
                "50 passed (0 failed, 1 skipped) · cargo nextest · artifact art_pass_001"
            ),
            "{}",
            out.as_str()
        );

        let mut pytest = String::from("============================= test session starts ==============================\nplatform linux -- Python 3.12\ncollected 35 items\n\n");
        for i in 0..35 {
            pytest.push_str(&format!(
                "tests/test_suite_padding.py::test_behavior_{i:03} PASSED [100%]\n"
            ));
        }
        pytest.push_str("\n============================== 35 passed, 3 skipped in 1.12s ==============================\n\nCommand exited with code 0.");
        let out = project_str("shell", &c, Some(&a), &pytest, BUILTINS, false)?;
        assert!(
            out.as_str()
                .starts_with("35 passed (0 failed, 3 skipped) · pytest · artifact art_pass_001"),
            "{}",
            out.as_str()
        );

        let mut jest = String::new();
        for i in 0..45 {
            jest.push_str(&format!("PASS src/components/widget_{i:03}.test.ts\n  ✓ renders variant {i:03} cleanly (2 ms)\n"));
        }
        jest.push_str("\nTest Suites: 45 passed, 45 total\nTests:       1 skipped, 45 passed, 46 total\nSnapshots:   0 total\nTime:        2.41 s\nRan all test suites.\n\nCommand exited with code 0.");
        let out = project_str("shell", &c, Some(&a), &jest, BUILTINS, false)?;
        assert!(
            out.as_str()
                .starts_with("45 passed (0 failed, 1 skipped) · jest · artifact art_pass_001"),
            "{}",
            out.as_str()
        );

        let mut vitest = String::new();
        for i in 0..45 {
            vitest.push_str(&format!(
                " ✓ src/modules/feature_{i:03}.test.ts (1 test) 3ms\n"
            ));
        }
        vitest.push_str("\n Test Files  45 passed (45)\n      Tests  45 passed | 2 skipped (47)\n   Start at  12:00:00\n   Duration  1.10s\n\nCommand exited with code 0.");
        let out = project_str("shell", &c, Some(&a), &vitest, BUILTINS, false)?;
        assert!(
            out.as_str()
                .starts_with("45 passed (0 failed, 2 skipped) · vitest · artifact art_pass_001"),
            "{}",
            out.as_str()
        );

        let mut go_test = String::new();
        for i in 0..45 {
            go_test.push_str(&format!("=== RUN   TestLongPackageBehaviorCase{i:03}\n--- PASS: TestLongPackageBehaviorCase{i:03} (0.00s)\n"));
        }
        go_test
            .push_str("PASS\nok  \tgithub.com/example/pkg\t0.145s\n\nCommand exited with code 0.");
        let out = project_str("shell", &c, Some(&a), &go_test, BUILTINS, false)?;
        assert!(
            out.as_str()
                .starts_with("45 passed (0 failed, 0 skipped) · go test · artifact art_pass_001"),
            "{}",
            out.as_str()
        );

        Ok(())
    }

    #[test]
    fn failing_test_run_preserves_failure_diagnostics_and_never_emits_pass_receipt(
    ) -> Result<(), String> {
        let c = call("call_test_fail")?;
        let a = art("art_fail_001")?;
        let mut raw = String::from("running 1200 tests\n");
        for i in 0..600 {
            raw.push_str(&format!(
                "test noise::passing_before_{i:04}_padding_line ... ok\n"
            ));
        }
        raw.push_str("test core::critical_invariant ... FAILED\n");
        for i in 0..600 {
            raw.push_str(&format!(
                "test noise::passing_after_{i:04}_padding_line ... ok\n"
            ));
        }
        raw.push_str("\nfailures:\n\n---- core::critical_invariant stdout ----\n");
        raw.push_str("thread 'core::critical_invariant' panicked at src/core.rs:88:9:\n");
        raw.push_str("assertion `left == right` failed\n  left: 41\n right: 42\n\n");
        raw.push_str("failures:\n    core::critical_invariant\n\n");
        raw.push_str("test result: FAILED. 1200 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n\nCommand exited with code 101.");
        assert!(raw.len() > SHELL_CAP_BYTES);

        let out = project_str("shell", &c, Some(&a), &raw, BUILTINS, false)?;
        assert!(out.as_str().len() <= SHELL_CAP_BYTES);
        assert!(!out.as_str().contains("0 failed"));
        assert!(out.as_str().contains("core::critical_invariant"));
        assert!(out.as_str().contains("left: 41"));
        assert!(out.as_str().contains("right: 42"));
        assert!(out.as_str().contains("test result: FAILED."));
        assert!(out.as_str().contains("\"artifact\":\"art_fail_001\""));
        Ok(())
    }

    #[test]
    fn chained_commands_and_warnings_never_emit_false_pass_receipt() -> Result<(), String> {
        let c = call("call_chained")?;
        let a = art("art_chained_001")?;
        let mut chained = String::from("running 50 tests\n");
        for i in 0..50 {
            chained.push_str(&format!("test suite::case_{i:03}_padding_text ... ok\n"));
        }
        chained.push_str("test result: ok. 50 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\nEXTRA_CHAINED_OUTPUT_MUST_SURVIVE\n\nCommand exited with code 0.");
        let out = project_str("shell", &c, Some(&a), &chained, BUILTINS, false)?;
        assert!(out.as_str().contains("EXTRA_CHAINED_OUTPUT_MUST_SURVIVE"));
        assert!(!out.as_str().contains("· cargo test ·"));

        let mut warned = String::from("warning: unused variable `x`\nrunning 50 tests\n");
        for i in 0..50 {
            warned.push_str(&format!("test suite::case_{i:03}_padding_text ... ok\n"));
        }
        warned.push_str("test result: ok. 50 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n\nCommand exited with code 0.");
        let out = project_str("shell", &c, Some(&a), &warned, BUILTINS, false)?;
        assert!(out.as_str().contains("warning: unused variable"));
        assert!(!out.as_str().contains("· cargo test ·"));
        Ok(())
    }

    #[test]
    fn exec_command_and_write_stdin_preserve_valid_json_envelopes() -> Result<(), String> {
        let c = call("call_exec_json")?;
        let a = art("art_exec_001")?;
        let huge_output = format!(
            "HEAD_LINE\n{}\nTAIL_LINE",
            "line \"with\" escapes\n".repeat(4000)
        );
        let envelope = serde_json::json!({
            "session_id": "op_exec_1",
            "enforcement": { "kind": "harness_only" },
            "ran": true,
            "output": huge_output,
            "output_cursor": 99999,
            "omitted_bytes": 0,
            "has_more_output": false,
            "done": true,
            "pipe": "drained",
            "cleanup": "complete",
            "status": "exited",
            "exit_code": 0
        })
        .to_string();
        assert!(envelope.len() > SHELL_CAP_BYTES);

        for tool in ["exec_command", "write_stdin"] {
            let projected = project_str(tool, &c, Some(&a), &envelope, BUILTINS, false)?;
            assert!(projected.as_str().len() <= SHELL_CAP_BYTES);
            let parsed: serde_json::Value =
                serde_json::from_str(projected.as_str()).map_err(|e| e.to_string())?;
            assert_eq!(parsed["session_id"], "op_exec_1");
            assert_eq!(parsed["output_cursor"], 99999);
            assert_eq!(parsed["status"], "exited");
            let inner = parsed["output"].as_str().ok_or("missing output string")?;
            assert!(inner.starts_with("HEAD_LINE"));
            assert!(inner.ends_with("TAIL_LINE"));
            assert!(inner.contains("\"artifact\":\"art_exec_001\""));
        }

        // Clean passing test run inside exec_command emits concise receipt inside valid JSON.
        let mut cargo_out = String::from("running 60 tests\n");
        for i in 0..60 {
            cargo_out.push_str(&format!(
                "test suite::exec_case_{i:03}_long_padding_name ... ok\n"
            ));
        }
        cargo_out.push_str(
            "test result: ok. 60 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n",
        );
        let pass_env = serde_json::json!({
            "session_id": "op_exec_pass",
            "ran": true,
            "output": cargo_out,
            "output_cursor": 3500,
            "omitted_bytes": 0,
            "has_more_output": false,
            "done": true,
            "cleanup": "complete",
            "status": "exited",
            "exit_code": 0
        })
        .to_string();
        let projected = project_str("exec_command", &c, Some(&a), &pass_env, BUILTINS, false)?;
        let parsed: serde_json::Value =
            serde_json::from_str(projected.as_str()).map_err(|e| e.to_string())?;
        assert_eq!(parsed["exit_code"], 0);
        assert!(parsed["output"]
            .as_str()
            .ok_or("output")?
            .starts_with("60 passed (0 failed, 0 skipped) · cargo test · artifact art_exec_001"));
        Ok(())
    }

    #[test]
    fn broadened_tool_classes_bound_cleanly_and_keep_read_window_untouched() -> Result<(), String> {
        let c = call("call_broad")?;
        let a = art("art_broad_001")?;

        let web_huge = "w".repeat(HARD_CAP_BYTES + 64 * 1024);
        let web_out = project_str("web_fetch", &c, Some(&a), &web_huge, BUILTINS, false)?;
        assert!(web_out.as_str().len() <= SEARCH_CAP_BYTES);
        assert!(web_out.as_str().contains("\"artifact\":\"art_broad_001\""));

        let grep_huge = "g".repeat(128 * 1024);
        let grep_out = project_str("grep", &c, Some(&a), &grep_huge, BUILTINS, false)?;
        assert!(grep_out.as_str().len() <= SEARCH_CAP_BYTES);

        let lines_huge = "l".repeat(192 * 1024);
        let lines_out = project_str("read_lines", &c, Some(&a), &lines_huge, BUILTINS, false)?;
        assert!(lines_out.as_str().len() <= DOCUMENT_CAP_BYTES);
        assert!(lines_out.as_str().len() > SEARCH_CAP_BYTES);

        // `read`'s 50 KiB window is untouched; only > 1 MiB triggers hard cap.
        let read_50k = "r".repeat(52 * 1024);
        let read_out = project_str("read", &c, Some(&a), &read_50k, BUILTINS, false)?;
        assert_eq!(read_out.as_str(), read_50k);

        let read_over_1m = "r".repeat(HARD_CAP_BYTES + 4096);
        let read_capped = project_str("read", &c, Some(&a), &read_over_1m, BUILTINS, false)?;
        assert!(read_capped.as_str().len() <= HARD_CAP_BYTES);

        // Byte-for-byte determinism across repeated projections.
        let again = project_str("grep", &c, Some(&a), &grep_huge, BUILTINS, false)?;
        assert_eq!(grep_out, again);
        Ok(())
    }
}
