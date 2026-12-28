#!/usr/bin/env python3
"""Repeatable A/B benchmark harness comparing Grapt ToolLens arms against canonical.

Runs a JSON task manifest across candidate ToolLens arms (for example
`canonical`, `openai`, `openai-shell`) via `grapt run --jsonl`, supporting both
isolated durable temp-service runs (which exercise `exec_command`/`write_stdin`),
sequential `--live-service` durable runs (for OAuth-backed profiles without
cloning/duplicating refresh tokens; Grapt itself still owns normal OAuth token
refresh on that live profile), and `--ephemeral` runs. Deduplicates assistant
messages by ID and reads durable session metadata when available to report pass
rate, turns, wall time, tool dispatch errors separated from command nonzero
exits and timeouts, edit retry rate, fresh input token split (first vs follow-up
turns), environment-friction hits, token usage, cache hit rate, and estimated
USD cost.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import sqlite3
import subprocess
import tempfile
import time
from dataclasses import asdict, dataclass, field
from pathlib import Path
from typing import Any

EDIT_TOOLS = frozenset(
    {
        "edit",
        "write",
        "patch",
        "apply_patch",
        "edit_notebook",
        "Edit",
        "Write",
        "edit_file",
        "write_file",
        "replace",
    }
)
COMMAND_LAUNCH_TOOLS = frozenset({"shell", "exec_command", "Bash", "run_command", "run_shell_command"})
COMMAND_CONTINUATION_TOOLS = frozenset({"write_stdin"})
COMMAND_TOOLS = COMMAND_LAUNCH_TOOLS | COMMAND_CONTINUATION_TOOLS
LIST_TOOLS = frozenset({"list", "list_directory"})
READ_TOOLS = frozenset({"read", "Read", "read_file"})
INSTRUCTION_FILENAMES = ("AGENTS.md", "AGENTS.override.md", "CLAUDE.md")
INSTRUCTION_FILENAMES_SET = frozenset(INSTRUCTION_FILENAMES)

_HOOK_ANNOTATION_SEPARATOR = "\n\n[Lifecycle hook annotations]\n"
_EXIT_CODE_LINE_RE = re.compile(r"^(?:Command exited with code (-?\d+)\.|Exit code:\s*(-?\d+))$")
_SIGNAL_LINE_RE = re.compile(r"^Command terminated by signal \(.+\)\.$")
_SHELL_NOTICE_LINE_RE = re.compile(r"^\[(?:shell|sandbox|stdout output bounded|stderr output bounded):")
_ERROR_TIMEOUT_RE = re.compile(r"(?:\btimed[\s_-]?out\b|\btimeout\b)", re.IGNORECASE)
_SE_NOT_FOUND_RE = re.compile(
    r"(?:\bse:\s*(?:command\s+)?not found|\bcommand not found:\s*se\b|'se'\s+is not recognized|the term ['\"]?se['\"]?\s+is not recognized)",
    re.IGNORECASE,
)
_INSTRUCTION_NAME_PATTERN = r"(?:AGENTS\.md|AGENTS\.override\.md|CLAUDE\.md)"
_LS_DIR_INSTRUCTION_RE = re.compile(
    rf"^d[rwxstST-]{{9}}\S*\s+.*(?:\b|/){_INSTRUCTION_NAME_PATTERN}/?\s*$",
    re.MULTILINE,
)
_WIN_DIR_INSTRUCTION_RE = re.compile(
    rf"(?:<DIR>|d[-a-z]{{4,5}})\s+.*(?:\b|[\\/]){_INSTRUCTION_NAME_PATTERN}\b",
    re.MULTILINE,
)
_TRAILING_SLASH_INSTRUCTION_RE = re.compile(
    rf"(?:^|[\s/]){_INSTRUCTION_NAME_PATTERN}/(?:\s|$)",
    re.MULTILINE,
)
_INLINE_IS_DIR_INSTRUCTION_RE = re.compile(
    rf"(?:{_INSTRUCTION_NAME_PATTERN}[^.\n]{{0,48}}\bis a directory\b|\bis a directory\b[^.\n]{{0,48}}{_INSTRUCTION_NAME_PATTERN})",
    re.IGNORECASE,
)
_READ_REFUSES_DIR_INSTRUCTION_RE = re.compile(
    rf"\b(?:read|read_file)\s+refuses\s+directory\s+[^\n;]{{0,240}}(?<![A-Za-z0-9_.-]){_INSTRUCTION_NAME_PATTERN}/?(?![A-Za-z0-9_.-])",
    re.IGNORECASE,
)
_OS_IS_DIR_RE = re.compile(
    r"(?:\bIs a directory\b|\bEISDIR\b|\bos error 21\b|\bcannot read\b[^.\n]*\bis a directory\b|\brefuses directory\b)"
)
_INPUT_INSTRUCTION_RE = re.compile(rf"(?:^|[\s/\\'\":=]){_INSTRUCTION_NAME_PATTERN}(?:$|[\s/\\'\";,}}])")


@dataclass
class TaskResult:
    arm: str
    task_id: str
    repeat: int
    passed: bool
    exit_code: int
    verify_code: int
    wall_ms: int
    turns: int
    tool_calls: int
    failed_tool_calls: int
    edit_calls: int
    failed_edit_calls: int
    usage_present: bool
    input_tokens: int
    output_tokens: int
    reasoning_tokens: int
    cache_read_tokens: int
    cache_write_tokens: int
    cost_present: bool
    cost_usd: float
    error: str | None = None
    # Runtime & outcome telemetry (defaults preserve backward compatibility).
    actual_lens: str | None = None
    actual_effort: str | None = None
    atlas_offered: bool | None = None
    atlas_source: str | None = None
    mcp_tool_count: int | None = None
    initial_input_tokens: int = 0
    followup_input_tokens: int = 0
    tool_counts: dict[str, int] = field(default_factory=dict)
    tool_dispatch_errors: int | None = None
    command_launches: int = 0
    command_continuations: int = 0
    command_nonzero_exits: int = 0
    command_timeouts: int = 0
    se_not_found_hits: int = 0
    git_missing_hits: int = 0
    instruction_dir_hits: int = 0
    permission_asks: int = 0

    def __post_init__(self) -> None:
        if self.tool_dispatch_errors is None:
            self.tool_dispatch_errors = self.failed_tool_calls


def decode_json_stream(text: str) -> list[dict[str, Any]]:
    """Decode newline-delimited or concatenated JSON objects from stdout."""
    decoder = json.JSONDecoder()
    records: list[dict[str, Any]] = []
    idx = 0
    length = len(text)
    while idx < length:
        while idx < length and text[idx].isspace():
            idx += 1
        if idx >= length:
            break
        obj, end = decoder.raw_decode(text, idx)
        if isinstance(obj, dict):
            records.append(obj)
        idx = end
    return records


def decode_json_stream_prefix(raw: str) -> list[dict[str, Any]]:
    """Decode every complete JSON object before a truncated tail (e.g. on timeout)."""
    decoder = json.JSONDecoder()
    records: list[dict[str, Any]] = []
    idx = 0
    n = len(raw)
    while idx < n:
        while idx < n and raw[idx].isspace():
            idx += 1
        if idx >= n:
            break
        try:
            obj, end = decoder.raw_decode(raw, idx)
        except json.JSONDecodeError:
            break
        if isinstance(obj, dict):
            records.append(obj)
        idx = end
    return records


def _is_int_not_bool(val: Any) -> bool:
    return isinstance(val, int) and not isinstance(val, bool)


def _is_num_not_bool(val: Any) -> bool:
    return isinstance(val, (int, float)) and not isinstance(val, bool)


def _normalize_lens_pin(raw: Any) -> str | None:
    if not isinstance(raw, str):
        return None
    stripped = raw.strip()
    if not stripped:
        return None
    return stripped.split()[0]


def _normalize_effort(raw: Any) -> str | None:
    if not isinstance(raw, str):
        return None
    stripped = raw.strip()
    return stripped if stripped else None


def _is_atlas_tool_name(name: Any) -> bool:
    if not isinstance(name, str):
        return False
    lower = name.strip().lower()
    return lower == "atlas" or lower == "stateengine_atlas" or lower.endswith("_atlas")


def _record_session_id(obj: dict[str, Any]) -> str | None:
    for key in ("sessionID", "sessionId", "session"):
        val = obj.get(key)
        if isinstance(val, str) and val.startswith("ses_"):
            return val
    data = obj.get("data")
    if isinstance(data, dict):
        for key in ("sessionID", "sessionId", "session"):
            val = data.get(key)
            if isinstance(val, str) and val.startswith("ses_"):
                return val
    return None


def _extract_session_id(records: list[dict[str, Any]]) -> str | None:
    for rec in records:
        sid = _record_session_id(rec)
        if sid is not None:
            return sid
    return None


def _extract_mcp_tools_list(raw: Any) -> tuple[bool, int] | None:
    if not isinstance(raw, list):
        return None
    names: list[str] = []
    for item in raw:
        if isinstance(item, str):
            names.append(item)
        elif isinstance(item, dict) and isinstance(item.get("name"), str):
            names.append(item["name"])
    return (any(_is_atlas_tool_name(n) for n in names), len(raw))


def _scan_telemetry_dict(obj: dict[str, Any], out: dict[str, Any]) -> None:
    """Scan a JSON record or metadata dict for lens, effort, Atlas, and MCP fields."""
    for key in ("actual_lens", "actualLens", "lens_pin", "lensPin", "tool_lens", "toolLens"):
        pin = _normalize_lens_pin(obj.get(key))
        if pin is not None:
            out["actual_lens"] = pin
    for key in ("actual_effort", "actualEffort", "reasoning_effort", "reasoningEffort", "effort"):
        eff = _normalize_effort(obj.get(key))
        if eff is not None:
            out["actual_effort"] = eff
    model = obj.get("model")
    if isinstance(model, dict):
        eff = _normalize_effort(model.get("variant"))
        if eff is not None:
            out["actual_effort"] = eff
    for key in ("atlas_offered", "atlasOffered"):
        val = obj.get(key)
        if isinstance(val, bool):
            out["atlas_offered"] = val
            out["atlas_source"] = "jsonl"
    for key in ("mcp_tool_count", "mcpToolCount"):
        val = obj.get(key)
        if _is_int_not_bool(val):
            out["mcp_tool_count"] = int(val)
    for key in ("mcp_tools", "mcpTools"):
        parsed = _extract_mcp_tools_list(obj.get(key))
        if parsed is not None:
            atlas_flag, count = parsed
            out["atlas_offered"] = atlas_flag
            out["atlas_source"] = "jsonl"
            out["mcp_tool_count"] = count


def _collect_tool_payloads(
    state: dict[str, Any],
) -> tuple[list[str], list[dict[str, Any]], list[str]]:
    """Extract raw content texts, parsed JSON payloads, and error texts from a tool state."""
    raw_texts: list[str] = []
    parsed_jsons: list[dict[str, Any]] = []
    error_texts: list[str] = []

    def _add_text(raw: str) -> None:
        raw_texts.append(raw)
        stripped = raw.strip()
        if stripped.startswith("{") and stripped.endswith("}"):
            try:
                obj = json.loads(stripped)
            except json.JSONDecodeError:
                obj = None
            if isinstance(obj, dict):
                parsed_jsons.append(obj)

    content = state.get("content")
    if isinstance(content, list):
        for item in content:
            if isinstance(item, dict) and isinstance(item.get("text"), str):
                _add_text(item["text"])
    output = state.get("output")
    if isinstance(output, str):
        _add_text(output)

    err = state.get("error")
    if isinstance(err, dict):
        for key in ("type", "message"):
            val = err.get(key)
            if isinstance(val, str) and val:
                error_texts.append(val)
    elif isinstance(err, str) and err:
        error_texts.append(err)

    return raw_texts, parsed_jsons, error_texts


def _find_process_report(parsed_jsons: list[dict[str, Any]]) -> dict[str, Any] | None:
    """Return the first structured ProcessReport dict (`exec_command` / `write_stdin`) if present."""
    for obj in parsed_jsons:
        if isinstance(obj.get("status"), str):
            return obj
    return None


def _strip_valid_hook_annotations(text: str) -> str:
    """Strip trailing `[Lifecycle hook annotations]` ONLY if the suffix is a valid JSON string array."""
    idx = text.rfind(_HOOK_ANNOTATION_SEPARATOR)
    if idx == -1:
        return text
    tail = text[idx + len(_HOOK_ANNOTATION_SEPARATOR) :].strip()
    try:
        parsed = json.loads(tail)
    except json.JSONDecodeError:
        return text
    if isinstance(parsed, list) and all(isinstance(item, str) for item in parsed):
        return text[:idx]
    return text


def _parse_shell_footer_nonzero(text: str) -> bool | None:
    """Parse closing one-shot shell footer: exit code or signal termination.

    Returns True for nonzero exit or signal kill, False for exit code 0, None if absent.
    """
    body = _strip_valid_hook_annotations(text)
    lines = [line.strip() for line in body.splitlines()]
    while lines and not lines[-1]:
        lines.pop()
    while lines and _SHELL_NOTICE_LINE_RE.match(lines[-1]):
        lines.pop()
        while lines and not lines[-1]:
            lines.pop()
    if not lines:
        return None
    last = lines[-1]
    if _SIGNAL_LINE_RE.match(last):
        return True
    match = _EXIT_CODE_LINE_RE.match(last)
    if not match:
        return None
    raw = match.group(1) if match.group(1) is not None else match.group(2)
    return int(raw) != 0 if raw is not None else None


def _classify_command_outcome(
    status: Any,
    state: dict[str, Any],
    raw_texts: list[str],
    parsed_jsons: list[dict[str, Any]],
    error_texts: list[str],
) -> tuple[bool, bool, str | None]:
    """Return `(is_nonzero, is_timeout, op_id)` for a command tool call.

    When a structured `ProcessReport` dict is present, its own structured fields
    (`status`, `exit_code`, `timed_out`) take priority over `state.metadata` and
    its `"output"` text is never regex-scanned for timeouts or exit footers. For
    one-shot shells without a `ProcessReport`, timeout classification is strictly
    gated on `state.status == "error"`, never from completed metadata or stdout.
    """
    meta = state.get("metadata") if isinstance(state.get("metadata"), dict) else {}
    report = _find_process_report(parsed_jsons)

    if report is not None:
        raw_op = report.get("session_id")
        op_id = raw_op if isinstance(raw_op, str) and raw_op else None
        report_status = str(report.get("status") or "").lower()
        if (
            report.get("timed_out") is True
            or report.get("timedOut") is True
            or report_status in {"timed_out", "timeout"}
        ):
            return False, True, op_id
        if report_status == "exited":
            if status == "completed":
                for key in ("exit_code", "exitCode"):
                    val = report.get(key)
                    if _is_int_not_bool(val):
                        return (int(val) != 0), False, op_id
                for key in ("exit_code", "exitCode"):
                    val = meta.get(key)
                    if _is_int_not_bool(val):
                        return (int(val) != 0), False, op_id
            return False, False, op_id
        if report_status in {"running", "cancelled", "failed"}:
            return False, False, op_id
        if (
            meta.get("timed_out") is True
            or meta.get("timedOut") is True
            or str(meta.get("status") or "").lower() in {"timed_out", "timeout"}
        ):
            return False, True, op_id
        if status == "completed":
            for key in ("exit_code", "exitCode"):
                val = report.get(key)
                if _is_int_not_bool(val):
                    return (int(val) != 0), False, op_id
            for key in ("exit_code", "exitCode"):
                val = meta.get(key)
                if _is_int_not_bool(val):
                    return (int(val) != 0), False, op_id
        return False, False, op_id

    # No ProcessReport: one-shot shell tool result.
    if status == "error":
        is_timeout = (
            meta.get("timed_out") is True
            or meta.get("timedOut") is True
            or str(meta.get("status") or "").lower() in {"timed_out", "timeout"}
            or any(_ERROR_TIMEOUT_RE.search(t) for t in error_texts)
        )
        return False, is_timeout, None

    if status == "completed":
        for key in ("exit_code", "exitCode"):
            val = meta.get(key)
            if _is_int_not_bool(val):
                return (int(val) != 0), False, None
        for text in raw_texts:
            nonzero = _parse_shell_footer_nonzero(text)
            if nonzero is not None:
                return nonzero, False, None
    return False, False, None


def _command_output_texts(
    raw_texts: list[str],
    report: dict[str, Any] | None,
    error_texts: list[str],
) -> list[str]:
    """Return the user/command output and error texts for a command tool call."""
    out: list[str] = []
    if report is not None:
        inner_out = report.get("output")
        if isinstance(inner_out, str) and inner_out:
            out.append(inner_out)
        inner_err = report.get("error")
        if isinstance(inner_err, str) and inner_err:
            out.append(inner_err)
    else:
        out.extend(raw_texts)
    out.extend(error_texts)
    return out


def _has_instruction_dir_hit(
    tool_name: str,
    raw_texts: list[str],
    parsed_jsons: list[dict[str, Any]],
    error_texts: list[str],
    report: dict[str, Any] | None,
    input_obj: Any,
    *,
    is_error: bool,
    is_nonzero: bool,
) -> bool:
    """Detect instruction files (`AGENTS.md`, `AGENTS.override.md`, `CLAUDE.md`) appearing as directories.

    Strictly scoped to:
    - `COMMAND_TOOLS`: `ls`/dir listings, or `Is a directory`/`EISDIR` on failed/nonzero commands;
    - `LIST_TOOLS`: structured `list` JSON entries with `kind: "directory"`;
    - `READ_TOOLS`: error/refusal messages (`read refuses directory ...` / `Is a directory`).
    Never scans normal `read` or `grep` file content.
    """
    if tool_name in LIST_TOOLS:
        for obj in parsed_jsons:
            entries = obj.get("entries")
            if isinstance(entries, list):
                for entry in entries:
                    if not isinstance(entry, dict):
                        continue
                    kind = str(entry.get("kind") or entry.get("type") or "").lower()
                    if kind not in {"directory", "dir"}:
                        continue
                    raw_path = entry.get("path") or entry.get("name")
                    if isinstance(raw_path, str):
                        base = raw_path.replace("\\", "/").rstrip("/").rsplit("/", 1)[-1]
                        if base in INSTRUCTION_FILENAMES_SET:
                            return True
        return False

    input_str = json.dumps(input_obj, sort_keys=True) if isinstance(input_obj, (dict, list)) else str(input_obj or "")
    input_mentions_instruction = bool(_INPUT_INSTRUCTION_RE.search(input_str))

    if tool_name in READ_TOOLS:
        if not is_error:
            return False
        refusal_texts = list(error_texts) + list(raw_texts)
        for text in refusal_texts:
            if _READ_REFUSES_DIR_INSTRUCTION_RE.search(text):
                return True
            if _INLINE_IS_DIR_INSTRUCTION_RE.search(text):
                return True
            if input_mentions_instruction and (
                _OS_IS_DIR_RE.search(text)
                or "is a directory" in text.lower()
                or "refuses directory" in text.lower()
            ):
                return True
        return False

    if tool_name in COMMAND_TOOLS:
        cmd_texts = _command_output_texts(raw_texts, report, error_texts)
        for text in cmd_texts:
            if _LS_DIR_INSTRUCTION_RE.search(text):
                return True
            if _WIN_DIR_INSTRUCTION_RE.search(text):
                return True
            if _TRAILING_SLASH_INSTRUCTION_RE.search(text):
                return True
            if (is_error or is_nonzero) and (
                _INLINE_IS_DIR_INSTRUCTION_RE.search(text)
                or (input_mentions_instruction and (_OS_IS_DIR_RE.search(text) or "is a directory" in text.lower()))
            ):
                return True
        return False

    return False


def extract_metrics(records: list[dict[str, Any]]) -> dict[str, Any]:
    """Deduplicate assistant messages by ID and compute turns, usage, cost, outcomes, and friction."""
    root_session_id = _extract_session_id(records)
    assistants: dict[str, dict[str, Any]] = {}
    assistant_order: dict[str, int] = {}
    assistant_is_root: dict[str, bool] = {}
    next_order = 0
    telemetry: dict[str, Any] = {
        "actual_lens": None,
        "actual_effort": None,
        "atlas_offered": None,
        "atlas_source": None,
        "mcp_tool_count": None,
    }
    atlas_called = False
    stateengine_unavailable_notice = False
    permission_ask_ids: set[str] = set()
    anonymous_permission_asks = 0

    for rec in records:
        rec_session = _record_session_id(rec)
        rec_is_helper = (
            root_session_id is not None
            and rec_session is not None
            and rec_session != root_session_id
        )
        if not rec_is_helper:
            _scan_telemetry_dict(rec, telemetry)
            rec_meta = rec.get("metadata")
            if isinstance(rec_meta, dict):
                _scan_telemetry_dict(rec_meta, telemetry)

        rec_type = rec.get("type")
        if rec_type == "permission.asked":
            data = rec.get("data")
            pid = (data.get("id") if isinstance(data, dict) else None) or rec.get("id")
            if isinstance(pid, str) and pid:
                permission_ask_ids.add(pid)
            else:
                anonymous_permission_asks += 1
            continue

        data_field = rec.get("data")
        if isinstance(data_field, dict) and not rec_is_helper:
            _scan_telemetry_dict(data_field, telemetry)

        rows = data_field if isinstance(data_field, list) else rec.get("messages")
        if not isinstance(rows, list):
            continue

        for row in rows:
            if not isinstance(row, dict):
                continue
            row_id = row.get("id")
            row_type = row.get("type")
            # Detect PermissionListResponseDto pages emitted by `grapt run --jsonl`.
            if isinstance(row_id, str) and (
                row_id.startswith("per_")
                or (row_type is None and "action" in row and "resources" in row and "status" in row)
            ):
                permission_ask_ids.add(row_id)
                continue

            row_session = _record_session_id(row)
            row_is_helper = rec_is_helper or (
                root_session_id is not None
                and row_session is not None
                and row_session != root_session_id
            )
            row_meta = row.get("metadata")
            if not row_is_helper and isinstance(row_meta, dict):
                _scan_telemetry_dict(row_meta, telemetry)
            if row_type == "model-switched":
                if not row_is_helper:
                    _scan_telemetry_dict(row, telemetry)
                continue
            if row_type == "system":
                if not row_is_helper and isinstance(row_meta, dict) and row_meta.get("mcpUnavailable") is True:
                    notice_text = str(row.get("text") or "").lower()
                    if "stateengine" in notice_text:
                        stateengine_unavailable_notice = True
                continue
            if row_type == "assistant" and isinstance(row_id, str):
                if row_id not in assistant_order:
                    assistant_order[row_id] = next_order
                    next_order += 1
                assistants[row_id] = row
                assistant_is_root[row_id] = not row_is_helper

    def _assistant_sort_key(item: tuple[str, dict[str, Any]]) -> tuple[int, float, int]:
        msg_id, msg = item
        time_obj = msg.get("time")
        created = time_obj.get("created") if isinstance(time_obj, dict) else None
        if isinstance(created, (int, float)) and not isinstance(created, bool):
            return (0, float(created), assistant_order[msg_id])
        return (1, 0.0, assistant_order[msg_id])

    ordered_assistants = sorted(assistants.items(), key=_assistant_sort_key)

    usage_turns = 0
    cost_present = False
    inp = out = reasoning = cache_read = cache_write = 0
    initial_inp = followup_inp = 0
    cost_usd = 0.0
    tools: dict[str, tuple[str, dict[str, Any]]] = {}

    for turn_idx, (msg_id, msg) in enumerate(ordered_assistants):
        if assistant_is_root.get(msg_id, True):
            _scan_telemetry_dict(msg, telemetry)
            msg_meta = msg.get("metadata")
            if isinstance(msg_meta, dict):
                _scan_telemetry_dict(msg_meta, telemetry)

        turn_inp: int | None = None
        tokens = msg.get("tokens")
        observed = msg.get("observedUsage")
        if isinstance(tokens, dict) and _is_num_not_bool(tokens.get("input")) and _is_num_not_bool(tokens.get("output")):
            usage_turns += 1
            turn_inp = int(tokens["input"])
            inp += turn_inp
            out += int(tokens["output"])
            reasoning += int(tokens["reasoning"]) if _is_num_not_bool(tokens.get("reasoning")) else 0
            cache = tokens.get("cache") if isinstance(tokens.get("cache"), dict) else {}
            cache_read += int(cache["read"]) if _is_num_not_bool(cache.get("read")) else 0
            cache_write += int(cache["write"]) if _is_num_not_bool(cache.get("write")) else 0
        elif isinstance(observed, dict):
            fresh = observed.get("inputFresh") if _is_num_not_bool(observed.get("inputFresh")) else None
            total = observed.get("inputTotal") if _is_num_not_bool(observed.get("inputTotal")) else None
            out_val = observed.get("output") if _is_num_not_bool(observed.get("output")) else None
            reas_val = observed.get("reasoning") if _is_num_not_bool(observed.get("reasoning")) else None
            cr_val = observed.get("cacheRead") if _is_num_not_bool(observed.get("cacheRead")) else None
            cw_val = observed.get("cacheWrite") if _is_num_not_bool(observed.get("cacheWrite")) else None
            if fresh is not None:
                turn_inp = int(fresh)
            elif total is not None and cr_val is not None:
                # Derive fresh input from inclusive inputTotal only when cacheRead is actually observed;
                # if both inputFresh and cacheRead are None, do not overstate fresh input as inputTotal.
                cached = int(cr_val) + (int(cw_val) if cw_val is not None else 0)
                turn_inp = max(0, int(total) - cached)
            if turn_inp is not None and out_val is not None:
                usage_turns += 1
                inp += turn_inp
                out += int(out_val)
                reasoning += int(reas_val) if reas_val is not None else 0
                cache_read += int(cr_val) if cr_val is not None else 0
                cache_write += int(cw_val) if cw_val is not None else 0
            else:
                turn_inp = None

        if turn_inp is not None:
            if turn_idx == 0:
                initial_inp += turn_inp
            else:
                followup_inp += turn_inp

        if _is_num_not_bool(msg.get("cost")):
            cost_present = True
            cost_usd += float(msg["cost"])

        content = msg.get("content")
        if isinstance(content, list):
            for part in content:
                if not isinstance(part, dict) or part.get("type") != "tool":
                    continue
                call_id = part.get("id")
                name = part.get("name")
                state = part.get("state")
                if not isinstance(call_id, str) or not isinstance(name, str) or not isinstance(state, dict):
                    continue
                tools[call_id] = (name, state)

    usage_present = len(ordered_assistants) > 0 and usage_turns == len(ordered_assistants)

    tool_calls = len(tools)
    tool_dispatch_errors = 0
    edit_calls = 0
    failed_edit_calls = 0
    command_launches = 0
    command_continuations = 0
    command_nonzero_exits = 0
    command_timeouts = 0
    se_not_found_hits = 0
    git_missing_hits = 0
    instruction_dir_hits = 0
    tool_counts: dict[str, int] = {}
    seen_nonzero_ops: set[str] = set()
    seen_timeout_ops: set[str] = set()

    for name, state in tools.values():
        tool_counts[name] = tool_counts.get(name, 0) + 1
        status = state.get("status")
        is_error = status == "error"
        if _is_atlas_tool_name(name):
            atlas_called = True

        raw_texts, parsed_jsons, error_texts = _collect_tool_payloads(state)
        report = _find_process_report(parsed_jsons)
        is_nonzero = False
        is_timeout = False

        if name in COMMAND_LAUNCH_TOOLS:
            command_launches += 1
        elif name in COMMAND_CONTINUATION_TOOLS:
            command_continuations += 1

        if name in COMMAND_TOOLS:
            is_nonzero, is_timeout, op_id = _classify_command_outcome(
                status, state, raw_texts, parsed_jsons, error_texts
            )
            if is_nonzero:
                if op_id is None or op_id not in seen_nonzero_ops:
                    command_nonzero_exits += 1
                    if op_id is not None:
                        seen_nonzero_ops.add(op_id)
            if is_timeout:
                if op_id is None or op_id not in seen_timeout_ops:
                    command_timeouts += 1
                    if op_id is not None:
                        seen_timeout_ops.add(op_id)

        # Exclude command timeouts from tool_dispatch_errors so one-shot shell timeouts
        # do not inflate Dispatch Err relative to exec_command/write_stdin.
        if is_error and not (name in COMMAND_TOOLS and is_timeout):
            tool_dispatch_errors += 1
        if name in EDIT_TOOLS:
            edit_calls += 1
            if is_error:
                failed_edit_calls += 1

        if name in COMMAND_TOOLS and (is_nonzero or is_error):
            cmd_texts = _command_output_texts(raw_texts, report, error_texts)
            if any(_SE_NOT_FOUND_RE.search(t) for t in cmd_texts):
                se_not_found_hits += 1
            if any("not a git repository" in t.lower() for t in cmd_texts):
                git_missing_hits += 1

        if _has_instruction_dir_hit(
            name,
            raw_texts,
            parsed_jsons,
            error_texts,
            report,
            state.get("input"),
            is_error=is_error,
            is_nonzero=is_nonzero,
        ):
            instruction_dir_hits += 1

    atlas_offered = telemetry["atlas_offered"]
    atlas_source = telemetry["atlas_source"]
    if atlas_offered is None and atlas_called:
        atlas_offered = True
        atlas_source = "tool_call"
    if atlas_offered is None and stateengine_unavailable_notice:
        atlas_offered = False
        atlas_source = "mcp_unavailable_notice"

    return {
        "turns": len(ordered_assistants),
        "tool_calls": tool_calls,
        "failed_tool_calls": tool_dispatch_errors,
        "tool_dispatch_errors": tool_dispatch_errors,
        "edit_calls": edit_calls,
        "failed_edit_calls": failed_edit_calls,
        "command_launches": command_launches,
        "command_continuations": command_continuations,
        "command_nonzero_exits": command_nonzero_exits,
        "command_timeouts": command_timeouts,
        "se_not_found_hits": se_not_found_hits,
        "git_missing_hits": git_missing_hits,
        "instruction_dir_hits": instruction_dir_hits,
        "permission_asks": len(permission_ask_ids) + anonymous_permission_asks,
        "tool_counts": dict(sorted(tool_counts.items())),
        "actual_lens": telemetry["actual_lens"],
        "actual_effort": telemetry["actual_effort"],
        "atlas_offered": atlas_offered,
        "atlas_source": atlas_source,
        "mcp_tool_count": telemetry["mcp_tool_count"],
        "usage_present": usage_present,
        "input_tokens": inp,
        "initial_input_tokens": initial_inp,
        "followup_input_tokens": followup_inp,
        "output_tokens": out,
        "reasoning_tokens": reasoning,
        "cache_read_tokens": cache_read,
        "cache_write_tokens": cache_write,
        "cost_present": cost_present,
        "cost_usd": cost_usd,
    }


def read_durable_telemetry(
    service_dir: Path,
    session_id: str | None,
    *,
    fallback_latest: bool = False,
) -> dict[str, Any]:
    """Read durable `core/tool-lens`, `core/mcp-tools`, effort, and permission asks from SQLite."""
    result: dict[str, Any] = {
        "actual_lens": None,
        "actual_effort": None,
        "atlas_offered": None,
        "atlas_source": None,
        "mcp_tool_count": None,
        "permission_asks": None,
    }
    db_path = service_dir / "database.sqlite3"
    if not db_path.is_file():
        return result

    try:
        conn = sqlite3.connect(f"{db_path.resolve().as_uri()}?mode=ro", uri=True)
    except sqlite3.Error:
        return result

    try:
        tables = {
            str(row[0])
            for row in conn.execute("SELECT name FROM sqlite_master WHERE type = 'table'").fetchall()
            if row and row[0]
        }
        target_session = session_id
        if target_session is None and fallback_latest and "event" in tables:
            row = conn.execute(
                "SELECT aggregate_id FROM event WHERE aggregate_family = 'session' "
                "ORDER BY created DESC, seq DESC LIMIT 1"
            ).fetchone()
            if row and isinstance(row[0], str):
                target_session = row[0]
        if target_session is None:
            return result

        # Read durable instruction_state / instruction_blob for core/tool-lens and core/mcp-tools.
        inst_hashes: dict[str, str] = {}
        if "instruction_state" in tables:
            row = conn.execute(
                "SELECT initial_values, current_values FROM instruction_state WHERE session_id = ?",
                (target_session,),
            ).fetchone()
            if row:
                for raw_map in (row[0], row[1]):
                    if isinstance(raw_map, str):
                        try:
                            parsed_map = json.loads(raw_map)
                        except json.JSONDecodeError:
                            parsed_map = None
                        if isinstance(parsed_map, dict):
                            for k, v in parsed_map.items():
                                if isinstance(k, str) and isinstance(v, str):
                                    inst_hashes[k] = v

        def _load_blob(key: str) -> str | None:
            digest = inst_hashes.get(key)
            if digest and "instruction_blob" in tables:
                row = conn.execute(
                    "SELECT value FROM instruction_blob WHERE hash = ?",
                    (digest,),
                ).fetchone()
                if row and isinstance(row[0], str):
                    return row[0]
            if "instruction_entry" in tables:
                row = conn.execute(
                    "SELECT value FROM instruction_entry WHERE session_id = ? AND key = ? AND removed = 0",
                    (target_session, key),
                ).fetchone()
                if row and isinstance(row[0], str):
                    return row[0]
            return None

        lens_raw = _load_blob("core/tool-lens")
        if lens_raw is not None:
            result["actual_lens"] = _normalize_lens_pin(lens_raw)

        for mcp_key in ("core/mcp-tools", "core/mcp-tool-epoch"):
            mcp_raw = _load_blob(mcp_key)
            if mcp_raw is not None:
                try:
                    parsed_tools = json.loads(mcp_raw)
                except json.JSONDecodeError:
                    parsed_tools = None
                extracted = _extract_mcp_tools_list(parsed_tools)
                if extracted is not None:
                    atlas_flag, count = extracted
                    result["atlas_offered"] = atlas_flag
                    result["atlas_source"] = "durable_mcp_catalog"
                    result["mcp_tool_count"] = count
                    break

        if "event" in tables:
            row = conn.execute(
                "SELECT data FROM event "
                "WHERE aggregate_family = 'session' AND aggregate_id = ? AND type = 'session.model.selected.1' "
                "ORDER BY seq DESC LIMIT 1",
                (target_session,),
            ).fetchone()
            if row and isinstance(row[0], str):
                try:
                    payload = json.loads(row[0])
                except json.JSONDecodeError:
                    payload = None
                if isinstance(payload, dict) and isinstance(payload.get("model"), dict):
                    eff = _normalize_effort(payload["model"].get("variant"))
                    if eff is not None:
                        result["actual_effort"] = eff

            perm_rows = conn.execute(
                "SELECT data FROM event "
                "WHERE aggregate_family = 'session' AND aggregate_id = ? AND type LIKE 'permission.asked.%'",
                (target_session,),
            ).fetchall()
            if perm_rows:
                perm_ids: set[str] = set()
                anon = 0
                for (raw_data,) in perm_rows:
                    pid = None
                    if isinstance(raw_data, str):
                        try:
                            payload = json.loads(raw_data)
                        except json.JSONDecodeError:
                            payload = None
                        if isinstance(payload, dict):
                            pid = payload.get("id") or payload.get("permissionID")
                    if isinstance(pid, str) and pid:
                        perm_ids.add(pid)
                    else:
                        anon += 1
                result["permission_asks"] = len(perm_ids) + anon
    except sqlite3.Error:
        return result
    finally:
        conn.close()

    return result


def _merge_durable_telemetry(metrics: dict[str, Any], durable: dict[str, Any]) -> None:
    if metrics.get("actual_lens") is None and durable.get("actual_lens") is not None:
        metrics["actual_lens"] = durable["actual_lens"]
    if metrics.get("actual_effort") is None and durable.get("actual_effort") is not None:
        metrics["actual_effort"] = durable["actual_effort"]
    # Durable SQLite core/mcp-tools is authoritative when JSONL did not include an MCP tool count.
    if metrics.get("mcp_tool_count") is None and durable.get("mcp_tool_count") is not None:
        metrics["mcp_tool_count"] = durable["mcp_tool_count"]
        if durable.get("atlas_offered") is not None:
            metrics["atlas_offered"] = durable["atlas_offered"]
            metrics["atlas_source"] = durable.get("atlas_source") or "durable_mcp_catalog"
    elif metrics.get("atlas_offered") is None and durable.get("atlas_offered") is not None:
        metrics["atlas_offered"] = durable["atlas_offered"]
        metrics["atlas_source"] = durable.get("atlas_source") or "durable_mcp_catalog"
    durable_perms = durable.get("permission_asks")
    if _is_int_not_bool(durable_perms) and durable_perms > metrics.get("permission_asks", 0):
        metrics["permission_asks"] = durable_perms


def _chmod_private(path: Path, mode: int) -> None:
    if os.name == "posix":
        os.chmod(path, mode)


def _safe_basename(raw: Any) -> str | None:
    if not isinstance(raw, str) or not raw:
        return None
    if "/" in raw or "\\" in raw or raw in {".", ".."}:
        return None
    return raw


def _validate_no_oauth_state(src_service: Path) -> list[str]:
    """Refuse OAuth-backed profiles in durable temp clones and return referenced credential/discovery files."""
    for entry in src_service.iterdir():
        lower = entry.name.lower()
        if lower.endswith(".oauth.json") or lower.endswith(".owner"):
            raise ValueError(
                f"durable mode refuses OAuth-backed profile ({entry.name} found) because cloning "
                "single-use refresh tokens into a temp directory can invalidate your live sign-in; "
                "use a dedicated API-key benchmark profile, --live-service, or --mode ephemeral"
            )

    referenced: list[str] = []
    conn_path = src_service / "connections.json"
    if conn_path.is_file():
        data = json.loads(conn_path.read_text(encoding="utf-8"))
        entries = data.get("connections") if isinstance(data, dict) else None
        if isinstance(entries, list):
            for conn in entries:
                if not isinstance(conn, dict):
                    continue
                method = str(conn.get("method") or "").lower()
                oauth_file = conn.get("oauth_file") or conn.get("oauthFile")
                if "oauth" in method or oauth_file is not None:
                    raise ValueError(
                        "durable mode refuses OAuth-backed connections in connections.json because "
                        "temp-cloned refresh tokens can invalidate your live sign-in; "
                        "use a dedicated API-key benchmark profile, --live-service, or --mode ephemeral"
                    )
                for key in ("credential_file", "credentialFile", "discovery_file", "discoveryFile"):
                    name = _safe_basename(conn.get(key))
                    if name is not None:
                        referenced.append(name)
    return referenced


def clone_provider_profile(src_service: Path, dst_service: Path) -> None:
    """Copy a file-backed API-key service profile into a 0700 isolated temp service root.

    Copies `service.conf`, `basic.credential`, config JSON/JSONC/TOML files, and
    file-backed credential/discovery files referenced by `connections.json` (plus
    legacy `provider.credential`), setting 0700 on the directory and 0600 on
    credentials. Refuses OAuth-backed profiles so live refresh tokens are never spent.
    """
    if not src_service.is_dir():
        raise ValueError(f"service profile directory does not exist: {src_service}")
    for required in ("service.conf", "basic.credential"):
        if not (src_service / required).is_file():
            raise ValueError(
                f"durable mode requires {required} in {src_service} to start an isolated service"
            )
    referenced = _validate_no_oauth_state(src_service)

    dst_service.mkdir(parents=True, mode=0o700, exist_ok=True)
    _chmod_private(dst_service, 0o700)

    def copy_file(name: str, private: bool) -> None:
        src = src_service / name
        if src.is_file():
            dst = dst_service / name
            shutil.copy2(src, dst)
            if private:
                _chmod_private(dst, 0o600)

    copy_file("service.conf", private=False)
    copy_file("basic.credential", private=True)
    copy_file("provider.credential", private=True)

    for entry in src_service.iterdir():
        lower = entry.name.lower()
        if any(skip in lower for skip in (".sqlite", ".lock", ".sock", "wal", "shm", ".oauth.json", ".owner")):
            continue
        if entry.is_file() and entry.suffix.lower() in {".json", ".jsonc", ".toml"}:
            copy_file(entry.name, private=False)

    for name in referenced:
        copy_file(name, private=name.lower().endswith(".credential"))


def _detect_sibling_se(binary: Path) -> tuple[bool, str | None]:
    """Check for a sibling `se` (or `se.exe` on Windows) next to `binary`."""
    names = ("se.exe", "se") if os.name == "nt" else ("se",)
    parents: list[Path] = [binary.parent]
    resolved_parent = binary.resolve().parent
    if resolved_parent != binary.parent:
        parents.append(resolved_parent)

    for parent in parents:
        if not parent.is_dir():
            continue
        for name in names:
            candidate = parent / name
            if candidate.is_file() and (os.name != "posix" or os.access(candidate, os.X_OK)):
                return True, str(candidate.resolve())
    return False, None


def preflight_fixture(
    binary: Path,
    service: Path,
    tasks: list[dict[str, Any]],
    mode: str,
    *,
    live_service: bool = False,
) -> dict[str, Any]:
    """Validate service profile, check sibling `se`, and inspect task workspace fixtures.

    Fails fast if `git_expected` is True on a task whose workspace lacks `.git`,
    and explicitly labels non-Git workspace templates as `"non_git_fixture"` so
    benchmark reports disclose them honestly.
    """
    binary_path = Path(binary)
    service_path = Path(service)

    if mode not in {"durable", "ephemeral"}:
        raise ValueError(f"unsupported mode: {mode!r}")
    if live_service and mode != "durable":
        raise ValueError("--live-service requires --mode durable")

    if mode == "durable" and not live_service:
        with tempfile.TemporaryDirectory(prefix="grapt-ab-preflight-") as tmp:
            clone_provider_profile(service_path, Path(tmp) / "service")
    else:
        if not service_path.is_dir():
            raise ValueError(f"service profile directory does not exist: {service_path}")

    bundled_se_present, bundled_se_path = _detect_sibling_se(binary_path)

    task_entries: list[dict[str, Any]] = []
    non_git_tasks: list[str] = []
    instruction_dir_tasks: list[str] = []

    for task in tasks:
        if not isinstance(task, dict) or "id" not in task:
            raise ValueError("each manifest task entry must be an object with an 'id'")
        task_id = str(task["id"])
        git_expected = task.get("git_expected")
        if git_expected is not None and not isinstance(git_expected, bool):
            raise ValueError(f"task {task_id!r} field 'git_expected' must be a boolean")

        template_dir = task.get("workspace")
        instruction_files: list[str] = []
        instruction_dirs: list[str] = []

        if template_dir:
            ws_path = Path(template_dir).resolve()
            if not ws_path.is_dir():
                raise ValueError(f"task {task_id!r} workspace directory does not exist: {ws_path}")
            has_git = (ws_path / ".git").exists()
            workspace_kind = "git_repo" if has_git else "non_git_fixture"
            for name in INSTRUCTION_FILENAMES:
                candidate = ws_path / name
                if candidate.is_dir():
                    instruction_dirs.append(name)
                elif candidate.is_file():
                    instruction_files.append(name)
        else:
            has_git = False
            workspace_kind = "ephemeral_empty"

        if git_expected is True and not has_git:
            location = str(template_dir) if template_dir else "ephemeral_empty"
            raise ValueError(
                f"task {task_id!r} declares git_expected=true, but workspace lacks .git ({location})"
            )

        if workspace_kind == "non_git_fixture":
            non_git_tasks.append(task_id)
        if instruction_dirs:
            instruction_dir_tasks.append(task_id)

        task_entries.append(
            {
                "id": task_id,
                "workspace": str(Path(template_dir).resolve()) if template_dir else None,
                "workspace_kind": workspace_kind,
                "has_git": has_git,
                "git_expected": git_expected,
                "instruction_files": instruction_files,
                "instruction_dirs": instruction_dirs,
            }
        )

    return {
        "binary": str(binary_path.resolve()) if binary_path.exists() else str(binary_path),
        "service": str(service_path.resolve()),
        "mode": mode,
        "live_service": live_service,
        "bundled_se_present": bundled_se_present,
        "bundled_se_path": bundled_se_path,
        "tasks": task_entries,
        "non_git_tasks": non_git_tasks,
        "instruction_dir_tasks": instruction_dir_tasks,
    }


def _task_result_from_metrics(
    *,
    arm: str,
    task_id: str,
    repeat: int,
    passed: bool,
    exit_code: int,
    verify_code: int,
    wall_ms: int,
    metrics: dict[str, Any],
    error: str | None,
) -> TaskResult:
    return TaskResult(
        arm=arm,
        task_id=task_id,
        repeat=repeat,
        passed=passed,
        exit_code=exit_code,
        verify_code=verify_code,
        wall_ms=wall_ms,
        turns=metrics["turns"],
        tool_calls=metrics["tool_calls"],
        failed_tool_calls=metrics["failed_tool_calls"],
        edit_calls=metrics["edit_calls"],
        failed_edit_calls=metrics["failed_edit_calls"],
        usage_present=metrics["usage_present"],
        input_tokens=metrics["input_tokens"],
        output_tokens=metrics["output_tokens"],
        reasoning_tokens=metrics["reasoning_tokens"],
        cache_read_tokens=metrics["cache_read_tokens"],
        cache_write_tokens=metrics["cache_write_tokens"],
        cost_present=metrics["cost_present"],
        cost_usd=metrics["cost_usd"],
        error=error,
        actual_lens=metrics["actual_lens"],
        actual_effort=metrics["actual_effort"],
        atlas_offered=metrics["atlas_offered"],
        atlas_source=metrics["atlas_source"],
        mcp_tool_count=metrics["mcp_tool_count"],
        initial_input_tokens=metrics["initial_input_tokens"],
        followup_input_tokens=metrics["followup_input_tokens"],
        tool_counts=metrics["tool_counts"],
        tool_dispatch_errors=metrics["tool_dispatch_errors"],
        command_launches=metrics["command_launches"],
        command_continuations=metrics["command_continuations"],
        command_nonzero_exits=metrics["command_nonzero_exits"],
        command_timeouts=metrics["command_timeouts"],
        se_not_found_hits=metrics["se_not_found_hits"],
        git_missing_hits=metrics["git_missing_hits"],
        instruction_dir_hits=metrics["instruction_dir_hits"],
        permission_asks=metrics["permission_asks"],
    )


def run_task(
    binary: Path,
    service_root: Path,
    model: str,
    arm: str,
    task: dict[str, Any],
    repeat: int,
    mode: str,
    approval: str,
    timeout_s: int,
    *,
    reasoning_effort: str | None = None,
    live_service: bool = False,
) -> TaskResult:
    task_id = str(task["id"])
    prompt = str(task["prompt"])
    setup_cmd = task.get("setup_cmd")
    verify_cmd = task.get("verify_cmd")
    template_dir = task.get("workspace")

    with tempfile.TemporaryDirectory(prefix=f"grapt-ab-{arm}-{task_id}-r{repeat}-") as tmp:
        tmp_path = Path(tmp)
        work = tmp_path / "work"
        if template_dir:
            shutil.copytree(Path(template_dir).resolve(), work)
        else:
            work.mkdir(parents=True, exist_ok=True)
        if setup_cmd:
            setup = subprocess.run(setup_cmd, shell=True, cwd=work, capture_output=True, text=True, check=False)
            if setup.returncode != 0:
                return TaskResult(
                    arm=arm,
                    task_id=task_id,
                    repeat=repeat,
                    passed=False,
                    exit_code=-1,
                    verify_code=-1,
                    wall_ms=0,
                    turns=0,
                    tool_calls=0,
                    failed_tool_calls=0,
                    edit_calls=0,
                    failed_edit_calls=0,
                    usage_present=False,
                    input_tokens=0,
                    output_tokens=0,
                    reasoning_tokens=0,
                    cache_read_tokens=0,
                    cache_write_tokens=0,
                    cost_present=False,
                    cost_usd=0.0,
                    error=f"setup_cmd failed ({setup.returncode}): {setup.stderr.strip()[:300]}",
                )

        env = os.environ.copy()
        cmd = [str(binary), "run", "--embedded", "--product", str(binary), "--model", model, "--jsonl"]
        if reasoning_effort:
            cmd.extend(["--reasoning-effort", reasoning_effort])
        if approval == "auto":
            cmd.append("--auto")

        active_service: Path | None = None
        if mode == "ephemeral":
            cmd.extend(["--ephemeral", "--service", str(service_root), "--tool-lens", arm])
        elif live_service:
            active_service = service_root
            env["GRAPT_TOOL_LENS"] = arm
            cmd.extend(["--new", "--service", str(service_root)])
        else:
            isolated_svc = tmp_path / "service"
            clone_provider_profile(service_root, isolated_svc)
            active_service = isolated_svc
            env["GRAPT_TOOL_LENS"] = arm
            cmd.extend(["--new", "--service", str(isolated_svc)])
        cmd.extend(["--prompt", prompt])

        started = time.monotonic()
        try:
            proc = subprocess.run(
                cmd,
                cwd=work,
                env=env,
                capture_output=True,
                text=True,
                timeout=timeout_s,
                check=False,
            )
        except subprocess.TimeoutExpired as exc:
            wall_ms = int((time.monotonic() - started) * 1000)
            partial = (
                exc.stdout.decode("utf-8", errors="replace")
                if isinstance(exc.stdout, bytes)
                else (exc.stdout or "")
            )
            partial_records = decode_json_stream_prefix(partial)
            metrics = extract_metrics(partial_records)
            if active_service is not None:
                durable = read_durable_telemetry(
                    active_service,
                    _extract_session_id(partial_records),
                    fallback_latest=not live_service,
                )
                _merge_durable_telemetry(metrics, durable)
            return _task_result_from_metrics(
                arm=arm,
                task_id=task_id,
                repeat=repeat,
                passed=False,
                exit_code=-1,
                verify_code=-1,
                wall_ms=wall_ms,
                metrics=metrics,
                error=f"timed out after {timeout_s}s",
            )
        wall_ms = int((time.monotonic() - started) * 1000)

        err_msg: str | None = None
        records: list[dict[str, Any]] = []
        stdout = proc.stdout.strip()
        if stdout:
            try:
                records = decode_json_stream(stdout)
            except json.JSONDecodeError as exc:
                err_msg = f"invalid JSON output: {exc}"
        if proc.returncode != 0 and err_msg is None:
            err_msg = proc.stderr.strip()[:400] or f"exit {proc.returncode}"

        metrics = extract_metrics(records)
        if active_service is not None:
            durable = read_durable_telemetry(
                active_service,
                _extract_session_id(records),
                fallback_latest=not live_service,
            )
            _merge_durable_telemetry(metrics, durable)

        verify_code = 0 if not verify_cmd else -1
        if proc.returncode == 0 and verify_cmd:
            v = subprocess.run(verify_cmd, shell=True, cwd=work, capture_output=True, check=False)
            verify_code = v.returncode
        passed = proc.returncode == 0 and verify_code == 0 and err_msg is None
        return _task_result_from_metrics(
            arm=arm,
            task_id=task_id,
            repeat=repeat,
            passed=passed,
            exit_code=proc.returncode,
            verify_code=verify_code,
            wall_ms=wall_ms,
            metrics=metrics,
            error=err_msg,
        )


def pct(num: int, den: int) -> str:
    return f"{(100.0 * num / den):.1f}%" if den > 0 else "n/a"


def arm_summary_metrics(arm: str, results: list[TaskResult]) -> dict[str, Any]:
    rows = [r for r in results if r.arm == arm]
    total = len(rows)
    passed = sum(1 for r in rows if r.passed)
    turns = sum(r.turns for r in rows)
    wall_s = sum(r.wall_ms for r in rows) / 1000.0
    tc = sum(r.tool_calls for r in rows)
    ftc = sum(r.failed_tool_calls for r in rows)
    dispatch_err = sum(
        r.tool_dispatch_errors if r.tool_dispatch_errors is not None else r.failed_tool_calls
        for r in rows
    )
    ec = sum(r.edit_calls for r in rows)
    fec = sum(r.failed_edit_calls for r in rows)
    cmd_launches = sum(r.command_launches for r in rows)
    cmd_continuations = sum(r.command_continuations for r in rows)
    cmd_nz = sum(r.command_nonzero_exits for r in rows)
    cmd_to = sum(r.command_timeouts for r in rows)
    se_hits = sum(r.se_not_found_hits for r in rows)
    git_hits = sum(r.git_missing_hits for r in rows)
    dir_hits = sum(r.instruction_dir_hits for r in rows)
    perm_asks = sum(r.permission_asks for r in rows)

    usage_rows = sum(1 for r in rows if r.usage_present)
    cost_rows = sum(1 for r in rows if r.cost_present)
    usage_complete = total > 0 and usage_rows == total
    cost_complete = total > 0 and cost_rows == total
    inp = sum(r.input_tokens for r in rows)
    init_inp = sum(r.initial_input_tokens for r in rows)
    fol_inp = sum(r.followup_input_tokens for r in rows)
    out = sum(r.output_tokens for r in rows)
    reas = sum(r.reasoning_tokens for r in rows)
    cr = sum(r.cache_read_tokens for r in rows)
    cw = sum(r.cache_write_tokens for r in rows)
    # Grapt's tokens.output already includes reasoning tokens (pricing.rs: includes-reasoning),
    # so reasoning_tokens is reported separately and not added a second time.
    total_tokens = inp + out + cr + cw
    cost = sum(r.cost_usd for r in rows)
    cost_per_solve = (cost / passed) if (cost_complete and passed > 0) else None
    tokens_per_solve = (total_tokens / passed) if (usage_complete and passed > 0) else None

    lenses = sorted({r.actual_lens for r in rows if r.actual_lens})
    efforts = sorted({r.actual_effort for r in rows if r.actual_effort})
    atlas_observed = sum(1 for r in rows if r.atlas_offered is not None)
    atlas_yes = sum(1 for r in rows if r.atlas_offered is True)
    atlas_sources = sorted({r.atlas_source for r in rows if r.atlas_source})
    atlas_flag: bool | None = None
    if atlas_observed > 0 and atlas_observed == total:
        if atlas_yes == total:
            atlas_flag = True
        elif atlas_yes == 0:
            atlas_flag = False
    mcp_counts = sorted({r.mcp_tool_count for r in rows if r.mcp_tool_count is not None})
    agg_tool_counts: dict[str, int] = {}
    for r in rows:
        for tname, cnt in r.tool_counts.items():
            agg_tool_counts[tname] = agg_tool_counts.get(tname, 0) + cnt

    return {
        "arm": arm,
        "passed": passed,
        "total": total,
        "turns": turns,
        "wall_s": wall_s,
        "tool_calls": tc,
        "failed_tool_calls": ftc,
        "tool_dispatch_errors": dispatch_err,
        "edit_calls": ec,
        "failed_edit_calls": fec,
        "command_launches": cmd_launches,
        "command_continuations": cmd_continuations,
        "command_nonzero_exits": cmd_nz,
        "command_timeouts": cmd_to,
        "se_not_found_hits": se_hits,
        "git_missing_hits": git_hits,
        "instruction_dir_hits": dir_hits,
        "permission_asks": perm_asks,
        "actual_lens": lenses[0] if len(lenses) == 1 else None,
        "actual_lenses": lenses,
        "actual_effort": efforts[0] if len(efforts) == 1 else None,
        "actual_efforts": efforts,
        "atlas_offered": atlas_flag,
        "atlas_offered_runs": atlas_yes,
        "atlas_observed_runs": atlas_observed,
        "atlas_sources": atlas_sources,
        "mcp_tool_count": mcp_counts[0] if len(mcp_counts) == 1 else None,
        "mcp_tool_counts": mcp_counts,
        "tool_counts": dict(sorted(agg_tool_counts.items())),
        "usage_present": usage_complete,
        "usage_rows": usage_rows,
        "input_tokens": inp,
        "initial_input_tokens": init_inp,
        "followup_input_tokens": fol_inp,
        "output_tokens": out,
        "reasoning_tokens": reas,
        "cache_read_tokens": cr,
        "cache_write_tokens": cw,
        "total_tokens": total_tokens,
        "tokens_per_solve": tokens_per_solve,
        "cost_present": cost_complete,
        "cost_rows": cost_rows,
        "cost_usd": cost,
        "cost_per_solve": cost_per_solve,
    }


def _format_environment_header(
    arms: list[str],
    results: list[TaskResult],
    arm_metrics: list[dict[str, Any]],
    *,
    model: str | None = None,
    mode: str | None = None,
    reasoning_effort: str | None = None,
    preflight: dict[str, Any] | None = None,
) -> list[str]:
    resolved_mode = mode or (preflight.get("mode") if preflight else None)
    if resolved_mode == "durable" and preflight is not None:
        mode_desc = "durable (live-service)" if preflight.get("live_service") else "durable (isolated)"
    else:
        mode_desc = resolved_mode or "n/a"

    observed_efforts = sorted({r.actual_effort for r in results if r.actual_effort})
    req_effort_s = f"`{reasoning_effort}`" if reasoning_effort else "default"
    obs_effort_s = ", ".join(f"`{e}`" for e in observed_efforts) if observed_efforts else "unobserved"

    lens_parts: list[str] = []
    for m in arm_metrics:
        pins = m["actual_lenses"]
        pin_s = ", ".join(f"`{p}`" for p in pins) if pins else "unobserved"
        lens_parts.append(f"`{m['arm']}`={pin_s}")

    if preflight is not None:
        se_flag = "true" if preflight.get("bundled_se_present") else "false"
        se_path = preflight.get("bundled_se_path")
        se_s = f"`bundled_se_present={se_flag}`" + (f" (`{se_path}`)" if se_path else "")
    else:
        se_s = "`bundled_se_present=unobserved`"

    total_runs = len(results)
    atlas_observed = sum(1 for r in results if r.atlas_offered is not None)
    atlas_yes = sum(1 for r in results if r.atlas_offered is True)
    atlas_sources = sorted({r.atlas_source for r in results if r.atlas_source})
    mcp_counts = sorted({r.mcp_tool_count for r in results if r.mcp_tool_count is not None})
    if atlas_observed > 0:
        atlas_s = f"`atlas_offered={atlas_yes}/{atlas_observed}`"
        if atlas_observed < total_runs:
            atlas_s += f" ({atlas_observed}/{total_runs} observed)"
    else:
        atlas_s = f"`atlas_offered=unobserved` (0/{total_runs} runs)"
    if mcp_counts:
        mcp_val = str(mcp_counts[0]) if len(mcp_counts) == 1 else f"{mcp_counts[0]}..{mcp_counts[-1]}"
        atlas_s += f", `mcp_tool_count={mcp_val}`"
    if "durable_mcp_catalog" in atlas_sources:
        atlas_s += " (from durable `core/mcp-tools` discovery catalog; subject to downstream permission/collision/text-only filtering)"

    if preflight is not None:
        non_git = preflight.get("non_git_tasks") or []
        if non_git:
            fixture_s = f"`non_git_fixture` ({len(non_git)}): " + ", ".join(f"`{t}`" for t in non_git)
        else:
            fixture_s = "no `non_git_fixture` tasks"
        dir_tasks = preflight.get("instruction_dir_tasks") or []
        if dir_tasks:
            fixture_s += "; instruction dirs in template: " + ", ".join(f"`{t}`" for t in dir_tasks)
    else:
        fixture_s = "unobserved (no preflight)"

    perm_total = sum(r.permission_asks for r in results)
    perm_suffix = f" | **Permission Asks**: {perm_total}" if perm_total > 0 else ""

    return [
        "### Environment & Preflight",
        f"- **Model**: `{model or 'n/a'}` | **Mode**: `{mode_desc}` | **Effort**: requested {req_effort_s}, observed {obs_effort_s}",
        f"- **Observed Lens Pins**: {'; '.join(lens_parts) if lens_parts else 'n/a'}",
        f"- **StateEngine / Atlas**: {se_s} | {atlas_s}{perm_suffix}",
        f"- **Fixtures**: {fixture_s}",
        "",
    ]


def summarize(
    arms: list[str],
    results: list[TaskResult],
    *,
    model: str | None = None,
    mode: str | None = None,
    reasoning_effort: str | None = None,
    preflight: dict[str, Any] | None = None,
) -> str:
    arm_metrics = [arm_summary_metrics(arm, results) for arm in arms]
    lines = _format_environment_header(
        arms,
        results,
        arm_metrics,
        model=model,
        mode=mode,
        reasoning_effort=reasoning_effort,
        preflight=preflight,
    )
    lines.extend(
        [
            "| Arm | Pass | Turns | Wall (s) | Dispatch Err | Edit Retry | Cmd (NZ/TO) | Fresh In (1st/Fol) | Tok/Solve | Cache Hit | Env Hits (se/git/dir) | $/Solve |",
            "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
        ]
    )
    for m in arm_metrics:
        partial_u = m["usage_rows"] > 0 and not m["usage_present"]
        partial_c = m["cost_rows"] > 0 and not m["cost_present"]
        tps = (
            f"{m['tokens_per_solve']:.0f}"
            if m["tokens_per_solve"] is not None
            else (f"n/a ({m['usage_rows']}/{m['total']})" if partial_u else "n/a")
        )
        fresh_in = (
            f"{m['initial_input_tokens']}/{m['followup_input_tokens']}"
            if m["usage_present"]
            else (f"n/a ({m['usage_rows']}/{m['total']})" if partial_u else "n/a")
        )
        hit = (
            pct(
                m["cache_read_tokens"],
                m["input_tokens"] + m["cache_read_tokens"] + m["cache_write_tokens"],
            )
            if m["usage_present"]
            else "n/a"
        )
        cps = (
            f"{m['cost_per_solve']:.4f}"
            if m["cost_per_solve"] is not None
            else (f"n/a ({m['cost_rows']}/{m['total']})" if partial_c else "n/a")
        )
        cmd_count = (
            f"{m['command_launches']}+{m['command_continuations']}"
            if m["command_continuations"] > 0
            else f"{m['command_launches']}"
        )
        cmd_col = f"{cmd_count} ({m['command_nonzero_exits']}/{m['command_timeouts']})"
        env_hits = f"{m['se_not_found_hits']}/{m['git_missing_hits']}/{m['instruction_dir_hits']}"
        lines.append(
            f"| `{m['arm']}` | {m['passed']}/{m['total']} | {m['turns']} | {m['wall_s']:.1f} | "
            f"{m['tool_dispatch_errors']} ({pct(m['tool_dispatch_errors'], m['tool_calls'])}) | "
            f"{pct(m['failed_edit_calls'], m['edit_calls'])} | {cmd_col} | {fresh_in} | "
            f"{tps} | {hit} | {env_hits} | {cps} |"
        )
    return "\n".join(lines)


def self_test() -> int:
    """Verify JSON stream decoding, telemetry extraction, preflight, and honest reporting."""
    # 1. Core assistant deduplication, fresh input split, and dispatch error vs command outcome.
    sample = (
        '{"session":"ses_1","message":"msg_u1"}{"data":[{"type":"assistant","id":"msg_a1",'
        '"time":{"created":1000.0,"completed":1100.0},'
        '"model":{"providerID":"openai","id":"gpt-5.4","variant":"medium"},'
        '"cost":0.0125,"tokens":{"input":1000,"output":200,"reasoning":50,"cache":{"read":4000,"write":500}},'
        '"content":[{"type":"tool","id":"call_1","name":"apply_patch","state":{"status":"error","error":{"type":"validation","message":"patch failed"}}},'
        '{"type":"tool","id":"call_2","name":"apply_patch","state":{"status":"completed"}}]}]}\n'
        '{"type":"session.messages.upsert","data":[{"type":"assistant","id":"msg_a1",'
        '"time":{"created":1000.0,"completed":1150.0},'
        '"model":{"providerID":"openai","id":"gpt-5.4","variant":"medium"},'
        '"cost":0.015,"tokens":{"input":1200,"output":250,"reasoning":50,"cache":{"read":4000,"write":500}},'
        '"content":[{"type":"tool","id":"call_1","name":"apply_patch","state":{"status":"error","error":{"type":"validation","message":"patch failed"}}},'
        '{"type":"tool","id":"call_2","name":"apply_patch","state":{"status":"completed"}}]},'
        '{"type":"assistant","id":"msg_a2","time":{"created":2000.0,"completed":2100.0},'
        '"model":{"providerID":"openai","id":"gpt-5.4","variant":"medium"},"cost":0.005,'
        '"tokens":{"input":300,"output":100,"reasoning":0,"cache":{"read":5000,"write":0}},'
        '"content":[{"type":"tool","id":"call_3","name":"exec_command","state":{"status":"completed",'
        '"content":[{"type":"text","text":"{\\"status\\":\\"exited\\",\\"exit_code\\":0,\\"output\\":\\"ok\\"}"}]}}]}]}\n'
    )
    records = decode_json_stream(sample)
    assert len(records) == 3, f"expected 3 records, got {len(records)}"
    m = extract_metrics(records)
    assert m["turns"] == 2, m
    assert m["input_tokens"] == 1500 and m["initial_input_tokens"] == 1200 and m["followup_input_tokens"] == 300, m
    assert m["output_tokens"] == 350 and m["reasoning_tokens"] == 50, m
    assert m["cache_read_tokens"] == 9000 and m["cache_write_tokens"] == 500, m
    assert abs(m["cost_usd"] - 0.02) < 1e-9, m
    assert m["tool_calls"] == 3 and m["failed_tool_calls"] == 1 and m["tool_dispatch_errors"] == 1, m
    assert m["edit_calls"] == 2 and m["failed_edit_calls"] == 1, m
    assert m["command_launches"] == 1 and m["command_continuations"] == 0, m
    assert m["command_nonzero_exits"] == 0 and m["command_timeouts"] == 0, m
    assert m["actual_effort"] == "medium", m
    assert m["tool_counts"] == {"apply_patch": 2, "exec_command": 1}, m

    # 2. Newest-first message page ordering still splits initial vs follow-up fresh input properly.
    newest_first = extract_metrics(
        [
            {
                "data": [
                    {
                        "type": "assistant",
                        "id": "msg_turn2",
                        "time": {"created": 2000.0},
                        "tokens": {"input": 400, "output": 50, "reasoning": 0, "cache": {"read": 1000, "write": 0}},
                        "content": [],
                    },
                    {
                        "type": "assistant",
                        "id": "msg_turn1",
                        "time": {"created": 1000.0},
                        "tokens": {"input": 1100, "output": 80, "reasoning": 0, "cache": {"read": 0, "write": 0}},
                        "content": [],
                    },
                ]
            }
        ]
    )
    assert newest_first["initial_input_tokens"] == 1100 and newest_first["followup_input_tokens"] == 400, newest_first

    # 3. Distinguish dispatch error vs nonzero exit (incl. expected failing TDD test) vs timeout + env friction.
    outcome_records = [
        {
            "type": "permission.asked",
            "id": "evt_perm_1",
            "data": {"id": "per_1", "sessionID": "ses_out"},
        },
        {
            # PermissionListResponseDto page containing same per_1 plus per_2 (dedupes per_1).
            "data": [
                {"id": "per_1", "sessionID": "ses_out", "action": "fs.modify", "resources": ["a.py"], "status": "approved"},
                {"id": "per_2", "sessionID": "ses_out", "action": "shell.exec", "resources": ["pytest"], "status": "pending"},
            ],
            "hasMore": False,
        },
        {
            "data": [
                {
                    "type": "assistant",
                    "id": "msg_out_1",
                    "time": {"created": 100.0},
                    "model": {"providerID": "openai", "id": "gpt-5.4", "variant": "high"},
                    "metadata": {
                        "actual_lens": "openai-shell@1+sh auto:openai",
                        "mcp_tools": [{"name": "stateengine_atlas"}, {"name": "docs_lookup"}],
                    },
                    "tokens": {"input": 900, "output": 100, "reasoning": 20, "cache": {"read": 0, "write": 0}},
                    "content": [
                        # Expected failing TDD test via exec_command: nonzero exit, NOT a dispatch error!
                        {
                            "type": "tool",
                            "id": "c_tdd_exec",
                            "name": "exec_command",
                            "state": {
                                "status": "completed",
                                "input": {"cmd": "pytest -q"},
                                "content": [
                                    {
                                        "type": "text",
                                        "text": json.dumps(
                                            {
                                                "status": "exited",
                                                "exit_code": 1,
                                                "output": "1 failed in 0.12s (test_timeout_guard failed)",
                                            }
                                        ),
                                    }
                                ],
                            },
                        },
                        # Expected failing test via one-shot shell with hook annotations footer.
                        {
                            "type": "tool",
                            "id": "c_tdd_shell",
                            "name": "shell",
                            "state": {
                                "status": "completed",
                                "input": {"command": "cargo test"},
                                "content": [
                                    {
                                        "type": "text",
                                        "text": (
                                            "test result: FAILED. 1 failed\n\n"
                                            "Command exited with code 101.\n\n"
                                            "[Lifecycle hook annotations]\n[\"note\"]"
                                        ),
                                    }
                                ],
                            },
                        },
                        # Completed write_stdin reporting terminal timeout.
                        {
                            "type": "tool",
                            "id": "c_stdin_to",
                            "name": "write_stdin",
                            "state": {
                                "status": "completed",
                                "input": {"session_id": "op_1", "chars": ""},
                                "content": [
                                    {
                                        "type": "text",
                                        "text": json.dumps({"status": "timed_out", "done": True, "output": ""}),
                                    }
                                ],
                            },
                        },
                        # Error one-shot shell timeout -> counts as command timeout, NOT tool_dispatch_errors!
                        {
                            "type": "tool",
                            "id": "c_shell_err_to",
                            "name": "shell",
                            "state": {
                                "status": "error",
                                "input": {"command": "sleep 999"},
                                "error": {
                                    "type": "tool.execution",
                                    "message": "shell timed out after 5000 ms",
                                },
                            },
                        },
                        # Genuine read directory refusal matching Grapt's real error shape.
                        {
                            "type": "tool",
                            "id": "c_dispatch_err",
                            "name": "read",
                            "state": {
                                "status": "error",
                                "input": {"path": "AGENTS.md"},
                                "error": {
                                    "type": "tool.execution",
                                    "message": "read refuses directory AGENTS.md; use list",
                                },
                            },
                        },
                        # Environment friction: se not found + not a git repository + ls directory AGENTS.override.md.
                        {
                            "type": "tool",
                            "id": "c_env_hits",
                            "name": "exec_command",
                            "state": {
                                "status": "completed",
                                "input": {"cmd": "se status; git status; ls -la"},
                                "content": [
                                    {
                                        "type": "text",
                                        "text": json.dumps(
                                            {
                                                "status": "exited",
                                                "exit_code": 127,
                                                "output": (
                                                    "bash: se: command not found\n"
                                                    "fatal: not a git repository (or any of the parent directories): .git\n"
                                                    "drwxr-xr-x 2 user user 4096 Dec 28 10:00 AGENTS.override.md\n"
                                                ),
                                            }
                                        ),
                                    }
                                ],
                            },
                        },
                        # Environment friction via list JSON reporting CLAUDE.md as directory.
                        {
                            "type": "tool",
                            "id": "c_list_dir",
                            "name": "list",
                            "state": {
                                "status": "completed",
                                "input": {"path": "."},
                                "content": [
                                    {
                                        "type": "text",
                                        "text": json.dumps(
                                            {
                                                "entries": [
                                                    {"path": "CLAUDE.md", "kind": "directory"},
                                                    {"path": "AGENTS.md", "kind": "file"},
                                                ]
                                            }
                                        ),
                                    }
                                ],
                            },
                        },
                        # Normal read of AGENTS.md mentioning "is a directory" in prose must NOT false-positive.
                        {
                            "type": "tool",
                            "id": "c_read_prose",
                            "name": "read",
                            "state": {
                                "status": "completed",
                                "input": {"path": "AGENTS.md"},
                                "content": [{"type": "text", "text": "src/ is a directory of modules.\n"}],
                            },
                        },
                        # Windows-style se not recognized hit.
                        {
                            "type": "tool",
                            "id": "c_win_se",
                            "name": "run_shell_command",
                            "state": {
                                "status": "completed",
                                "input": {"command": "se atlas foo"},
                                "content": [
                                    {
                                        "type": "text",
                                        "text": "'se' is not recognized as an internal or external command\nExit code: 1",
                                    }
                                ],
                            },
                        },
                    ],
                }
            ]
        },
    ]
    om = extract_metrics(outcome_records)
    assert om["tool_calls"] == 9, om
    # Shell timeout is NOT counted as tool_dispatch_errors (only c_dispatch_err counts).
    assert om["tool_dispatch_errors"] == 1 and om["failed_tool_calls"] == 1, om
    assert om["command_launches"] == 5 and om["command_continuations"] == 1, om
    assert om["command_nonzero_exits"] == 4, om  # c_tdd_exec(1), c_tdd_shell(101), c_env_hits(127), c_win_se(1)
    assert om["command_timeouts"] == 2, om  # c_stdin_to + c_shell_err_to (NOT c_tdd_exec!)
    assert om["se_not_found_hits"] == 2, om  # c_env_hits + c_win_se
    assert om["git_missing_hits"] == 1, om  # c_env_hits
    assert om["instruction_dir_hits"] == 3, om  # c_dispatch_err + c_env_hits + c_list_dir (NOT c_read_prose!)
    assert om["permission_asks"] == 2, om  # per_1 (deduped) + per_2
    assert om["actual_lens"] == "openai-shell@1+sh", om
    assert om["actual_effort"] == "high", om
    assert om["atlas_offered"] is True and om["mcp_tool_count"] == 2, om

    # 3b. Dedicated shell-timeout isolation, authoritative ProcessReport, op-ID dedup, signal kill,
    #     strict env-friction scoping, hook-annotation spoofing, and Google edit tool coverage.
    shell_timeout_only = extract_metrics(
        [
            {
                "data": [
                    {
                        "type": "assistant",
                        "id": "m_sto",
                        "tokens": {"input": 100, "output": 10, "reasoning": 0, "cache": {"read": 0, "write": 0}},
                        "content": [
                            {
                                "type": "tool",
                                "id": "c_sto",
                                "name": "shell",
                                "state": {
                                    "status": "error",
                                    "input": {"command": "sleep 60"},
                                    "error": {"type": "tool.execution", "message": "shell timed out after 5000 ms"},
                                },
                            }
                        ],
                    }
                ]
            }
        ]
    )
    assert shell_timeout_only["tool_dispatch_errors"] == 0 and shell_timeout_only["command_timeouts"] == 1, shell_timeout_only

    edge_cases = extract_metrics(
        [
            {
                "data": [
                    {
                        "type": "assistant",
                        "id": "m_edge",
                        "tokens": {"input": 200, "output": 50, "reasoning": 0, "cache": {"read": 0, "write": 0}},
                        "content": [
                            # Succeeded ProcessReport whose output mentions timeout/exit/se/git AND whose
                            # metadata carries timed_out=True MUST NOT override the ProcessReport's exited status.
                            {
                                "type": "tool",
                                "id": "e_ok_proc",
                                "name": "exec_command",
                                "state": {
                                    "status": "completed",
                                    "metadata": {"timed_out": True, "status": "timed_out"},
                                    "input": {"cmd": "rg 'not a git repository' docs/"},
                                    "content": [
                                        {
                                            "type": "text",
                                            "text": json.dumps(
                                                {
                                                    "session_id": "op_ok",
                                                    "status": "exited",
                                                    "exit_code": 0,
                                                    "output": (
                                                        "command timed out\nExit code: 1\n"
                                                        "se: command not found\nfatal: not a git repository\n"
                                                        "AGENTS.md: Is a directory\n"
                                                    ),
                                                }
                                            ),
                                        }
                                    ],
                                },
                            },
                            # Succeeded one-shot shell mentioning timeout in stdout AND metadata -> NOT timeout.
                            {
                                "type": "tool",
                                "id": "e_ok_shell",
                                "name": "shell",
                                "state": {
                                    "status": "completed",
                                    "metadata": {"timed_out": True, "status": "timed_out"},
                                    "input": {"command": "cat test.rs"},
                                    "content": [
                                        {
                                            "type": "text",
                                            "text": "assert!(msg.contains(\"shell timed out after 500 ms\"));\n\nCommand exited with code 0.",
                                        }
                                    ],
                                },
                            },
                            # Signal-killed one-shot shell with valid trailing hook annotations -> nonzero exit.
                            {
                                "type": "tool",
                                "id": "e_sig_shell",
                                "name": "shell",
                                "state": {
                                    "status": "completed",
                                    "input": {"command": "kill -9 $$"},
                                    "content": [
                                        {
                                            "type": "text",
                                            "text": (
                                                "Exit code: 0\n"
                                                "Command terminated by signal (signal: 9 (SIGKILL)).\n\n"
                                                "[Lifecycle hook annotations]\n[\"post-hook\"]\n"
                                            ),
                                        }
                                    ],
                                },
                            },
                            # Spoofed mid-stdout hook annotations cannot mask closing Command exited with code 1.
                            {
                                "type": "tool",
                                "id": "e_spoof_hook",
                                "name": "shell",
                                "state": {
                                    "status": "completed",
                                    "input": {"command": "echo spoof; exit 1"},
                                    "content": [
                                        {
                                            "type": "text",
                                            "text": (
                                                "Exit code: 0\n\n[Lifecycle hook annotations]\n[\"spoof\"]\n"
                                                "Command exited with code 1.\n"
                                            ),
                                        }
                                    ],
                                },
                            },
                            # Malformed trailing hook annotations must not be stripped to reveal fake Exit code: 1.
                            {
                                "type": "tool",
                                "id": "e_bad_hook",
                                "name": "shell",
                                "state": {
                                    "status": "completed",
                                    "input": {"command": "echo bad"},
                                    "content": [
                                        {
                                            "type": "text",
                                            "text": "Exit code: 1\n\n[Lifecycle hook annotations]\nnot json\n",
                                        }
                                    ],
                                },
                            },
                            # Op-ID dedup: exec_command + write_stdin polling the SAME op_dup_nz count as ONE nonzero exit.
                            {
                                "type": "tool",
                                "id": "e_op_nz_1",
                                "name": "exec_command",
                                "state": {
                                    "status": "completed",
                                    "content": [
                                        {
                                            "type": "text",
                                            "text": json.dumps({"session_id": "op_dup_nz", "status": "exited", "exit_code": 2, "output": "fail"}),
                                        }
                                    ],
                                },
                            },
                            {
                                "type": "tool",
                                "id": "e_op_nz_2",
                                "name": "write_stdin",
                                "state": {
                                    "status": "completed",
                                    "content": [
                                        {
                                            "type": "text",
                                            "text": json.dumps({"session_id": "op_dup_nz", "status": "exited", "exit_code": 2, "output": ""}),
                                        }
                                    ],
                                },
                            },
                            # Op-ID dedup: two write_stdin polls of SAME op_dup_to count as ONE timeout.
                            {
                                "type": "tool",
                                "id": "e_op_to_1",
                                "name": "write_stdin",
                                "state": {
                                    "status": "completed",
                                    "content": [
                                        {
                                            "type": "text",
                                            "text": json.dumps({"session_id": "op_dup_to", "status": "timed_out", "output": ""}),
                                        }
                                    ],
                                },
                            },
                            {
                                "type": "tool",
                                "id": "e_op_to_2",
                                "name": "write_stdin",
                                "state": {
                                    "status": "completed",
                                    "content": [
                                        {
                                            "type": "text",
                                            "text": json.dumps({"session_id": "op_dup_to", "status": "timed_out", "output": ""}),
                                        }
                                    ],
                                },
                            },
                            # Completed read/grep of source containing all friction phrases MUST NOT trigger hits.
                            {
                                "type": "tool",
                                "id": "e_read_src",
                                "name": "read",
                                "state": {
                                    "status": "completed",
                                    "input": {"path": "tool_lens_ab.py"},
                                    "content": [
                                        {
                                            "type": "text",
                                            "text": (
                                                "se: command not found\nnot a git repository\n"
                                                "read refuses directory AGENTS.md; use list\n"
                                                "drwxr-xr-x 2 user user 4096 AGENTS.md\n"
                                            ),
                                        }
                                    ],
                                },
                            },
                            {
                                "type": "tool",
                                "id": "e_grep_src",
                                "name": "grep",
                                "state": {
                                    "status": "completed",
                                    "input": {"pattern": "not a git repository"},
                                    "content": [
                                        {
                                            "type": "text",
                                            "text": "scripts/bench/tool_lens_ab.py:1:not a git repository\nse: command not found\nAGENTS.md: Is a directory\n",
                                        }
                                    ],
                                },
                            },
                            # Google lens read_file refusal + Google edit tools.
                            {
                                "type": "tool",
                                "id": "e_google_read_dir",
                                "name": "read_file",
                                "state": {
                                    "status": "error",
                                    "input": {"file_path": "CLAUDE.md"},
                                    "error": {"type": "tool.execution", "message": "read_file refuses directory CLAUDE.md; use list_directory"},
                                },
                            },
                            {"type": "tool", "id": "e_g1", "name": "edit_file", "state": {"status": "error"}},
                            {"type": "tool", "id": "e_g2", "name": "write_file", "state": {"status": "completed"}},
                            {"type": "tool", "id": "e_g3", "name": "replace", "state": {"status": "completed"}},
                        ],
                    }
                ]
            }
        ]
    )
    assert edge_cases["command_nonzero_exits"] == 3, edge_cases  # e_sig_shell + e_spoof_hook + op_dup_nz (deduped)
    assert edge_cases["command_timeouts"] == 1, edge_cases  # op_dup_to (deduped; e_ok_proc & e_ok_shell NOT timeouts)
    assert edge_cases["se_not_found_hits"] == 0 and edge_cases["git_missing_hits"] == 0, edge_cases
    assert edge_cases["instruction_dir_hits"] == 1, edge_cases  # only e_google_read_dir (NOT e_ok_proc/e_read_src/e_grep_src)
    assert edge_cases["edit_calls"] == 3 and edge_cases["failed_edit_calls"] == 1, edge_cases

    # 4. Verify observedUsage edge cases: empty {}, partial without inputFresh, and zero inputFresh.
    empty_obs = extract_metrics([{"data": [{"type": "assistant", "id": "m_empty_obs", "observedUsage": {}}]}])
    assert empty_obs["usage_present"] is False and empty_obs["input_tokens"] == 0, empty_obs

    no_input_obs = extract_metrics(
        [{"data": [{"type": "assistant", "id": "m_no_in_obs", "observedUsage": {"output": 50}}]}]
    )
    assert no_input_obs["usage_present"] is False, no_input_obs

    # Partial Gemini-style observedUsage with inputTotal + output but unknown (None) inputFresh & cacheRead
    # must NOT overstate fresh input as inputTotal or mark complete fresh/cache usage.
    unknown_cache_obs = extract_metrics(
        [{"data": [{"type": "assistant", "id": "m_unk_cache", "observedUsage": {"inputTotal": 1000, "output": 50}}]}]
    )
    assert unknown_cache_obs["usage_present"] is False, unknown_cache_obs
    assert unknown_cache_obs["input_tokens"] == 0 and unknown_cache_obs["initial_input_tokens"] == 0, unknown_cache_obs

    inclusive_total_obs = extract_metrics(
        [
            {
                "data": [
                    {
                        "type": "assistant",
                        "id": "m_incl_obs",
                        "observedUsage": {
                            "inputTotal": 5000,
                            "cacheRead": 4000,
                            "cacheWrite": 500,
                            "output": 100,
                        },
                    }
                ]
            }
        ]
    )
    assert inclusive_total_obs["usage_present"] is True, inclusive_total_obs
    assert inclusive_total_obs["input_tokens"] == 500 and inclusive_total_obs["initial_input_tokens"] == 500, inclusive_total_obs
    assert inclusive_total_obs["cache_read_tokens"] == 4000 and inclusive_total_obs["cache_write_tokens"] == 500, inclusive_total_obs

    zero_fresh = extract_metrics(
        [
            {
                "data": [
                    {
                        "type": "assistant",
                        "id": "msg_zero_fresh",
                        "observedUsage": {
                            "inputFresh": 0,
                            "inputTotal": 5000,
                            "output": 40,
                            "cacheRead": 5000,
                            "cacheWrite": 0,
                        },
                    }
                ]
            }
        ]
    )
    assert zero_fresh["usage_present"] is True, zero_fresh
    assert zero_fresh["input_tokens"] == 0 and zero_fresh["initial_input_tokens"] == 0, zero_fresh
    assert zero_fresh["cache_read_tokens"] == 5000, zero_fresh

    # 4b. Root-session effort scoping: helper session upserts must NOT overwrite root actual_effort,
    #     while helper tokens/usage are still counted.
    helper_scoped = extract_metrics(
        [
            {"session": "ses_root", "message": "msg_u1"},
            {
                "type": "session.messages.upsert",
                "sessionID": "ses_root",
                "data": [
                    {
                        "type": "assistant",
                        "id": "msg_root_1",
                        "time": {"created": 100.0},
                        "model": {"providerID": "openai", "id": "gpt-5.4", "variant": "high"},
                        "tokens": {"input": 1000, "output": 100, "reasoning": 20, "cache": {"read": 0, "write": 0}},
                        "content": [],
                    }
                ],
            },
            {
                "type": "session.messages.upsert",
                "sessionID": "ses_helper",
                "data": [
                    {
                        "type": "assistant",
                        "id": "msg_helper_1",
                        "time": {"created": 150.0},
                        "model": {"providerID": "openai", "id": "gpt-5.4-mini", "variant": "low"},
                        "tokens": {"input": 200, "output": 30, "reasoning": 0, "cache": {"read": 0, "write": 0}},
                        "content": [],
                    }
                ],
            },
        ]
    )
    assert helper_scoped["actual_effort"] == "high", helper_scoped
    assert helper_scoped["input_tokens"] == 1200 and helper_scoped["output_tokens"] == 130, helper_scoped

    # 5. Verify durable SQLite telemetry extraction including '#' in path (URI escaping).
    with tempfile.TemporaryDirectory(prefix="grapt-ab-sqlite-") as sql_tmp:
        svc_dir = Path(sql_tmp) / "svc#hash"
        svc_dir.mkdir()
        conn = sqlite3.connect(svc_dir / "database.sqlite3")
        try:
            conn.executescript(
                """
                CREATE TABLE instruction_blob (hash TEXT PRIMARY KEY, value TEXT NOT NULL);
                CREATE TABLE instruction_state (
                    session_id TEXT PRIMARY KEY,
                    epoch_start INTEGER NOT NULL,
                    through_seq INTEGER NOT NULL,
                    initial_values TEXT NOT NULL,
                    current_values TEXT NOT NULL
                );
                CREATE TABLE event (
                    id TEXT PRIMARY KEY,
                    aggregate_family TEXT NOT NULL,
                    aggregate_id TEXT NOT NULL,
                    seq INTEGER NOT NULL,
                    created INTEGER NOT NULL,
                    type TEXT NOT NULL,
                    data TEXT NOT NULL
                );
                """
            )
            conn.execute(
                "INSERT INTO instruction_blob VALUES (?, ?)",
                ("h_lens", "openai-shell@1+sh auto:openai"),
            )
            conn.execute(
                "INSERT INTO instruction_blob VALUES (?, ?)",
                (
                    "h_mcp",
                    json.dumps(
                        [
                            {"name": "stateengine_atlas", "description": "Atlas", "input_schema": "{}", "grammar": None},
                            {"name": "mcp_extra", "description": "Extra", "input_schema": "{}", "grammar": None},
                        ]
                    ),
                ),
            )
            conn.execute(
                "INSERT INTO instruction_state VALUES (?, 0, 5, ?, ?)",
                ("ses_db1", "{}", json.dumps({"core/tool-lens": "h_lens", "core/mcp-tools": "h_mcp"})),
            )
            conn.execute(
                "INSERT INTO event VALUES ('e1', 'session', 'ses_db1', 1, 100, 'session.model.selected.1', ?)",
                (json.dumps({"sessionID": "ses_db1", "model": {"providerID": "openai", "id": "gpt-5.4", "variant": "max"}}),),
            )
            conn.execute(
                "INSERT INTO event VALUES ('e2', 'session', 'ses_db1', 2, 101, 'permission.asked.2', ?)",
                (json.dumps({"id": "per_db1", "sessionID": "ses_db1"}),),
            )
            conn.commit()
        finally:
            conn.close()

        dur = read_durable_telemetry(svc_dir, "ses_db1")
        assert dur["actual_lens"] == "openai-shell@1+sh", dur
        assert dur["actual_effort"] == "max", dur
        assert dur["atlas_offered"] is True and dur["atlas_source"] == "durable_mcp_catalog" and dur["mcp_tool_count"] == 2, dur
        assert dur["permission_asks"] == 1, dur

        # Empty core/mcp-tools records atlas_offered=False and mcp_tool_count=0 (not None).
        conn = sqlite3.connect(svc_dir / "database.sqlite3")
        try:
            conn.execute("INSERT INTO instruction_blob VALUES ('h_empty', '[]')")
            conn.execute(
                "INSERT INTO instruction_state VALUES ('ses_db2', 0, 1, '{}', ?)",
                (json.dumps({"core/tool-lens": "h_lens", "core/mcp-tools": "h_empty"}),),
            )
            conn.commit()
        finally:
            conn.close()
        dur2 = read_durable_telemetry(svc_dir, "ses_db2")
        assert dur2["atlas_offered"] is False and dur2["mcp_tool_count"] == 0, dur2

    # 6. Verify durable profile cloning, OAuth refusal, and preflight_fixture (Git, non-Git, git_expected, se).
    with tempfile.TemporaryDirectory(prefix="grapt-ab-selftest-") as tmp:
        root = Path(tmp)
        src_ok = root / "src_ok"
        src_ok.mkdir()
        (src_ok / "service.conf").write_text("permission_preset = maintainer\n", encoding="utf-8")
        (src_ok / "basic.credential").write_text("secret-basic\n", encoding="utf-8")
        (src_ok / "connections.json").write_text(
            json.dumps(
                {
                    "connections": [
                        {
                            "id": "openai",
                            "method": "api_key",
                            "credential_file": "openai.credential",
                            "discovery_file": "openai.discovery.json",
                        }
                    ]
                }
            ),
            encoding="utf-8",
        )
        (src_ok / "openai.credential").write_text("sk-test\n", encoding="utf-8")
        (src_ok / "openai.discovery.json").write_text("{}", encoding="utf-8")
        (src_ok / "store.sqlite").write_text("ignore", encoding="utf-8")

        dst_ok = root / "dst_ok"
        clone_provider_profile(src_ok, dst_ok)
        for expected in (
            "service.conf",
            "basic.credential",
            "connections.json",
            "openai.credential",
            "openai.discovery.json",
        ):
            assert (dst_ok / expected).is_file(), f"missing {expected}"
        assert not (dst_ok / "store.sqlite").exists()
        if os.name == "posix":
            assert (dst_ok.stat().st_mode & 0o777) == 0o700
            assert ((dst_ok / "basic.credential").stat().st_mode & 0o777) == 0o600
            assert ((dst_ok / "openai.credential").stat().st_mode & 0o777) == 0o600

        # OAuth profiles must be refused cleanly across .oauth.json, .owner, method, and oauth_file.
        for label, mutate in [
            ("oauth_json", lambda d: (d / "chatgpt.oauth.json").write_text("{}", encoding="utf-8")),
            ("owner_file", lambda d: (d / "chatgpt.owner").write_text("owner", encoding="utf-8")),
            (
                "oauth_method",
                lambda d: (d / "connections.json").write_text(
                    json.dumps({"connections": [{"id": "c", "method": {"kind": "oauth-device"}}]}),
                    encoding="utf-8",
                ),
            ),
            (
                "oauth_field",
                lambda d: (d / "connections.json").write_text(
                    json.dumps({"connections": [{"id": "c", "method": "api_key", "oauth_file": "x.oauth.json"}]}),
                    encoding="utf-8",
                ),
            ),
        ]:
            src_oauth = root / f"src_{label}"
            shutil.copytree(src_ok, src_oauth)
            mutate(src_oauth)
            refused = False
            try:
                clone_provider_profile(src_oauth, root / f"dst_{label}")
            except ValueError as exc:
                refused = "OAuth" in str(exc)
            assert refused, f"OAuth profile ({label}) must be refused"

        # Sibling `se` detection & fixture preflight tests.
        bin_dir = root / "bin"
        bin_dir.mkdir()
        fake_grapt = bin_dir / "grapt"
        fake_grapt.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        _chmod_private(fake_grapt, 0o755)

        ws_git = root / "ws_git"
        ws_git.mkdir()
        (ws_git / ".git").mkdir()
        (ws_git / "AGENTS.md").write_text("# agents\n", encoding="utf-8")

        ws_nongit = root / "ws_nongit"
        ws_nongit.mkdir()
        (ws_nongit / "CLAUDE.md").write_text("# claude\n", encoding="utf-8")

        ws_dir_inst = root / "ws_dir_inst"
        ws_dir_inst.mkdir()
        (ws_dir_inst / "AGENTS.override.md").mkdir()

        tasks_spec = [
            {"id": "git_task", "prompt": "hi", "workspace": str(ws_git), "git_expected": True},
            {"id": "nongit_task", "prompt": "hi", "workspace": str(ws_nongit)},
            {"id": "empty_task", "prompt": "hi"},
            {"id": "dir_inst_task", "prompt": "hi", "workspace": str(ws_dir_inst), "git_expected": False},
        ]
        pf_no_se = preflight_fixture(fake_grapt, src_ok, tasks_spec, "durable")
        assert pf_no_se["bundled_se_present"] is False and pf_no_se["bundled_se_path"] is None, pf_no_se
        assert pf_no_se["non_git_tasks"] == ["nongit_task", "dir_inst_task"], pf_no_se
        assert pf_no_se["instruction_dir_tasks"] == ["dir_inst_task"], pf_no_se
        by_id = {t["id"]: t for t in pf_no_se["tasks"]}
        assert by_id["git_task"]["workspace_kind"] == "git_repo" and by_id["git_task"]["has_git"] is True
        assert by_id["git_task"]["instruction_files"] == ["AGENTS.md"]
        assert by_id["nongit_task"]["workspace_kind"] == "non_git_fixture" and by_id["nongit_task"]["has_git"] is False
        assert by_id["nongit_task"]["instruction_files"] == ["CLAUDE.md"]
        assert by_id["empty_task"]["workspace_kind"] == "ephemeral_empty" and by_id["empty_task"]["has_git"] is False
        assert by_id["dir_inst_task"]["instruction_dirs"] == ["AGENTS.override.md"]

        # Create executable sibling `se` and verify detection.
        se_name = "se.exe" if os.name == "nt" else "se"
        fake_se = bin_dir / se_name
        fake_se.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        _chmod_private(fake_se, 0o755)
        pf_with_se = preflight_fixture(fake_grapt, src_ok, tasks_spec, "durable")
        assert pf_with_se["bundled_se_present"] is True and pf_with_se["bundled_se_path"] == str(fake_se.resolve()), pf_with_se

        # git_expected: True on a non-Git workspace MUST fail fast!
        git_refused = False
        try:
            preflight_fixture(
                fake_grapt,
                src_ok,
                [{"id": "must_be_git", "prompt": "hi", "workspace": str(ws_nongit), "git_expected": True}],
                "durable",
            )
        except ValueError as exc:
            git_refused = "git_expected=true" in str(exc) and ".git" in str(exc)
        assert git_refused, "preflight_fixture must fail fast when git_expected=true and .git is absent"

        # Default durable preflight refuses OAuth profile, while live_service=True allows it without cloning.
        src_oauth_live = root / "src_oauth_live"
        shutil.copytree(src_ok, src_oauth_live)
        (src_oauth_live / "chatgpt.oauth.json").write_text("{}", encoding="utf-8")
        oauth_default_refused = False
        try:
            preflight_fixture(fake_grapt, src_oauth_live, [{"id": "t1", "prompt": "hi"}], "durable")
        except ValueError as exc:
            oauth_default_refused = "OAuth" in str(exc)
        assert oauth_default_refused, "default durable preflight must still refuse OAuth profiles"
        pf_live = preflight_fixture(
            fake_grapt, src_oauth_live, [{"id": "t1", "prompt": "hi"}], "durable", live_service=True
        )
        assert pf_live["live_service"] is True, pf_live

        # --live-service with ephemeral mode must be rejected cleanly.
        live_eph_refused = False
        try:
            preflight_fixture(
                fake_grapt, src_oauth_live, [{"id": "t1", "prompt": "hi"}], "ephemeral", live_service=True
            )
        except ValueError as exc:
            live_eph_refused = "--live-service" in str(exc)
        assert live_eph_refused, "live_service=True with mode=ephemeral must fail fast"

        # Verify --reasoning-effort and --live-service argv/env passthrough using a fake local stub binary.
        if os.name == "posix":
            argv_log = root / "argv.txt"
            stub_bin = root / "stub_grapt"
            stub_bin.write_text(
                "#!/bin/sh\n"
                f"printf '%s\\n' \"$@\" > {json.dumps(str(argv_log))}\n"
                "printf '%s\\n' '{\"session\":\"ses_stub\",\"data\":[{\"type\":\"assistant\",\"id\":\"a_stub\","
                "\"model\":{\"providerID\":\"openai\",\"id\":\"gpt-5.4\",\"variant\":\"medium\"},"
                "\"tokens\":{\"input\":50,\"output\":10,\"reasoning\":0,\"cache\":{\"read\":0,\"write\":0}},"
                "\"content\":[]}]}'\n",
                encoding="utf-8",
            )
            _chmod_private(stub_bin, 0o755)
            stub_res = run_task(
                binary=stub_bin,
                service_root=src_oauth_live,
                model="openai/gpt-5.4",
                arm="openai-shell",
                task={"id": "stub_t", "prompt": "hello"},
                repeat=1,
                mode="durable",
                approval="auto",
                timeout_s=10,
                reasoning_effort="medium",
                live_service=True,
            )
            recorded_argv = argv_log.read_text(encoding="utf-8").splitlines()
            assert stub_res.passed and stub_res.actual_effort == "medium", stub_res
            assert "--reasoning-effort" in recorded_argv and "medium" in recorded_argv, recorded_argv
            assert "--new" in recorded_argv and str(src_oauth_live) in recorded_argv, recorded_argv

    # Verify direct extract_metrics honors mcpUnavailable notice for StateEngine.
    unavail_m = extract_metrics(
        [
            {
                "data": [
                    {
                        "type": "system",
                        "id": "sys_1",
                        "metadata": {"mcpUnavailable": True},
                        "text": "MCP unavailable this turn: stateengine (connect failed)",
                    }
                ]
            }
        ]
    )
    assert unavail_m["atlas_offered"] is False and "_stateengine_unavailable_notice" not in unavail_m, unavail_m

    # 7. Verify timeout prefix decode, summary columns, Environment/Preflight header, and JSON report shape.
    partial_recs = decode_json_stream_prefix(
        '{"data":[{"type":"assistant","id":"a1","cost":0.01,"tokens":{"input":100,"output":20,"reasoning":30,"cache":{"read":0,"write":0}}}]}\n{"truncated":'
    )
    partial_m = extract_metrics(partial_recs)
    assert partial_m["usage_present"] and partial_m["reasoning_tokens"] == 30 and abs(partial_m["cost_usd"] - 0.01) < 1e-9, partial_m

    sample_rows = [
        TaskResult(
            "anthropic", "t1", 1, True, 0, 0, 1000, 2, 3, 0, 1, 0, True, 1000, 200, 50, 3000, 800, True, 0.04, None,
            actual_lens="anthropic@1+sh", actual_effort="medium", atlas_offered=True, atlas_source="durable_mcp_catalog", mcp_tool_count=1,
            initial_input_tokens=700, followup_input_tokens=300, tool_counts={"Bash": 2, "Edit": 1},
            command_launches=2, command_nonzero_exits=1, command_timeouts=0, se_not_found_hits=1,
        ),
        TaskResult(
            "anthropic", "t2", 1, False, 1, 0, 500, 1, 1, 1, 0, 0, True, 500, 100, 25, 400, 0, True, 0.02, "exit 1",
            actual_lens="anthropic@1+sh", actual_effort="medium", atlas_offered=True, atlas_source="durable_mcp_catalog", mcp_tool_count=1,
            initial_input_tokens=500, followup_input_tokens=0, tool_counts={"Bash": 1},
            command_launches=1, command_nonzero_exits=0, command_timeouts=1, git_missing_hits=2, instruction_dir_hits=1,
        ),
        # Legacy positional construction (no new kwargs) must remain backward compatible.
        TaskResult("canonical", "t1", 1, True, 0, 0, 1000, 1, 1, 0, 0, 0, True, 1000, 100, 0, 1000, 0, True, 0.02, None),
        TaskResult("canonical", "t2", 1, False, -1, -1, 1000, 0, 0, 0, 0, 0, False, 0, 0, 0, 0, 0, False, 0.0, "timeout"),
    ]
    summary = arm_summary_metrics("anthropic", sample_rows)
    assert summary["tokens_per_solve"] == 6000.0 and summary["reasoning_tokens"] == 75, summary
    assert abs(summary["cost_per_solve"] - 0.06) < 1e-9, summary
    assert summary["tool_dispatch_errors"] == 1 and summary["command_nonzero_exits"] == 1 and summary["command_timeouts"] == 1, summary
    assert summary["initial_input_tokens"] == 1200 and summary["followup_input_tokens"] == 300, summary
    assert summary["actual_lens"] == "anthropic@1+sh" and summary["actual_effort"] == "medium", summary
    assert summary["atlas_offered"] is True and summary["mcp_tool_count"] == 1, summary
    assert summary["tool_counts"] == {"Bash": 3, "Edit": 1}, summary

    # Verify failing setup_cmd returns a failed TaskResult cleanly (never TypeError).
    with tempfile.TemporaryDirectory(prefix="grapt-ab-setup-fail-") as setup_tmp:
        fail_res = run_task(
            binary=Path("/bin/false"),
            service_root=Path(setup_tmp),
            model="test/model",
            arm="canonical",
            task={"id": "bad_setup", "prompt": "hi", "setup_cmd": "exit 7"},
            repeat=1,
            mode="ephemeral",
            approval="auto",
            timeout_s=10,
        )
        assert not fail_res.passed and fail_res.reasoning_tokens == 0 and "setup_cmd failed" in (fail_res.error or ""), fail_res

    can_m = arm_summary_metrics("canonical", sample_rows)
    assert can_m["cost_per_solve"] is None and can_m["tokens_per_solve"] is None, can_m
    assert can_m["usage_rows"] == 1 and can_m["cost_rows"] == 1, can_m

    table = summarize(
        ["anthropic", "canonical"],
        sample_rows,
        model="openai/gpt-5.4",
        mode="durable",
        reasoning_effort="medium",
        preflight={
            "mode": "durable",
            "live_service": False,
            "bundled_se_present": False,
            "bundled_se_path": None,
            "non_git_tasks": ["t1", "t2"],
            "instruction_dir_tasks": [],
        },
    )
    # Cache hit denominator includes cache_write: 3400 / (1500 + 3400 + 800) = 59.6%
    for expected_token in (
        "### Environment & Preflight",
        "openai/gpt-5.4",
        "bundled_se_present=false",
        "atlas_offered=2/2",
        "core/mcp-tools",
        "downstream permission/collision/text-only filtering",
        "non_git_fixture",
        "anthropic@1+sh",
        "Dispatch Err",
        "Edit Retry",
        "Cmd (NZ/TO)",
        "Fresh In (1st/Fol)",
        "Tok/Solve",
        "Cache Hit",
        "Env Hits (se/git/dir)",
        "$/Solve",
        "3 (1/1)",
        "1200/300",
        "1/2/1",
        "59.6%",
        "n/a (1/2)",
    ):
        assert expected_token in table, f"missing {expected_token!r} in:\n{table}"

    # Verify JSON report serialization succeeds cleanly with all new fields.
    report_payload = json.loads(
        json.dumps(
            {
                "model": "openai/gpt-5.4",
                "mode": "durable",
                "live_service": False,
                "reasoning_effort": "medium",
                "preflight": pf_no_se,
                "non_git_tasks": pf_no_se["non_git_tasks"],
                "summary": [arm_summary_metrics(arm, sample_rows) for arm in ("anthropic", "canonical")],
                "results": [asdict(r) for r in sample_rows],
            }
        )
    )
    assert report_payload["non_git_tasks"] == ["nongit_task", "dir_inst_task"]
    assert report_payload["summary"][0]["tool_counts"] == {"Bash": 3, "Edit": 1}
    assert report_payload["results"][0]["tool_dispatch_errors"] == 0

    print("SELF-TEST OK")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Compare Grapt ToolLens arms against canonical.")
    parser.add_argument("--self-test", action="store_true", help="Run built-in parser self-test")
    parser.add_argument("--binary", type=Path, help="Path to grapt binary")
    parser.add_argument("--service", type=Path, help="Existing provider service root")
    parser.add_argument("--model", help="Provider/model coordinate")
    parser.add_argument("--manifest", type=Path, help="JSON task manifest path")
    parser.add_argument(
        "--arms",
        default="canonical,openai,openai-shell",
        help="Comma-separated ToolLens arms to evaluate",
    )
    parser.add_argument(
        "--mode",
        choices=("durable", "ephemeral"),
        default="durable",
        help="durable copies provider profile to an isolated temp service (tests exec_command/write_stdin); ephemeral uses --ephemeral",
    )
    parser.add_argument(
        "--live-service",
        action="store_true",
        default=False,
        help=(
            "In durable mode, run sequentially against --service directly without "
            "cloning/duplicating OAuth refresh tokens (Grapt still performs normal "
            "OAuth token refresh on the live profile)"
        ),
    )
    parser.add_argument(
        "--reasoning-effort",
        default=None,
        help="Optional reasoning effort level passed through to grapt run --reasoning-effort",
    )
    parser.add_argument(
        "--approval",
        choices=("auto", "none"),
        default="auto",
        help="Headless permission approval mode",
    )
    parser.add_argument("--repeats", type=int, default=1, help="Number of repetitions per task")
    parser.add_argument("--timeout", type=int, default=300, help="Per-task timeout in seconds")
    parser.add_argument("--out", type=Path, default=None, help="Optional JSON report path")
    args = parser.parse_args(argv)

    if args.self_test:
        return self_test()

    for req in ("binary", "service", "model", "manifest"):
        if getattr(args, req) is None:
            raise SystemExit(f"--{req} is required unless --self-test is set")

    binary = args.binary.resolve()
    service = args.service.resolve()
    tasks = json.loads(args.manifest.resolve().read_text(encoding="utf-8"))
    if not isinstance(tasks, list) or not tasks:
        raise SystemExit("manifest must be a non-empty JSON list of task objects")
    arms = [arm.strip() for arm in args.arms.split(",") if arm.strip()]
    if not arms:
        raise SystemExit("--arms must list at least one lens arm")
    if args.repeats < 1:
        raise SystemExit("--repeats must be >= 1")

    try:
        preflight = preflight_fixture(
            binary, service, tasks, args.mode, live_service=args.live_service
        )
    except ValueError as exc:
        raise SystemExit(f"preflight failed: {exc}") from exc

    results: list[TaskResult] = []
    for rep in range(1, args.repeats + 1):
        for idx, task in enumerate(tasks):
            shift = (idx + rep - 1) % len(arms)
            ordered_arms = arms[shift:] + arms[:shift]
            for arm in ordered_arms:
                res = run_task(
                    binary,
                    service,
                    args.model,
                    arm,
                    task,
                    rep,
                    args.mode,
                    args.approval,
                    args.timeout,
                    reasoning_effort=args.reasoning_effort,
                    live_service=args.live_service,
                )
                results.append(res)
                status = "PASS" if res.passed else "FAIL"
                print(
                    f"[r{rep} {arm}] {res.task_id}: {status} "
                    f"({res.wall_ms}ms, {res.turns} turns, "
                    f"err={res.tool_dispatch_errors}, nz={res.command_nonzero_exits}, to={res.command_timeouts})",
                    flush=True,
                )

    print()
    print(
        summarize(
            arms,
            results,
            model=args.model,
            mode=args.mode,
            reasoning_effort=args.reasoning_effort,
            preflight=preflight,
        )
    )
    if args.out is not None:
        out_path = args.out.resolve()
        out_path.parent.mkdir(parents=True, exist_ok=True)
        observed_efforts = sorted({r.actual_effort for r in results if r.actual_effort})
        out_path.write_text(
            json.dumps(
                {
                    "model": args.model,
                    "mode": args.mode,
                    "live_service": args.live_service,
                    "reasoning_effort": args.reasoning_effort,
                    "observed_efforts": observed_efforts,
                    "repeats": args.repeats,
                    "arms": arms,
                    "preflight": preflight,
                    "non_git_tasks": preflight["non_git_tasks"],
                    "summary": [arm_summary_metrics(arm, results) for arm in arms],
                    "results": [asdict(r) for r in results],
                },
                indent=2,
            )
            + "\n",
            encoding="utf-8",
        )
    return 1 if results and all(r.error is not None for r in results) else 0


if __name__ == "__main__":
    raise SystemExit(main())
