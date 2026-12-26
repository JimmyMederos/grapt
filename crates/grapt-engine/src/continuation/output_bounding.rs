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
        && object.get("interrupt").is_none()
        && object.get("cleanup_error").is_none()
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
    if overhead > cap {
        return None;
    }

    let failing_tests =
        tool == "exec_command" && is_failing_test_output(&output_text, exit_code, is_error);
    let max_inner = cap - overhead;
    let build_candidate = |inner_cap: usize| {
        if failing_tests {
            let guidance =
                history_guidance(call, artifact, Some(0), INLINE_ID_BYTES.min(inner_cap / 4));
            if let Some(prioritized) = prioritize_test_failures(&output_text, inner_cap, &guidance)
            {
                return prioritized;
            }
        }
        head_tail_bound(&output_text, inner_cap, "Shell", call, artifact, true)
    };

    let mut lo = 0usize;
    let mut hi = max_inner.min(output_text.len().saturating_sub(1));
    let mut best: Option<String> = None;
    // Binary search over `0..=hi` (<= 16 steps for 32 KiB) for the largest
    // inner cap whose JSON-serialized envelope stays within `cap`.
    for _ in 0..16 {
        if lo > hi {
            break;
        }
        let mid = lo + (hi - lo) / 2;
        let candidate = build_candidate(mid);
        if let Some(encoded) = encode_envelope_output(&mut value, &candidate, cap) {
            best = Some(encoded);
            if mid == hi {
                break;
            }
            lo = mid + 1;
        } else {
            if mid == 0 {
                break;
            }
            hi = mid - 1;
        }
    }
    best.or_else(|| fit_compact_notice(&mut value, cap, call, artifact, output_text.len()))
}

fn fit_compact_notice(
    value: &mut serde_json::Value,
    cap: usize,
    call: &ToolCallId,
    artifact: Option<&ArtifactId>,
    captured_bytes: usize,
) -> Option<String> {
    let art_guidance = artifact.map(|id| format!("history({{\"artifact\":\"{}\"}})", id.as_str()));
    let short_guidance = history_guidance(call, artifact, Some(0), 128);
    let mut candidates = vec![format!(
        "[Shell output truncated ({captured_bytes}B); recover with {short_guidance}]"
    )];
    if let Some(art_g) = art_guidance {
        candidates.push(format!(
            "[Shell output truncated ({captured_bytes}B); {art_g}]"
        ));
    }
    candidates.push(format!("[truncated {captured_bytes}B; history({{}})]"));
    candidates.push("[truncated; history({})]".to_owned());
    candidates.push("[truncated]".to_owned());
    for notice in candidates {
        if let Some(encoded) = encode_envelope_output(value, &notice, cap) {
            return Some(encoded);
        }
    }
    let overhead = envelope_overhead(value)?;
    let avail = cap.saturating_sub(overhead);
    let clipped = &"[truncated]"[..avail.min("[truncated]".len())];
    encode_envelope_output(value, clipped, cap)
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
            format!("{history_name}({{\"call\":{c},\"offset\":{off},\"artifact\":{a}}})")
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
        return compact_truncation_notice(cap, label, call, artifact, text.len());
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

fn compact_truncation_notice(
    cap: usize,
    label: &str,
    call: &ToolCallId,
    artifact: Option<&ArtifactId>,
    captured_bytes: usize,
) -> String {
    let short_guidance = history_guidance(call, artifact, Some(0), cap / 4);
    let art_notice = artifact.map(|id| {
        format!(
            "[{label} truncated ({captured_bytes}B); history({{\"artifact\":\"{}\"}})]",
            id.as_str()
        )
    });
    let options = [
        format!("[{label} truncated ({captured_bytes}B); recover with {short_guidance}]"),
        art_notice.unwrap_or_default(),
        format!("[truncated {captured_bytes}B; history({{}})]"),
        "[truncated; history({})]".to_owned(),
        "[truncated]".to_owned(),
    ];
    for option in options {
        if !option.is_empty() && option.len() <= cap {
            return option;
        }
    }
    "[truncated]"[..cap.min("[truncated]".len())].to_owned()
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

    #[test]
    fn strict_test_receipts_reject_chained_filtered_warnings_and_package_only_runs(
    ) -> Result<(), String> {
        let c = call("call_strict")?;
        let a = art("art_strict_001")?;
        let pad_jest: String = (0..45)
            .map(|i| format!("PASS src/components/w_{i:03}.test.ts\n  ✓ renders {i:03} (2 ms)\n"))
            .collect();
        let jest_summary = "\nTest Suites: 45 passed, 45 total\nTests:       45 passed, 45 total\nSnapshots:   0 total\nTime:        1.2 s\nRan all test suites.\n\nCommand exited with code 0.";
        for bad in [
            format!("src/a.ts(1,1): error TS2322\n{pad_jest}{jest_summary}"),
            format!("npm WARN deprecated pkg@1.0.0\n{pad_jest}{jest_summary}"),
            format!("console.warn('deprecated')\n{pad_jest}{jest_summary}"),
            format!("Warning: ReactDOM.render is deprecated\n{pad_jest}{jest_summary}"),
            format!("(node:1) ExperimentalWarning: fetch\n{pad_jest}{jest_summary}"),
            format!("{pad_jest}\nTest Suites: 45 passed, 45 total\nTests:       45 passed, 45 total\nSnapshots:   1 obsolete, 0 total\nTime:        1.2 s\nRan all test suites.\n\nCommand exited with code 0."),
            format!("{pad_jest}\nTest Suites: 45 passed, 45 total\nTests:       45 passed, 45 total\nTime:        1.2 s\nRan all test suites matching /widget/.\n\nCommand exited with code 0."),
            format!("{pad_jest}\nTest Suites: 1 skipped, 45 passed, 46 total\nTests:       45 passed, 45 total\nTime:        1.2 s\nRan all test suites.\n\nCommand exited with code 0."),
            format!("{pad_jest}{jest_summary}\nTest Suites: 1 passed, 1 total\nTests:       1 passed, 1 total\nRan all test suites.\n\nCommand exited with code 0."),
        ] {
            let out = project_str("shell", &c, Some(&a), &bad, BUILTINS, false)?;
            assert!(!out.as_str().contains("· jest ·"), "false jest receipt: {}", out.as_str());
        }

        let pad_vitest: String = (0..65)
            .map(|i| format!(" ✓ src/m_{i:03}.test.ts (1 test) 2ms\n"))
            .collect();
        let bad_vitest = format!(
            "{pad_vitest}\n Test Files  65 passed (65)\n      Tests  65 passed (65)\n     Errors  1 error\n   Duration  1.0s\n\nCommand exited with code 0."
        );
        assert!(bad_vitest.len() > 2_048);
        let out = project_str("shell", &c, Some(&a), &bad_vitest, BUILTINS, false)?;
        assert!(!out.as_str().contains("· vitest ·"));

        let pad_pytest: String = (0..35)
            .map(|i| format!("tests/test_p.py::test_case_{i:03}_padding PASSED [100%]\n"))
            .collect();
        let py_head = "============================= test session starts ==============================\nplatform linux -- Python 3.12\ncollected 35 items\n\n";
        let py_tail = "\n============================== 35 passed in 1.0s ==============================\n\nCommand exited with code 0.";
        for bad in [
            format!("{py_head}{pad_pytest}\n{py_head}{pad_pytest}{py_tail}"),
            format!("{py_head}arbitrary print from pytest -s\n{pad_pytest}{py_tail}"),
            format!("{py_head}{pad_pytest}\nName      Stmts   Miss  Cover\n-----------------------------\napp.py       20      2    90%\n{py_tail}"),
            format!("{py_head}RuntimeWarning: overflow\n{pad_pytest}{py_tail}"),
            format!("{py_head}ERROR collecting tests/broken.py\n{pad_pytest}{py_tail}"),
            format!("{py_head}{pad_pytest}\n=== short test summary info ===\n{py_tail}"),
        ] {
            let out = project_str("shell", &c, Some(&a), &bad, BUILTINS, false)?;
            assert!(!out.as_str().contains("· pytest ·"), "false pytest receipt: {}", out.as_str());
        }

        // Cargo: filtered/measured > 0 rejected; stdout-then-stderr order accepted.
        let mut cargo_filtered = String::from("running 65 tests\n");
        for i in 0..65 {
            cargo_filtered.push_str(&format!(
                "test module::case_{i:03}_long_padding_text ... ok\n"
            ));
        }
        let cargo_stdout_first = format!(
            "{cargo_filtered}\ntest result: ok. 65 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.1s\n   Compiling grapt-engine v0.1.0\n    Finished `test` profile\n     Running unittests src/lib.rs\n\nCommand exited with code 0."
        );
        let out = project_str("shell", &c, Some(&a), &cargo_stdout_first, BUILTINS, false)?;
        assert!(out
            .as_str()
            .starts_with("65 passed (0 failed, 0 skipped) · cargo test ·"));

        let cargo_partial = format!(
            "{cargo_filtered}\ntest result: ok. 65 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out\n\nCommand exited with code 0."
        );
        let out = project_str("shell", &c, Some(&a), &cargo_partial, BUILTINS, false)?;
        assert!(!out.as_str().contains("· cargo test ·"));

        // Go: package-only, cached, and no-test runs rejected.
        let go_pkg_only = format!(
            "{}\nCommand exited with code 0.",
            (0..65)
                .map(|i| format!("ok  \tgithub.com/example/service/pkg_{i:03}\t0.012s\n"))
                .collect::<String>()
        );
        let out = project_str("shell", &c, Some(&a), &go_pkg_only, BUILTINS, false)?;
        assert!(!out.as_str().contains("· go test ·"));

        let mut go_cached = String::new();
        for i in 0..60 {
            go_cached.push_str(&format!(
                "=== RUN   TestLongCachedCase{i:03}\n--- PASS: TestLongCachedCase{i:03} (0.00s)\n"
            ));
        }
        go_cached.push_str("ok  \tgithub.com/example/pkg\t(cached)\n\nCommand exited with code 0.");
        let out = project_str("shell", &c, Some(&a), &go_cached, BUILTINS, false)?;
        assert!(!out.as_str().contains("· go test ·"));
        Ok(())
    }

    #[test]
    fn failure_prioritizer_respects_middle_truncation_budget_and_exit_zero_gate(
    ) -> Result<(), String> {
        let c = call("call_many_fail")?;
        let a = art("art_many_fail")?;
        let mut raw = String::from("running 1800 tests\n");
        for i in 0..1500 {
            raw.push_str(&format!("test noise::pass_{i:04}_padding_text ... ok\n"));
        }
        for i in 0..300 {
            raw.push_str(&format!(
                "---- suite::fail_{i:03} stdout ----\nthread 'suite::fail_{i:03}' panicked at src/m.rs:{i}:1:\nassertion `left == right` failed\n  left: {i}\n right: 9999\n\n"
            ));
        }
        raw.push_str("failures:\n    suite::fail_299\n\ntest result: FAILED. 1500 passed; 300 failed; 0 ignored; 0 measured; 0 filtered out\n\nCommand exited with code 101.");
        let out = project_str("shell", &c, Some(&a), &raw, BUILTINS, false)?;
        assert!(out.as_str().len() <= SHELL_CAP_BYTES);
        assert!(out
            .as_str()
            .contains("[Test failure output prioritized for model context:"));
        assert!(out.as_str().contains("[... middle failures truncated ...]"));
        assert!(out.as_str().contains("test result: FAILED."));

        // Exit-0 command (e.g. `cat ci.log`) containing failure keywords is NOT rewritten as failing tests.
        let exit_zero_log = raw.replace(
            "Command exited with code 101.",
            "Command exited with code 0.",
        );
        let out_zero = project_str("shell", &c, Some(&a), &exit_zero_log, BUILTINS, false)?;
        assert!(out_zero.as_str().len() <= SHELL_CAP_BYTES);
        assert!(!out_zero
            .as_str()
            .contains("[Test failure output prioritized for model context:"));
        assert!(out_zero
            .as_str()
            .contains("[Shell output shortened for model context:"));
        Ok(())
    }

    #[test]
    fn escape_heavy_and_large_overhead_envelopes_preserve_valid_json_and_markers(
    ) -> Result<(), String> {
        let c = call("call_esc")?;
        let a = art("art_esc_001")?;
        for payload in [
            "\n".repeat(60_000),
            "\x1b".repeat(40_000),
            "\"".repeat(40_000),
        ] {
            let env = serde_json::json!({
                "session_id": "op_esc",
                "ran": true,
                "output": payload,
                "output_cursor": 40_000,
                "omitted_bytes": 0,
                "has_more_output": false,
                "done": true,
                "cleanup": "complete",
                "status": "exited",
                "exit_code": 0
            })
            .to_string();
            let projected = project_str("exec_command", &c, Some(&a), &env, BUILTINS, false)?;
            assert!(projected.as_str().len() <= SHELL_CAP_BYTES);
            assert!(
                projected.as_str().len() > 24 * 1024,
                "binary search collapsed budget: {}",
                projected.as_str().len()
            );
            let parsed: serde_json::Value =
                serde_json::from_str(projected.as_str()).map_err(|e| e.to_string())?;
            let inner = parsed["output"].as_str().ok_or("inner output")?;
            assert!(inner.contains("\"artifact\":\"art_esc_001\""));
            assert!(inner.contains("output shortened for model context:"));
        }

        // Large-overhead (31_500 bytes) + escape-heavy output fits valid JSON with recovery pointer.
        let large_env = serde_json::json!({
            "session_id": "op_large_overhead",
            "ran": true,
            "notice": "n".repeat(31_300),
            "output": "\x1b".repeat(500),
            "output_cursor": 500,
            "omitted_bytes": 0,
            "has_more_output": false,
            "done": true,
            "cleanup": "complete",
            "status": "exited",
            "exit_code": 0
        })
        .to_string();
        assert!(large_env.len() > SHELL_CAP_BYTES);
        let projected = project_str("exec_command", &c, Some(&a), &large_env, BUILTINS, false)?;
        assert!(projected.as_str().len() <= SHELL_CAP_BYTES);
        let parsed: serde_json::Value =
            serde_json::from_str(projected.as_str()).map_err(|e| e.to_string())?;
        let inner = parsed["output"].as_str().ok_or("inner output")?;
        assert!(inner.contains("art_esc_001"));
        assert!(inner.contains("shortened") || inner.contains("truncated"));

        // `interrupt` or `cleanup_error` prevents pass-receipt collapse.
        let mut cargo_out = String::from("running 60 tests\n");
        for i in 0..60 {
            cargo_out.push_str(&format!("test s::c_{i:03}_padding_text ... ok\n"));
        }
        cargo_out.push_str(
            "test result: ok. 60 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n",
        );
        for field in ["interrupt", "cleanup_error"] {
            let mut obj = serde_json::json!({
                "session_id": "op_guard",
                "ran": true,
                "output": cargo_out,
                "output_cursor": 3500,
                "omitted_bytes": 0,
                "has_more_output": false,
                "done": true,
                "cleanup": "complete",
                "status": "exited",
                "exit_code": 0
            });
            obj[field] = serde_json::json!("signal");
            let projected = project_str(
                "exec_command",
                &c,
                Some(&a),
                &obj.to_string(),
                BUILTINS,
                false,
            )?;
            assert!(!projected.as_str().contains("· cargo test ·"), "{field}");
        }
        Ok(())
    }
}
