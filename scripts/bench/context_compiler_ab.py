#!/usr/bin/env python3
"""Live 2x2 A/B benchmark runner for ToolLens x Context Compiler.

Evaluates `--arms baseline,lens,compiler,both` across a JSON task manifest using
isolated durable temp services cloned safely from a file-backed API-key profile
(reusing `tool_lens_ab.py`'s OAuth refusal and counterbalanced repeat order).

Before cleaning up each isolated temp service, invokes:
    grapt-server usage --service <isolated_svc> --session <session_id>
so every trial captures reconciled total tokens and estimated USD cost across
coding, compaction summary, retry, and cache-refresh attempts, plus prefix-break
counts and 5-/10-call post-compaction recovery stats. All failures stay visible.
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


@dataclass
class TrialResult:
    arm: str
    task_id: str
    repeat: int
    session_id: str | None
    passed: bool
    exit_code: int
    verify_code: int
    wall_ms: int
    turns: int
    tool_calls: int
    failed_tool_calls: int
    edit_calls: int
    failed_edit_calls: int
    # Reconciled telemetry from `grapt-server usage` (coding + compaction + refresh + retries)
    usage_report_ok: bool
    usage_status: str | None
    reconciled_attempts: int
    compaction_attempts: int
    input_fresh_tokens: int
    input_total_tokens: int
    cache_read_tokens: int
    cache_write_tokens: int
    output_tokens: int
    reasoning_tokens: int
    cost_complete: bool
    cost_usd: float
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


def extract_session_id(records: list[dict[str, Any]], service_dir: Path) -> str | None:
    """Extract the created session ID from JSONL output, falling back to read-only SQLite."""
    for rec in records:
        for key in ("session", "sessionID", "sessionId"):
            val = rec.get(key)
            if isinstance(val, str) and val.startswith("ses_"):
                return val
    db_path = service_dir / "database.sqlite3"
    if not db_path.is_file():
        return None
    try:
        conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
        try:
            row = conn.execute(
                "SELECT aggregate_id FROM event WHERE aggregate_family = 'session' ORDER BY seq DESC LIMIT 1"
            ).fetchone()
            if row and isinstance(row[0], str) and row[0]:
                return row[0]
        finally:
            conn.close()
    except sqlite3.Error:
        return None
    return None


def parse_usage_report(report: dict[str, Any]) -> dict[str, Any]:
    """Extract reconciled totals, cost, prefix breaks, and 5/10-call recovery metrics."""
    subtotals = report.get("observed_subtotals")
    if not isinstance(subtotals, dict):
        subtotals = {}

    def sub_tokens(name: str) -> int:
        entry = subtotals.get(name)
        if isinstance(entry, dict) and isinstance(entry.get("tokens"), int):
            return int(entry["tokens"])
        return 0

    attempts = report.get("attempts")
    if not isinstance(attempts, list):
        attempts = []

    cost_usd = 0.0
    priced_attempts = 0
    billable_attempts = 0
    for att in attempts:
        if not isinstance(att, dict):
            continue
        outcome = att.get("usage_outcome")
        if isinstance(outcome, dict) and outcome.get("status") == "unbilled":
            continue
        billable_attempts += 1
        cost = att.get("cost")
        if isinstance(cost, dict) and cost.get("status") == "estimated" and isinstance(cost.get("usd"), (int, float)):
            cost_usd += float(cost["usd"])
            priced_attempts += 1

    cost_complete = billable_attempts > 0 and priced_attempts == billable_attempts
    session_totals = report.get("session_totals")
    usage_status = session_totals.get("status") if isinstance(session_totals, dict) else None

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
        "usage_status": usage_status if isinstance(usage_status, str) else None,
        "reconciled_attempts": int(rec_att.get("total_unique") or len(attempts)),
        "compaction_attempts": int(rec_att.get("compaction") or 0),
        "input_fresh_tokens": sub_tokens("input_fresh"),
        "input_total_tokens": sub_tokens("input_total"),
        "cache_read_tokens": sub_tokens("cache_read"),
        "cache_write_tokens": sub_tokens("cache_write"),
        "output_tokens": sub_tokens("output"),
        "reasoning_tokens": sub_tokens("reasoning"),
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


def collect_usage_report(
    server_binary: Path,
    isolated_svc: Path,
    session_id: str | None,
    prices_path: Path | None,
) -> tuple[dict[str, Any] | None, str | None]:
    """Run read-only `grapt-server usage` before the isolated temp service is cleaned up."""
    if not session_id:
        return None, "session id absent; skipped grapt-server usage"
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


def resolve_server_binary(binary: Path, explicit: Path | None) -> Path:
    if explicit is not None:
        return explicit.resolve()
    sibling = binary.parent / ("grapt-server.exe" if os.name == "nt" else "grapt-server")
    if sibling.is_file():
        return sibling
    found = shutil.which("grapt-server")
    return Path(found) if found else sibling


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
            setup = subprocess.run(setup_cmd, shell=True, cwd=work, capture_output=True, text=True, check=False)
            if setup.returncode != 0:
                return TrialResult(
                    arm=arm,
                    task_id=task_id,
                    repeat=repeat,
                    session_id=None,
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
                    usage_status=None,
                    reconciled_attempts=0,
                    compaction_attempts=0,
                    input_fresh_tokens=0,
                    input_total_tokens=0,
                    cache_read_tokens=0,
                    cache_write_tokens=0,
                    output_tokens=0,
                    reasoning_tokens=0,
                    cost_complete=False,
                    cost_usd=0.0,
                    prefix_unchanged=0,
                    prefix_avoidable=0,
                    prefix_required=0,
                    prefix_unknown=0,
                    compaction_boundaries=0,
                    error=f"setup_cmd failed ({setup.returncode}): {setup.stderr.strip()[:300]}",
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
        session_id = extract_session_id(records, isolated_svc)
        usage_report, usage_err = collect_usage_report(server_binary, isolated_svc, session_id, prices_path)
        parsed = parse_usage_report(usage_report) if usage_report is not None else None

        verify_code = 0 if not verify_cmd else -1
        if exit_code == 0 and verify_cmd:
            v = subprocess.run(verify_cmd, shell=True, cwd=work, capture_output=True, check=False)
            verify_code = v.returncode
        passed = exit_code == 0 and verify_code == 0 and err_msg is None

        return TrialResult(
            arm=arm,
            task_id=task_id,
            repeat=repeat,
            session_id=session_id,
            passed=passed,
            exit_code=exit_code,
            verify_code=verify_code,
            wall_ms=wall_ms,
            turns=stream_metrics["turns"],
            tool_calls=stream_metrics["tool_calls"],
            failed_tool_calls=stream_metrics["failed_tool_calls"],
            edit_calls=stream_metrics["edit_calls"],
            failed_edit_calls=stream_metrics["failed_edit_calls"],
            usage_report_ok=parsed is not None,
            usage_status=parsed["usage_status"] if parsed else None,
            reconciled_attempts=parsed["reconciled_attempts"] if parsed else 0,
            compaction_attempts=parsed["compaction_attempts"] if parsed else 0,
            input_fresh_tokens=parsed["input_fresh_tokens"] if parsed else stream_metrics["input_tokens"],
            input_total_tokens=parsed["input_total_tokens"] if parsed else 0,
            cache_read_tokens=parsed["cache_read_tokens"] if parsed else stream_metrics["cache_read_tokens"],
            cache_write_tokens=parsed["cache_write_tokens"] if parsed else stream_metrics["cache_write_tokens"],
            output_tokens=parsed["output_tokens"] if parsed else stream_metrics["output_tokens"],
            reasoning_tokens=parsed["reasoning_tokens"] if parsed else stream_metrics["reasoning_tokens"],
            cost_complete=parsed["cost_complete"] if parsed else stream_metrics["cost_present"],
            cost_usd=parsed["cost_usd"] if parsed else stream_metrics["cost_usd"],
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
    usage_rows = sum(1 for r in rows if r.usage_report_ok)
    cost_rows = sum(1 for r in rows if r.cost_complete)
    usage_complete = total > 0 and usage_rows == total
    cost_complete = total > 0 and cost_rows == total
    inp_fresh = sum(r.input_fresh_tokens for r in rows)
    cr = sum(r.cache_read_tokens for r in rows)
    cw = sum(r.cache_write_tokens for r in rows)
    out = sum(r.output_tokens for r in rows)
    total_tokens = inp_fresh + cr + cw + out
    cost = sum(r.cost_usd for r in rows)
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
        "tokens_per_solve": (total_tokens / passed) if (usage_complete and passed > 0) else None,
        "cost_rows": cost_rows,
        "cost_complete": cost_complete,
        "cost_usd": cost,
        "cost_per_solve": (cost / passed) if (cost_complete and passed > 0) else None,
        "cache_read_tokens": cr,
        "cache_write_tokens": cw,
        "input_fresh_tokens": inp_fresh,
        "output_tokens": out,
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


def summarize(arms: list[str], results: list[TrialResult]) -> str:
    lines = [
        "| Arm | Pass | Turns | Wall (s) | Compactions | Avoid/Req/Unk Breaks | 5c/10c Cache Share | Reread/Search (10c) | Tok/Solve | $/Solve |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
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
    """Verify 2x2 arm env matrix, usage report parsing, null share preservation, and table output."""
    assert arm_env_overrides("baseline", "auto") == {
        "GRAPT_TOOL_LENS": "canonical",
        "GRAPT_CONTEXT_COMPILER": "baseline",
    }
    assert arm_env_overrides("lens", "openai-shell") == {
        "GRAPT_TOOL_LENS": "openai-shell",
        "GRAPT_CONTEXT_COMPILER": "baseline",
    }
    assert arm_env_overrides("compiler", "auto") == {
        "GRAPT_TOOL_LENS": "canonical",
        "GRAPT_CONTEXT_COMPILER": "compiler",
    }
    assert arm_env_overrides("both", "auto") == {
        "GRAPT_TOOL_LENS": "auto",
        "GRAPT_CONTEXT_COMPILER": "compiler",
    }

    sample_report = {
        "schema": "secode.session-accounting.v1",
        "session_totals": {"status": "complete"},
        "observed_subtotals": {
            "input_fresh": {"tokens": 1200},
            "input_total": {"tokens": 5200},
            "cache_read": {"tokens": 3500},
            "cache_write": {"tokens": 500},
            "output": {"tokens": 400},
            "reasoning": {"tokens": 80},
        },
        "attempts": [
            {"attempt": "a1", "operation": "assistant", "usage_outcome": {"status": "observed"}, "cost": {"status": "estimated", "usd": 0.03}},
            {"attempt": "a2", "operation": "compaction", "usage_outcome": {"status": "observed"}, "cost": {"status": "estimated", "usd": 0.01}},
            {"attempt": "a3", "operation": "cache-refresh", "usage_outcome": {"status": "unbilled"}, "cost": {"status": "unavailable"}},
        ],
        "compaction_recovery": {
            "reconciled_attempts": {"total_unique": 3, "coding": 1, "compaction": 1, "cache_refresh": 1, "unknown": 0},
            "prefix_breaks": {"unchanged": 4, "avoidable": 1, "required": 1, "unknown": 0, "required_by_reason": {"compaction": 1}},
            "boundaries": [
                {
                    "seq": 20,
                    "window_5": {"cache_read_share": 0.8, "unchanged_reread_count": 1, "repeated_search_count": 2, "missing_usage_attempts": 0},
                    "window_10": {"cache_read_share": None, "unchanged_reread_count": 1, "repeated_search_count": 2, "missing_usage_attempts": 1},
                }
            ],
        },
    }
    parsed = parse_usage_report(sample_report)
    assert parsed["reconciled_attempts"] == 3 and parsed["compaction_attempts"] == 1
    assert parsed["cost_complete"] and abs(parsed["cost_usd"] - 0.04) < 1e-9
    assert parsed["prefix_avoidable"] == 1 and parsed["prefix_required"] == 1
    assert parsed["w5_cache_read_shares"] == [0.8] and parsed["w10_cache_read_shares"] == []
    assert parsed["w10_unchanged_rereads"] == 1 and parsed["w10_repeated_searches"] == 2

    rows = [
        TrialResult(
            arm="both",
            task_id="t1",
            repeat=1,
            session_id="ses_1",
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
            usage_status="complete",
            reconciled_attempts=3,
            compaction_attempts=1,
            input_fresh_tokens=1200,
            input_total_tokens=5200,
            cache_read_tokens=3500,
            cache_write_tokens=500,
            output_tokens=400,
            reasoning_tokens=80,
            cost_complete=True,
            cost_usd=0.04,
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
    ]
    table = summarize(["both"], rows)
    assert "80.0%/n/a" in table and "1/1/0" in table and "0.0400" in table, table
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
    parser.add_argument("--prices", type=Path, default=None, help="Optional price policy JSON passed to grapt-server usage")
    parser.add_argument("--approval", choices=("auto", "none"), default="auto", help="Headless permission approval mode")
    parser.add_argument("--repeats", type=int, default=1, help="Number of counterbalanced repetitions per task")
    parser.add_argument("--timeout", type=int, default=300, help="Per-task timeout in seconds")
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
                usage_tag = "usage:ok" if res.usage_report_ok else f"usage:err({res.usage_error})"
                print(
                    f"[r{rep} {arm}] {res.task_id}: {status} ({res.wall_ms}ms, {res.turns} turns, "
                    f"cmp={res.compaction_boundaries}, avoid_brk={res.prefix_avoidable}, {usage_tag})",
                    flush=True,
                )

    print()
    print(summarize(arms, results))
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
