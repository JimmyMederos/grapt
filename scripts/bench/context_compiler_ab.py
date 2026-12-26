#!/usr/bin/env python3
"""Live 2x2 A/B benchmark runner for ToolLens x Context Compiler.

Evaluates `--arms baseline,lens,compiler,both` across a JSON task manifest using
isolated durable temp services cloned safely from a file-backed API-key profile
(reusing `tool_lens_ab.py`'s OAuth refusal and counterbalanced repeat order).

By default, refuses `compiler` and `both` arms unless the target `grapt` binary
advertises Context Compiler support (or `--allow-noop-compiler-arms` is passed),
so no-op arms are never misrepresented as real A/B deltas.

Before cleaning up each isolated temp service, enumerates ALL sessions in its
SQLite database (root + any spawned subagents) and invokes:
    grapt-server usage --service <isolated_svc> --session <session_id>
for every session so every trial captures reconciled total tokens and estimated
USD cost across coding, compaction summary, retry, cache-refresh, and child
attempts, plus prefix-break counts and 5-/10-call post-compaction recovery
stats. All failures and incomplete telemetry stay visible.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
from dataclasses import asdict, dataclass, field
from pathlib import Path
from typing import Any

_BENCH_DIR = Path(__file__).resolve().parent
if str(_BENCH_DIR) not in sys.path:
    sys.path.insert(0, str(_BENCH_DIR))

from tool_lens_ab import (  # noqa: E402
    clone_provider_profile,
    decode_json_stream,
    decode_json_stream_prefix,
    extract_metrics,
    pct,
)

VALID_ARMS = ("baseline", "lens", "compiler", "both")
COMPILER_ARMS = frozenset({"compiler", "both"})


def arm_env_overrides(arm: str, lens_arm: str) -> dict[str, str]:
    """Return the exact GRAPT_TOOL_LENS and GRAPT_CONTEXT_COMPILER env vars for an arm."""
    if arm == "baseline":
        return {"GRAPT_TOOL_LENS": "canonical", "GRAPT_CONTEXT_COMPILER": "baseline"}
    if arm == "lens":
        return {"GRAPT_TOOL_LENS": lens_arm, "GRAPT_CONTEXT_COMPILER": "baseline"}
    if arm == "compiler":
        return {"GRAPT_TOOL_LENS": "canonical", "GRAPT_CONTEXT_COMPILER": "compiler"}
    if arm == "both":
        return {"GRAPT_TOOL_LENS": lens_arm, "GRAPT_CONTEXT_COMPILER": "compiler"}
    raise ValueError(f"unsupported arm {arm!r}; expected one of {', '.join(VALID_ARMS)}")


def binary_supports_compiler(binary: Path) -> bool:
    """Return True only when the target grapt binary advertises Context Compiler support."""
    try:
        proc = subprocess.run(
            [str(binary), "run", "--help"],
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return False
    combined = f"{proc.stdout}\n{proc.stderr}"
    return "--context-compiler" in combined or "GRAPT_CONTEXT_COMPILER" in combined


def validate_compiler_arms(
    arms: list[str],
    binary: Path,
    allow_noop_compiler_arms: bool,
    *,
    compiler_supported: bool | None = None,
) -> None:
    """Refuse `compiler`/`both` arms unless the binary advertises support or override is set."""
    requested = [arm for arm in arms if arm in COMPILER_ARMS]
    if not requested or allow_noop_compiler_arms:
        return
    supported = binary_supports_compiler(binary) if compiler_supported is None else compiler_supported
    if not supported:
        joined = ", ".join(requested)
        raise ValueError(
            f"refusing arms [{joined}]: {binary} does not advertise Context Compiler support "
            "(--context-compiler / GRAPT_CONTEXT_COMPILER), so compiler arms would be no-ops. "
            "Use `--arms baseline,lens`, point `--binary` at a compiler-enabled build, "
            "or pass `--allow-noop-compiler-arms` explicitly for harness testing."
        )


@dataclass
class TrialResult:
    arm: str
    task_id: str
    repeat: int
    session_id: str | None
    sessions_total: int
    sessions_reconciled: int
    passed: bool
    exit_code: int
    verify_code: int
    wall_ms: int
    turns: int
    tool_calls: int
    failed_tool_calls: int
    edit_calls: int
    failed_edit_calls: int
    # Reconciled telemetry from `grapt-server usage` across ALL sessions in the trial DB.
    usage_report_ok: bool
    usage_complete: bool
    usage_status: str | None
    reconciled_attempts: int
    compaction_attempts: int
    input_fresh_tokens: int | None
    input_total_tokens: int | None
    cache_read_tokens: int | None
    cache_write_tokens: int | None
    output_tokens: int | None
    reasoning_tokens: int | None
    total_tokens: int | None
    cost_complete: bool
    cost_usd: float | None
    # Prefix-break attribution & post-compaction recovery stats
    prefix_unchanged: int
    prefix_avoidable: int
    prefix_required: int
    prefix_unknown: int
    compaction_boundaries: int
    w5_cache_read_shares: list[float] = field(default_factory=list)
    w10_cache_read_shares: list[float] = field(default_factory=list)
    w5_unchanged_rereads: int = 0
    w10_unchanged_rereads: int = 0
    w5_repeated_searches: int = 0
    w10_repeated_searches: int = 0
    w5_missing_usage_attempts: int = 0
    w10_missing_usage_attempts: int = 0
    error: str | None = None
    usage_error: str | None = None


def enumerate_session_ids(
    records: list[dict[str, Any]], service_dir: Path
) -> tuple[str | None, list[str], str | None]:
    """Deterministically identify the root session and enumerate ALL sessions in the trial DB."""
    root_from_stream: str | None = None
    for rec in records:
        for key in ("session", "sessionID", "sessionId"):
            val = rec.get(key)
            if isinstance(val, str) and val.startswith("ses_"):
                root_from_stream = val
                break
        if root_from_stream is not None:
            break

    all_sessions: list[str] = []
    root_from_db: str | None = None
    enum_error: str | None = None
    db_path = service_dir / "database.sqlite3"
    if db_path.is_file():
        try:
            conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
            try:
                rows = conn.execute(
                    "SELECT aggregate_id, MIN(created) AS first_ts, MIN(seq) AS first_seq "
                    "FROM event WHERE aggregate_family = 'session' "
                    "GROUP BY aggregate_id ORDER BY first_ts ASC, first_seq ASC, aggregate_id ASC"
                ).fetchall()
                event_sessions = [str(r[0]) for r in rows if isinstance(r[0], str) and r[0]]
                all_sessions.extend(event_sessions)
                # Prefer earliest non-forked session as deterministic root fallback.
                forked_rows = conn.execute(
                    "SELECT DISTINCT aggregate_id FROM event "
                    "WHERE aggregate_family = 'session' AND type LIKE 'session.forked.%'"
                ).fetchall()
                forked = {str(r[0]) for r in forked_rows if isinstance(r[0], str)}
                non_forked = [s for s in event_sessions if s not in forked]
                if non_forked:
                    root_from_db = non_forked[0]
                elif event_sessions:
                    root_from_db = event_sessions[0]
                # Also include any session listed in a `session` table if present.
                has_session_table = conn.execute(
                    "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'session'"
                ).fetchone()
                if has_session_table:
                    for row in conn.execute("SELECT id FROM session ORDER BY id ASC").fetchall():
                        sid = row[0]
                        if isinstance(sid, str) and sid and sid not in all_sessions:
                            all_sessions.append(sid)
            finally:
                conn.close()
        except sqlite3.Error as exc:
            enum_error = f"session enumeration failed: {exc}"

    root_id = root_from_stream or root_from_db
    if root_id and root_id not in all_sessions:
        all_sessions.insert(0, root_id)
    elif root_id and all_sessions and all_sessions[0] != root_id:
        all_sessions.remove(root_id)
        all_sessions.insert(0, root_id)
    return root_id, all_sessions, enum_error


def _subtotal_entry(subtotals: dict[str, Any], name: str) -> tuple[int | None, int]:
    entry = subtotals.get(name)
    if not isinstance(entry, dict):
        return None, 1
    raw_tokens = entry.get("tokens")
    tokens = int(raw_tokens) if isinstance(raw_tokens, int) and not isinstance(raw_tokens, bool) else None
    raw_unavail = entry.get("unavailable_attempts")
    unavail = int(raw_unavail) if isinstance(raw_unavail, int) and not isinstance(raw_unavail, bool) else 1
    return tokens, unavail


def parse_usage_report(report: dict[str, Any]) -> dict[str, Any]:
    """Extract reconciled totals, cost, prefix breaks, and 5/10-call recovery metrics.

    Never coerces absent/null subtotals to 0 and requires terminal_usage + complete
    session_totals before marking usage_complete or cost_complete True.
    """
    subtotals = report.get("observed_subtotals")
    if not isinstance(subtotals, dict):
        subtotals = {}

    inp_fresh, fresh_unavail = _subtotal_entry(subtotals, "input_fresh")
    inp_total, total_unavail = _subtotal_entry(subtotals, "input_total")
    cache_read, cr_unavail = _subtotal_entry(subtotals, "cache_read")
    cache_write, cw_unavail = _subtotal_entry(subtotals, "cache_write")
    output, out_unavail = _subtotal_entry(subtotals, "output")
    reasoning, _ = _subtotal_entry(subtotals, "reasoning")

    session_totals = report.get("session_totals")
    usage_status = session_totals.get("status") if isinstance(session_totals, dict) else None
    status_complete = usage_status == "complete"

    # Compute total_tokens honestly without dropping input when only input_total is reported.
    has_complete_input_total = inp_total is not None and total_unavail == 0
    has_complete_partition = (
        inp_fresh is not None
        and fresh_unavail == 0
        and cache_read is not None
        and cr_unavail == 0
        and cache_write is not None
        and cw_unavail == 0
    )
    has_complete_output = output is not None and out_unavail == 0

    attempts = report.get("attempts")
    if not isinstance(attempts, list):
        attempts = []

    billable_list: list[dict[str, Any]] = []
    cost_sum = 0.0
    priced_attempts = 0
    for att in attempts:
        if not isinstance(att, dict):
            continue
        outcome = att.get("usage_outcome")
        if isinstance(outcome, dict) and outcome.get("status") == "unbilled":
            continue
        billable_list.append(att)
        cost = att.get("cost")
        if (
            isinstance(cost, dict)
            and cost.get("status") == "estimated"
            and cost.get("terminal_usage") is True
            and isinstance(cost.get("usd"), (int, float))
            and not isinstance(cost.get("usd"), bool)
        ):
            cost_sum += float(cost["usd"])
            priced_attempts += 1

    def _billable_usage_is_terminal(counted_fields: tuple[str, ...]) -> bool:
        if not billable_list:
            return False
        for att in billable_list:
            if att.get("terminal_request_observed") is False:
                return False
            cost = att.get("cost")
            if isinstance(cost, dict) and cost.get("terminal_usage") is False:
                return False
            usage = att.get("usage")
            if isinstance(usage, dict):
                for field_name in counted_fields:
                    entry = usage.get(field_name)
                    if not (
                        isinstance(entry, dict)
                        and entry.get("status") == "observed"
                        and entry.get("phase") in ("terminal", "reconciled")
                    ):
                        return False
            elif not (isinstance(cost, dict) and cost.get("terminal_usage") is True):
                return False
        return True

    total_tokens: int | None = None
    usage_complete = False
    if status_complete and has_complete_output:
        if has_complete_input_total and _billable_usage_is_terminal(("input_total", "output")):
            total_tokens = inp_total + output
            usage_complete = True
        elif has_complete_partition and _billable_usage_is_terminal(
            ("input_fresh", "cache_read", "cache_write", "output")
        ):
            total_tokens = inp_fresh + cache_read + cache_write + output
            usage_complete = True

    billable_attempts = len(billable_list)
    cost_complete = status_complete and billable_attempts > 0 and priced_attempts == billable_attempts
    cost_usd: float | None = cost_sum if priced_attempts > 0 else None

    cr = report.get("compaction_recovery")
    if not isinstance(cr, dict):
        cr = {}
    rec_att = cr.get("reconciled_attempts") if isinstance(cr.get("reconciled_attempts"), dict) else {}
    pb = cr.get("prefix_breaks") if isinstance(cr.get("prefix_breaks"), dict) else {}
    boundaries = cr.get("boundaries") if isinstance(cr.get("boundaries"), list) else []

    w5_shares: list[float] = []
    w10_shares: list[float] = []
    w5_rereads = w10_rereads = 0
    w5_searches = w10_searches = 0
    w5_missing = w10_missing = 0

    for boundary in boundaries:
        if not isinstance(boundary, dict):
            continue
        w5 = boundary.get("window_5")
        if isinstance(w5, dict):
            if isinstance(w5.get("cache_read_share"), (int, float)):
                w5_shares.append(float(w5["cache_read_share"]))
            w5_rereads += int(w5.get("unchanged_reread_count") or 0)
            w5_searches += int(w5.get("repeated_search_count") or 0)
            w5_missing += int(w5.get("missing_usage_attempts") or 0)
        w10 = boundary.get("window_10")
        if isinstance(w10, dict):
            if isinstance(w10.get("cache_read_share"), (int, float)):
                w10_shares.append(float(w10["cache_read_share"]))
            w10_rereads += int(w10.get("unchanged_reread_count") or 0)
            w10_searches += int(w10.get("repeated_search_count") or 0)
            w10_missing += int(w10.get("missing_usage_attempts") or 0)

    return {
        "usage_complete": usage_complete,
        "usage_status": usage_status if isinstance(usage_status, str) else None,
        "reconciled_attempts": int(rec_att.get("total_unique") or len(attempts)),
        "compaction_attempts": int(rec_att.get("compaction") or 0),
        "input_fresh_tokens": inp_fresh,
        "input_total_tokens": inp_total,
        "cache_read_tokens": cache_read,
        "cache_write_tokens": cache_write,
        "output_tokens": output,
        "reasoning_tokens": reasoning,
        "total_tokens": total_tokens,
        "cost_complete": cost_complete,
        "cost_usd": cost_usd,
        "prefix_unchanged": int(pb.get("unchanged") or 0),
        "prefix_avoidable": int(pb.get("avoidable") or 0),
        "prefix_required": int(pb.get("required") or 0),
        "prefix_unknown": int(pb.get("unknown") or 0),
        "compaction_boundaries": len(boundaries),
        "w5_cache_read_shares": w5_shares,
        "w10_cache_read_shares": w10_shares,
        "w5_unchanged_rereads": w5_rereads,
        "w10_unchanged_rereads": w10_rereads,
        "w5_repeated_searches": w5_searches,
        "w10_repeated_searches": w10_searches,
        "w5_missing_usage_attempts": w5_missing,
        "w10_missing_usage_attempts": w10_missing,
    }


def _sum_opt_int(values: list[int | None]) -> int | None:
    if not values or any(v is None for v in values):
        return None
    return sum(v for v in values if v is not None)


def _sum_opt_float(values: list[float | None]) -> float | None:
    if not values or any(v is None for v in values):
        return None
    return sum(v for v in values if v is not None)


def aggregate_session_reports(
    session_ids: list[str],
    reports_by_session: dict[str, dict[str, Any]],
    errors_by_session: dict[str, str],
    *,
    enumeration_error: str | None = None,
) -> tuple[dict[str, Any] | None, str | None, int]:
    """Sum reconciled tokens, cost, and recovery telemetry across root + child sessions."""
    if not session_ids:
        return None, enumeration_error or "no sessions found in isolated service", 0

    parsed_list: list[dict[str, Any]] = []
    for sid in session_ids:
        rep = reports_by_session.get(sid)
        if rep is not None:
            parsed_list.append(parse_usage_report(rep))

    reconciled_count = len(parsed_list)
    all_ok = (
        enumeration_error is None
        and reconciled_count == len(session_ids)
        and not errors_by_session
    )
    err_parts = [f"{sid}: {msg}" for sid, msg in sorted(errors_by_session.items())]
    if enumeration_error:
        err_parts.insert(0, enumeration_error)
    err_summary = "; ".join(err_parts) if err_parts else None
    if not parsed_list:
        return None, err_summary or "no session usage reports succeeded", 0

    usage_complete = all_ok and all(p["usage_complete"] for p in parsed_list)
    cost_complete = all_ok and all(p["cost_complete"] for p in parsed_list)
    statuses = [p["usage_status"] for p in parsed_list]
    usage_status = (
        "complete"
        if all_ok and all(s == "complete" for s in statuses)
        else "incomplete"
    )
    return (
        {
            "usage_report_ok": all_ok,
            "usage_complete": usage_complete,
            "usage_status": usage_status,
            "reconciled_attempts": sum(p["reconciled_attempts"] for p in parsed_list),
            "compaction_attempts": sum(p["compaction_attempts"] for p in parsed_list),
            "input_fresh_tokens": _sum_opt_int([p["input_fresh_tokens"] for p in parsed_list]),
            "input_total_tokens": _sum_opt_int([p["input_total_tokens"] for p in parsed_list]),
            "cache_read_tokens": _sum_opt_int([p["cache_read_tokens"] for p in parsed_list]),
            "cache_write_tokens": _sum_opt_int([p["cache_write_tokens"] for p in parsed_list]),
            "output_tokens": _sum_opt_int([p["output_tokens"] for p in parsed_list]),
            "reasoning_tokens": _sum_opt_int([p["reasoning_tokens"] for p in parsed_list]),
            "total_tokens": _sum_opt_int([p["total_tokens"] for p in parsed_list]) if usage_complete else None,
            "cost_complete": cost_complete,
            "cost_usd": _sum_opt_float([p["cost_usd"] for p in parsed_list]) if cost_complete else None,
            "prefix_unchanged": sum(p["prefix_unchanged"] for p in parsed_list),
            "prefix_avoidable": sum(p["prefix_avoidable"] for p in parsed_list),
            "prefix_required": sum(p["prefix_required"] for p in parsed_list),
            "prefix_unknown": sum(p["prefix_unknown"] for p in parsed_list),
            "compaction_boundaries": sum(p["compaction_boundaries"] for p in parsed_list),
            "w5_cache_read_shares": [s for p in parsed_list for s in p["w5_cache_read_shares"]],
            "w10_cache_read_shares": [s for p in parsed_list for s in p["w10_cache_read_shares"]],
            "w5_unchanged_rereads": sum(p["w5_unchanged_rereads"] for p in parsed_list),
            "w10_unchanged_rereads": sum(p["w10_unchanged_rereads"] for p in parsed_list),
            "w5_repeated_searches": sum(p["w5_repeated_searches"] for p in parsed_list),
            "w10_repeated_searches": sum(p["w10_repeated_searches"] for p in parsed_list),
            "w5_missing_usage_attempts": sum(p["w5_missing_usage_attempts"] for p in parsed_list),
            "w10_missing_usage_attempts": sum(p["w10_missing_usage_attempts"] for p in parsed_list),
        },
        err_summary,
        reconciled_count,
    )


def collect_one_usage_report(
    server_binary: Path,
    isolated_svc: Path,
    session_id: str,
    prices_path: Path | None,
) -> tuple[dict[str, Any] | None, str | None]:
    """Run read-only `grapt-server usage` for one session before cleanup."""
    if not (isolated_svc / "database.sqlite3").is_file():
        return None, "database.sqlite3 absent in isolated service"
    cmd = [
        str(server_binary),
        "usage",
        "--service",
        str(isolated_svc),
        "--session",
        session_id,
    ]
    if prices_path is not None:
        cmd.extend(["--prices", str(prices_path)])
    try:
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=30, check=False)
    except (OSError, subprocess.TimeoutExpired) as exc:
        return None, f"grapt-server usage failed: {exc}"
    if proc.returncode != 0:
        detail = proc.stderr.strip()[:300] or proc.stdout.strip()[:300] or f"exit {proc.returncode}"
        return None, f"grapt-server usage exited {proc.returncode}: {detail}"
    try:
        parsed = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        return None, f"grapt-server usage returned invalid JSON: {exc}"
    if not isinstance(parsed, dict):
        return None, "grapt-server usage did not return a JSON object"
    return parsed, None


def collect_all_usage_reports(
    server_binary: Path,
    isolated_svc: Path,
    session_ids: list[str],
    prices_path: Path | None,
    *,
    enumeration_error: str | None = None,
) -> tuple[dict[str, Any] | None, str | None, int]:
    """Run `grapt-server usage` on every session in the isolated trial DB and sum them."""
    reports: dict[str, dict[str, Any]] = {}
    errors: dict[str, str] = {}
    for sid in session_ids:
        rep, err = collect_one_usage_report(server_binary, isolated_svc, sid, prices_path)
        if rep is not None:
            reports[sid] = rep
        if err is not None:
            errors[sid] = err
    return aggregate_session_reports(
        session_ids, reports, errors, enumeration_error=enumeration_error
    )


def resolve_server_binary(binary: Path, explicit: Path | None) -> Path:
    if explicit is not None:
        return explicit.resolve()
    sibling = binary.parent / ("grapt-server.exe" if os.name == "nt" else "grapt-server")
    if sibling.is_file():
        return sibling
    found = shutil.which("grapt-server")
    return Path(found) if found else sibling


def _failed_trial(
    arm: str,
    task_id: str,
    repeat: int,
    error: str,
) -> TrialResult:
    return TrialResult(
        arm=arm,
        task_id=task_id,
        repeat=repeat,
        session_id=None,
        sessions_total=0,
        sessions_reconciled=0,
        passed=False,
        exit_code=-1,
        verify_code=-1,
        wall_ms=0,
        turns=0,
        tool_calls=0,
        failed_tool_calls=0,
        edit_calls=0,
        failed_edit_calls=0,
        usage_report_ok=False,
        usage_complete=False,
        usage_status=None,
        reconciled_attempts=0,
        compaction_attempts=0,
        input_fresh_tokens=None,
        input_total_tokens=None,
        cache_read_tokens=None,
        cache_write_tokens=None,
        output_tokens=None,
        reasoning_tokens=None,
        total_tokens=None,
        cost_complete=False,
        cost_usd=None,
        prefix_unchanged=0,
        prefix_avoidable=0,
        prefix_required=0,
        prefix_unknown=0,
        compaction_boundaries=0,
        error=error,
    )


def run_trial(
    binary: Path,
    server_binary: Path,
    service_root: Path,
    model: str,
    arm: str,
    lens_arm: str,
    task: dict[str, Any],
    repeat: int,
    approval: str,
    timeout_s: int,
    prices_path: Path | None,
) -> TrialResult:
    task_id = str(task["id"])
    prompt = str(task["prompt"])
    setup_cmd = task.get("setup_cmd")
    verify_cmd = task.get("verify_cmd")
    template_dir = task.get("workspace")

    with tempfile.TemporaryDirectory(prefix=f"grapt-cc-ab-{arm}-{task_id}-r{repeat}-") as tmp:
        tmp_path = Path(tmp)
        work = tmp_path / "work"
        if template_dir:
            shutil.copytree(Path(template_dir).resolve(), work)
        else:
            work.mkdir(parents=True, exist_ok=True)
        if setup_cmd:
            try:
                setup = subprocess.run(
                    setup_cmd,
                    shell=True,
                    cwd=work,
                    capture_output=True,
                    text=True,
                    timeout=timeout_s,
                    check=False,
                )
            except subprocess.TimeoutExpired:
                return _failed_trial(arm, task_id, repeat, f"setup_cmd timed out after {timeout_s}s")
            if setup.returncode != 0:
                return _failed_trial(
                    arm,
                    task_id,
                    repeat,
                    f"setup_cmd failed ({setup.returncode}): {setup.stderr.strip()[:300]}",
                )

        isolated_svc = tmp_path / "service"
        clone_provider_profile(service_root, isolated_svc)

        env = os.environ.copy()
        env.update(arm_env_overrides(arm, lens_arm))
        cmd = [
            str(binary),
            "run",
            "--embedded",
            "--product",
            str(binary),
            "--model",
            model,
            "--jsonl",
            "--new",
            "--service",
            str(isolated_svc),
        ]
        if approval == "auto":
            cmd.append("--auto")
        cmd.extend(["--prompt", prompt])

        started = time.monotonic()
        err_msg: str | None = None
        exit_code = -1
        records: list[dict[str, Any]] = []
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
            exit_code = proc.returncode
            stdout = proc.stdout.strip()
            if stdout:
                try:
                    records = decode_json_stream(stdout)
                except json.JSONDecodeError as exc:
                    err_msg = f"invalid JSON output: {exc}"
            if proc.returncode != 0 and err_msg is None:
                err_msg = proc.stderr.strip()[:400] or f"exit {proc.returncode}"
        except subprocess.TimeoutExpired as exc:
            partial = (
                exc.stdout.decode("utf-8", errors="replace")
                if isinstance(exc.stdout, bytes)
                else (exc.stdout or "")
            )
            records = decode_json_stream_prefix(partial)
            err_msg = f"timed out after {timeout_s}s"
        wall_ms = int((time.monotonic() - started) * 1000)

        stream_metrics = extract_metrics(records)
        root_session_id, all_sessions, enum_err = enumerate_session_ids(records, isolated_svc)
        parsed, usage_err, sessions_reconciled = collect_all_usage_reports(
            server_binary,
            isolated_svc,
            all_sessions,
            prices_path,
            enumeration_error=enum_err,
        )

        verify_code = 0 if not verify_cmd else -1
        if exit_code == 0 and verify_cmd:
            try:
                v = subprocess.run(
                    verify_cmd,
                    shell=True,
                    cwd=work,
                    capture_output=True,
                    timeout=timeout_s,
                    check=False,
                )
                verify_code = v.returncode
            except subprocess.TimeoutExpired:
                verify_code = -1
                if err_msg is None:
                    err_msg = f"verify_cmd timed out after {timeout_s}s"
        passed = exit_code == 0 and verify_code == 0 and err_msg is None

        # Never fall back to unverified stream cost/usage as complete when grapt-server usage fails.
        return TrialResult(
            arm=arm,
            task_id=task_id,
            repeat=repeat,
            session_id=root_session_id,
            sessions_total=len(all_sessions),
            sessions_reconciled=sessions_reconciled,
            passed=passed,
            exit_code=exit_code,
            verify_code=verify_code,
            wall_ms=wall_ms,
            turns=stream_metrics["turns"],
            tool_calls=stream_metrics["tool_calls"],
            failed_tool_calls=stream_metrics["failed_tool_calls"],
            edit_calls=stream_metrics["edit_calls"],
            failed_edit_calls=stream_metrics["failed_edit_calls"],
            usage_report_ok=bool(parsed and parsed["usage_report_ok"]),
            usage_complete=bool(parsed and parsed["usage_complete"]),
            usage_status=parsed["usage_status"] if parsed else None,
            reconciled_attempts=parsed["reconciled_attempts"] if parsed else 0,
            compaction_attempts=parsed["compaction_attempts"] if parsed else 0,
            input_fresh_tokens=parsed["input_fresh_tokens"] if parsed else None,
            input_total_tokens=parsed["input_total_tokens"] if parsed else None,
            cache_read_tokens=parsed["cache_read_tokens"] if parsed else None,
            cache_write_tokens=parsed["cache_write_tokens"] if parsed else None,
            output_tokens=parsed["output_tokens"] if parsed else None,
            reasoning_tokens=parsed["reasoning_tokens"] if parsed else None,
            total_tokens=parsed["total_tokens"] if parsed else None,
            cost_complete=bool(parsed and parsed["cost_complete"]),
            cost_usd=parsed["cost_usd"] if parsed else None,
            prefix_unchanged=parsed["prefix_unchanged"] if parsed else 0,
            prefix_avoidable=parsed["prefix_avoidable"] if parsed else 0,
            prefix_required=parsed["prefix_required"] if parsed else 0,
            prefix_unknown=parsed["prefix_unknown"] if parsed else 0,
            compaction_boundaries=parsed["compaction_boundaries"] if parsed else 0,
            w5_cache_read_shares=parsed["w5_cache_read_shares"] if parsed else [],
            w10_cache_read_shares=parsed["w10_cache_read_shares"] if parsed else [],
            w5_unchanged_rereads=parsed["w5_unchanged_rereads"] if parsed else 0,
            w10_unchanged_rereads=parsed["w10_unchanged_rereads"] if parsed else 0,
            w5_repeated_searches=parsed["w5_repeated_searches"] if parsed else 0,
            w10_repeated_searches=parsed["w10_repeated_searches"] if parsed else 0,
            w5_missing_usage_attempts=parsed["w5_missing_usage_attempts"] if parsed else 0,
            w10_missing_usage_attempts=parsed["w10_missing_usage_attempts"] if parsed else 0,
            error=err_msg,
            usage_error=usage_err,
        )


def _mean_share(values: list[float]) -> float | None:
    return (sum(values) / len(values)) if values else None


def arm_summary(arm: str, results: list[TrialResult]) -> dict[str, Any]:
    rows = [r for r in results if r.arm == arm]
    total = len(rows)
    passed = sum(1 for r in rows if r.passed)
    usage_rows = sum(1 for r in rows if r.usage_complete and r.total_tokens is not None)
    cost_rows = sum(1 for r in rows if r.cost_complete and r.cost_usd is not None)
    usage_complete = total > 0 and usage_rows == total
    cost_complete = total > 0 and cost_rows == total
    total_tokens = (
        sum(r.total_tokens for r in rows if r.total_tokens is not None)
        if usage_complete
        else None
    )
    cost = sum(r.cost_usd for r in rows if r.cost_usd is not None) if cost_complete else None
    w5_shares = [s for r in rows for s in r.w5_cache_read_shares]
    w10_shares = [s for r in rows for s in r.w10_cache_read_shares]
    return {
        "arm": arm,
        "passed": passed,
        "total": total,
        "turns": sum(r.turns for r in rows),
        "wall_s": sum(r.wall_ms for r in rows) / 1000.0,
        "reconciled_attempts": sum(r.reconciled_attempts for r in rows),
        "compaction_attempts": sum(r.compaction_attempts for r in rows),
        "compaction_boundaries": sum(r.compaction_boundaries for r in rows),
        "usage_rows": usage_rows,
        "usage_complete": usage_complete,
        "total_tokens": total_tokens,
        "tokens_per_solve": (total_tokens / passed) if (total_tokens is not None and passed > 0) else None,
        "cost_rows": cost_rows,
        "cost_complete": cost_complete,
        "cost_usd": cost,
        "cost_per_solve": (cost / passed) if (cost is not None and passed > 0) else None,
        "input_fresh_tokens": _sum_opt_int([r.input_fresh_tokens for r in rows]),
        "input_total_tokens": _sum_opt_int([r.input_total_tokens for r in rows]),
        "cache_read_tokens": _sum_opt_int([r.cache_read_tokens for r in rows]),
        "cache_write_tokens": _sum_opt_int([r.cache_write_tokens for r in rows]),
        "output_tokens": _sum_opt_int([r.output_tokens for r in rows]),
        "prefix_unchanged": sum(r.prefix_unchanged for r in rows),
        "prefix_avoidable": sum(r.prefix_avoidable for r in rows),
        "prefix_required": sum(r.prefix_required for r in rows),
        "prefix_unknown": sum(r.prefix_unknown for r in rows),
        "w5_cache_read_share": _mean_share(w5_shares),
        "w10_cache_read_share": _mean_share(w10_shares),
        "w5_unchanged_rereads": sum(r.w5_unchanged_rereads for r in rows),
        "w10_unchanged_rereads": sum(r.w10_unchanged_rereads for r in rows),
        "w5_repeated_searches": sum(r.w5_repeated_searches for r in rows),
        "w10_repeated_searches": sum(r.w10_repeated_searches for r in rows),
    }


def summarize(
    arms: list[str],
    results: list[TrialResult],
    *,
    allow_noop_compiler_arms: bool = False,
) -> str:
    lines: list[str] = []
    if allow_noop_compiler_arms:
        lines.append(
            "WARNING: --allow-noop-compiler-arms is active; compiler/both arms may be no-ops."
        )
    lines.extend([
        "| Arm | Pass | Turns | Wall (s) | Compactions | Avoid/Req/Unk Breaks | 5c/10c Cache Share | Reread/Search (10c) | Tok/Solve | $/Solve |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
    ])
    for arm in arms:
        m = arm_summary(arm, results)
        w5 = f"{100.0 * m['w5_cache_read_share']:.1f}%" if m["w5_cache_read_share"] is not None else "n/a"
        w10 = f"{100.0 * m['w10_cache_read_share']:.1f}%" if m["w10_cache_read_share"] is not None else "n/a"
        tps = f"{m['tokens_per_solve']:.0f}" if m["tokens_per_solve"] is not None else f"n/a ({m['usage_rows']}/{m['total']})"
        cps = f"{m['cost_per_solve']:.4f}" if m["cost_per_solve"] is not None else f"n/a ({m['cost_rows']}/{m['total']})"
        breaks = f"{m['prefix_avoidable']}/{m['prefix_required']}/{m['prefix_unknown']}"
        rework = f"{m['w10_unchanged_rereads']}/{m['w10_repeated_searches']}"
        lines.append(
            f"| `{arm}` | {m['passed']}/{m['total']} | {m['turns']} | {m['wall_s']:.1f} | "
            f"{m['compaction_boundaries']} ({m['compaction_attempts']}c) | {breaks} | "
            f"{w5}/{w10} | {rework} | {tps} | {cps} |"
        )
    return "\n".join(lines)


def self_test() -> int:
    """Verify default compiler-arm refusal, honest usage/cost/subagent aggregation, and 2x2 table."""
    assert arm_env_overrides("baseline", "auto") == {
        "GRAPT_TOOL_LENS": "canonical",
        "GRAPT_CONTEXT_COMPILER": "baseline",
    }
    assert arm_env_overrides("both", "openai-shell") == {
        "GRAPT_TOOL_LENS": "openai-shell",
        "GRAPT_CONTEXT_COMPILER": "compiler",
    }

    # Default refusal when binary does not advertise Context Compiler support.
    for arm_list in (["compiler"], ["both"], ["baseline", "lens", "compiler", "both"]):
        refused = False
        try:
            validate_compiler_arms(arm_list, Path("/bin/false"), False, compiler_supported=False)
        except ValueError as exc:
            refused = "--allow-noop-compiler-arms" in str(exc)
        assert refused, f"expected {arm_list} to be refused without compiler support"
    # Baseline/lens allowed without compiler support; compiler/both allowed with override or support.
    validate_compiler_arms(["baseline", "lens"], Path("/bin/false"), False, compiler_supported=False)
    validate_compiler_arms(["baseline", "lens", "compiler", "both"], Path("/bin/false"), True, compiler_supported=False)
    validate_compiler_arms(["baseline", "lens", "compiler", "both"], Path("/bin/false"), False, compiler_supported=True)

    # Report 1: full reconciled report with terminal usage + terminal_usage=True.
    term_field = lambda n: {"status": "observed", "tokens": n, "phase": "terminal"}  # noqa: E731
    rep_root = {
        "schema": "secode.session-accounting.v1",
        "session_totals": {"status": "complete"},
        "observed_subtotals": {
            "input_fresh": {"tokens": 1200, "unavailable_attempts": 0},
            "input_total": {"tokens": 5200, "unavailable_attempts": 0},
            "cache_read": {"tokens": 3500, "unavailable_attempts": 0},
            "cache_write": {"tokens": 500, "unavailable_attempts": 0},
            "output": {"tokens": 400, "unavailable_attempts": 0},
            "reasoning": {"tokens": 80, "unavailable_attempts": 0},
        },
        "attempts": [
            {
                "attempt": "a1",
                "operation": "assistant",
                "terminal_request_observed": True,
                "usage_outcome": {"status": "observed"},
                "usage": {
                    "input_total": term_field(4000),
                    "input_fresh": term_field(1000),
                    "cache_read": term_field(2500),
                    "cache_write": term_field(500),
                    "output": term_field(300),
                },
                "cost": {"status": "estimated", "usd": 0.03, "terminal_usage": True},
            },
            {
                "attempt": "a2",
                "operation": "compaction",
                "terminal_request_observed": True,
                "usage_outcome": {"status": "observed"},
                "usage": {
                    "input_total": term_field(1200),
                    "input_fresh": term_field(200),
                    "cache_read": term_field(1000),
                    "cache_write": term_field(0),
                    "output": term_field(100),
                },
                "cost": {"status": "estimated", "usd": 0.01, "terminal_usage": True},
            },
            {"attempt": "a3", "operation": "cache-refresh", "usage_outcome": {"status": "unbilled"}, "cost": {"status": "unavailable"}},
        ],
        "compaction_recovery": {
            "reconciled_attempts": {"total_unique": 3, "coding": 1, "compaction": 1, "cache_refresh": 1, "unknown": 0},
            "prefix_breaks": {"unchanged": 4, "avoidable": 1, "required": 1, "unknown": 0},
            "boundaries": [
                {
                    "seq": 20,
                    "window_5": {"cache_read_share": 0.8, "unchanged_reread_count": 1, "repeated_search_count": 2, "missing_usage_attempts": 0},
                    "window_10": {"cache_read_share": None, "unchanged_reread_count": 1, "repeated_search_count": 2, "missing_usage_attempts": 1},
                }
            ],
        },
    }
    parsed_root = parse_usage_report(rep_root)
    assert parsed_root["usage_complete"] and parsed_root["total_tokens"] == 5600, parsed_root
    assert parsed_root["cost_complete"] and abs(parsed_root["cost_usd"] - 0.04) < 1e-9

    # Report 2: provider reporting input_total without input_fresh (must NOT drop input to 0!).
    rep_child = {
        "schema": "secode.session-accounting.v1",
        "session_totals": {"status": "complete"},
        "observed_subtotals": {
            "input_fresh": {"tokens": None, "unavailable_attempts": 1},
            "input_total": {"tokens": 1000, "unavailable_attempts": 0},
            "cache_read": {"tokens": None, "unavailable_attempts": 1},
            "cache_write": {"tokens": None, "unavailable_attempts": 1},
            "output": {"tokens": 200, "unavailable_attempts": 0},
            "reasoning": {"tokens": None, "unavailable_attempts": 1},
        },
        "attempts": [
            {
                "attempt": "c1",
                "operation": "assistant",
                "terminal_request_observed": True,
                "usage_outcome": {"status": "observed"},
                "usage": {"input_total": term_field(1000), "output": term_field(200)},
                "cost": {"status": "estimated", "usd": 0.01, "terminal_usage": True},
            },
        ],
        "compaction_recovery": {
            "reconciled_attempts": {"total_unique": 1, "coding": 1, "compaction": 0, "cache_refresh": 0, "unknown": 0},
            "prefix_breaks": {"unchanged": 0, "avoidable": 0, "required": 0, "unknown": 0},
            "boundaries": [],
        },
    }
    parsed_child = parse_usage_report(rep_child)
    assert parsed_child["usage_complete"] and parsed_child["total_tokens"] == 1200, parsed_child
    assert parsed_child["input_fresh_tokens"] is None

    # Missing cache_write without input_total must NOT treat cache_write=None as 0.
    rep_missing_cw = {
        "schema": "secode.session-accounting.v1",
        "session_totals": {"status": "complete"},
        "observed_subtotals": {
            "input_fresh": {"tokens": 100, "unavailable_attempts": 0},
            "input_total": {"tokens": None, "unavailable_attempts": 1},
            "cache_read": {"tokens": 50, "unavailable_attempts": 0},
            "cache_write": {"tokens": None, "unavailable_attempts": 1},
            "output": {"tokens": 10, "unavailable_attempts": 0},
            "reasoning": {"tokens": None, "unavailable_attempts": 1},
        },
        "attempts": [
            {
                "attempt": "cw1",
                "operation": "assistant",
                "terminal_request_observed": True,
                "usage_outcome": {"status": "observed"},
                "usage": {
                    "input_fresh": term_field(100),
                    "cache_read": term_field(50),
                    "cache_write": {"status": "unavailable", "reason": "not-observed"},
                    "output": term_field(10),
                },
                "cost": {"status": "unavailable"},
            },
        ],
        "compaction_recovery": {"reconciled_attempts": {"total_unique": 1}, "prefix_breaks": {}, "boundaries": []},
    }
    parsed_missing_cw = parse_usage_report(rep_missing_cw)
    assert not parsed_missing_cw["usage_complete"] and parsed_missing_cw["total_tokens"] is None, parsed_missing_cw

    # Non-terminal usage (terminal_usage=False OR during-stream phase) keeps usage_complete & cost_complete False.
    rep_nonterminal = json.loads(json.dumps(rep_child))
    rep_nonterminal["attempts"][0]["cost"]["terminal_usage"] = False
    parsed_nonterminal = parse_usage_report(rep_nonterminal)
    assert not parsed_nonterminal["cost_complete"] and not parsed_nonterminal["usage_complete"]

    rep_stream_only = json.loads(json.dumps(rep_child))
    rep_stream_only["attempts"][0]["cost"] = {"status": "unavailable"}
    rep_stream_only["attempts"][0]["usage"]["output"]["phase"] = "during-stream"
    parsed_stream = parse_usage_report(rep_stream_only)
    assert not parsed_stream["usage_complete"] and parsed_stream["total_tokens"] is None

    # SQLite error during session enumeration must surface and invalidate usage/cost completeness.
    with tempfile.TemporaryDirectory(prefix="grapt-cc-ab-corrupt-") as bad_tmp:
        (Path(bad_tmp) / "database.sqlite3").write_bytes(b"not a sqlite database")
        _, bad_sessions, bad_enum_err = enumerate_session_ids([{"session": "ses_root"}], Path(bad_tmp))
        assert bad_enum_err is not None and bad_sessions == ["ses_root"]
        agg_enum, err_enum, _ = aggregate_session_reports(
            bad_sessions, {"ses_root": rep_root}, {}, enumeration_error=bad_enum_err
        )
        assert err_enum and "session enumeration failed" in err_enum and agg_enum is not None
        assert not agg_enum["usage_complete"] and not agg_enum["cost_complete"]

    # Multi-session aggregation sums root + child; child failure marks trial incomplete.
    agg_ok, err_ok, cnt_ok = aggregate_session_reports(
        ["ses_root", "ses_child"],
        {"ses_root": rep_root, "ses_child": rep_child},
        {},
    )
    assert err_ok is None and cnt_ok == 2 and agg_ok is not None
    assert agg_ok["usage_complete"] and agg_ok["total_tokens"] == 6800
    assert agg_ok["cost_complete"] and abs(agg_ok["cost_usd"] - 0.05) < 1e-9

    agg_bad, err_bad, cnt_bad = aggregate_session_reports(
        ["ses_root", "ses_child"],
        {"ses_root": rep_root},
        {"ses_child": "usage exited 2"},
    )
    assert err_bad and "ses_child" in err_bad and cnt_bad == 1 and agg_bad is not None
    assert not agg_bad["usage_complete"] and not agg_bad["cost_complete"] and agg_bad["total_tokens"] is None

    # Verify full 2x2 table formatting and timeout guard on setup_cmd.
    with tempfile.TemporaryDirectory(prefix="grapt-cc-ab-selftest-") as tmp:
        timed = run_trial(
            binary=Path("/bin/false"),
            server_binary=Path("/bin/false"),
            service_root=Path(tmp),
            model="test/model",
            arm="baseline",
            lens_arm="auto",
            task={"id": "t_timeout", "prompt": "hi", "setup_cmd": "sleep 2"},
            repeat=1,
            approval="auto",
            timeout_s=1,
            prices_path=None,
        )
        assert not timed.passed and "setup_cmd timed out" in (timed.error or ""), timed

    rows = [
        TrialResult(
            arm=arm,
            task_id="t1",
            repeat=1,
            session_id="ses_root",
            sessions_total=2,
            sessions_reconciled=2,
            passed=True,
            exit_code=0,
            verify_code=0,
            wall_ms=1500,
            turns=4,
            tool_calls=5,
            failed_tool_calls=0,
            edit_calls=1,
            failed_edit_calls=0,
            usage_report_ok=True,
            usage_complete=True,
            usage_status="complete",
            reconciled_attempts=4,
            compaction_attempts=1,
            input_fresh_tokens=1200,
            input_total_tokens=6200,
            cache_read_tokens=3500,
            cache_write_tokens=500,
            output_tokens=600,
            reasoning_tokens=80,
            total_tokens=6800,
            cost_complete=True,
            cost_usd=0.05,
            prefix_unchanged=4,
            prefix_avoidable=1,
            prefix_required=1,
            prefix_unknown=0,
            compaction_boundaries=1,
            w5_cache_read_shares=[0.8],
            w10_cache_read_shares=[],
            w5_unchanged_rereads=1,
            w10_unchanged_rereads=1,
            w5_repeated_searches=2,
            w10_repeated_searches=2,
        )
        for arm in VALID_ARMS
    ]
    table = summarize(list(VALID_ARMS), rows)
    assert "80.0%/n/a" in table and "6800" in table and "0.0500" in table, table
    assert "--allow-noop-compiler-arms" not in table
    banner_table = summarize(list(VALID_ARMS), rows, allow_noop_compiler_arms=True)
    assert "--allow-noop-compiler-arms" in banner_table
    assert pct(1, 2) == "50.0%"
    print("CONTEXT COMPILER 2x2 SELF-TEST OK")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Run live 2x2 ToolLens x Context Compiler A/B benchmark with grapt-server usage reconciliation."
    )
    parser.add_argument("--self-test", action="store_true", help="Run built-in self-test")
    parser.add_argument("--binary", type=Path, help="Path to grapt binary")
    parser.add_argument("--server-binary", type=Path, default=None, help="Path to grapt-server binary (default: sibling of --binary)")
    parser.add_argument("--service", type=Path, help="Existing file-backed API-key provider service root")
    parser.add_argument("--model", help="Provider/model coordinate")
    parser.add_argument("--manifest", type=Path, help="JSON task manifest path")
    parser.add_argument(
        "--arms",
        default="baseline,lens,compiler,both",
        help="Comma-separated arms from: baseline,lens,compiler,both",
    )
    parser.add_argument(
        "--lens-arm",
        default="auto",
        help="GRAPT_TOOL_LENS value for `lens` and `both` arms (default: auto)",
    )
    parser.add_argument(
        "--allow-noop-compiler-arms",
        action="store_true",
        help="Allow `compiler`/`both` arms even when `--binary` does not advertise Context Compiler support (debug only)",
    )
    parser.add_argument("--prices", type=Path, default=None, help="Optional price policy JSON passed to grapt-server usage")
    parser.add_argument("--approval", choices=("auto", "none"), default="auto", help="Headless permission approval mode")
    parser.add_argument("--repeats", type=int, default=1, help="Number of counterbalanced repetitions per task")
    parser.add_argument("--timeout", type=int, default=300, help="Per-task/setup/verify timeout in seconds")
    parser.add_argument("--out", type=Path, default=None, help="Optional JSON report output path")
    args = parser.parse_args(argv)

    if args.self_test:
        return self_test()

    for req in ("binary", "service", "model", "manifest"):
        if getattr(args, req) is None:
            raise SystemExit(f"--{req} is required unless --self-test is set")

    arms = [a.strip() for a in args.arms.split(",") if a.strip()]
    if not arms or any(a not in VALID_ARMS for a in arms):
        raise SystemExit(f"--arms must be a non-empty subset of {','.join(VALID_ARMS)}")
    if args.repeats < 1:
        raise SystemExit("--repeats must be >= 1")

    binary = args.binary.resolve()
    try:
        validate_compiler_arms(arms, binary, args.allow_noop_compiler_arms)
    except ValueError as exc:
        raise SystemExit(str(exc)) from exc

    server_binary = resolve_server_binary(binary, args.server_binary)
    service = args.service.resolve()
    prices = args.prices.resolve() if args.prices is not None else None
    tasks = json.loads(args.manifest.resolve().read_text(encoding="utf-8"))
    if not isinstance(tasks, list) or not tasks:
        raise SystemExit("manifest must be a non-empty JSON list of task objects")

    with tempfile.TemporaryDirectory(prefix="grapt-cc-ab-preflight-") as tmp:
        try:
            clone_provider_profile(service, Path(tmp) / "service")
        except ValueError as exc:
            raise SystemExit(f"preflight failed: {exc}") from exc

    results: list[TrialResult] = []
    for rep in range(1, args.repeats + 1):
        for idx, task in enumerate(tasks):
            shift = (idx + rep - 1) % len(arms)
            ordered_arms = arms[shift:] + arms[:shift]
            for arm in ordered_arms:
                res = run_trial(
                    binary=binary,
                    server_binary=server_binary,
                    service_root=service,
                    model=args.model,
                    arm=arm,
                    lens_arm=args.lens_arm,
                    task=task,
                    repeat=rep,
                    approval=args.approval,
                    timeout_s=args.timeout,
                    prices_path=prices,
                )
                results.append(res)
                status = "PASS" if res.passed else "FAIL"
                usage_tag = (
                    f"usage:complete({res.sessions_reconciled}/{res.sessions_total})"
                    if res.usage_complete
                    else f"usage:incomplete({res.usage_error or res.usage_status})"
                )
                print(
                    f"[r{rep} {arm}] {res.task_id}: {status} ({res.wall_ms}ms, {res.turns} turns, "
                    f"cmp={res.compaction_boundaries}, avoid_brk={res.prefix_avoidable}, {usage_tag})",
                    flush=True,
                )

    print()
    print(summarize(arms, results, allow_noop_compiler_arms=args.allow_noop_compiler_arms))
    if args.out is not None:
        out_path = args.out.resolve()
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(
            json.dumps(
                {
                    "model": args.model,
                    "lens_arm": args.lens_arm,
                    "repeats": args.repeats,
                    "arms": arms,
                    "allow_noop_compiler_arms": args.allow_noop_compiler_arms,
                    "summary": [arm_summary(arm, results) for arm in arms],
                    "results": [asdict(r) for r in results],
                },
                indent=2,
            )
            + "\n",
            encoding="utf-8",
        )
    return 1 if results and all(not r.passed for r in results) else 0


if __name__ == "__main__":
    raise SystemExit(main())
