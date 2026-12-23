#!/usr/bin/env python3
"""Repeatable A/B benchmark harness comparing Grapt ToolLens arms against canonical.

Runs a JSON task manifest across candidate ToolLens arms (for example
`canonical`, `openai`, `openai-shell`) via `grapt run --jsonl`, supporting both
isolated durable temp-service runs (which exercise `exec_command`/`write_stdin`)
and `--ephemeral` runs. Deduplicates assistant messages by ID to report pass
rate, turns, wall time, edit retry rate, invalid tool call rate, token usage,
cache hit rate, and estimated USD cost.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import tempfile
import time
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any

EDIT_TOOLS = frozenset({"edit", "write", "patch", "apply_patch", "edit_notebook", "Edit", "Write"})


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


def extract_metrics(records: list[dict[str, Any]]) -> dict[str, Any]:
    """Deduplicate assistant messages by ID and compute turns, usage, cost, and tool error rates."""
    assistants: dict[str, dict[str, Any]] = {}
    for rec in records:
        rows = rec.get("data")
        if not isinstance(rows, list):
            rows = rec.get("messages")
        if not isinstance(rows, list):
            continue
        for msg in rows:
            if isinstance(msg, dict) and msg.get("type") == "assistant" and isinstance(msg.get("id"), str):
                assistants[msg["id"]] = msg

    usage_present = False
    cost_present = False
    inp = out = reasoning = cache_read = cache_write = 0
    cost_usd = 0.0
    tools: dict[str, tuple[str, bool]] = {}

    for msg in assistants.values():
        tokens = msg.get("tokens")
        observed = msg.get("observedUsage")
        if isinstance(tokens, dict):
            usage_present = True
            inp += int(tokens.get("input") or 0)
            out += int(tokens.get("output") or 0)
            reasoning += int(tokens.get("reasoning") or 0)
            cache = tokens.get("cache") if isinstance(tokens.get("cache"), dict) else {}
            cache_read += int(cache.get("read") or 0)
            cache_write += int(cache.get("write") or 0)
        elif isinstance(observed, dict):
            usage_present = True
            fresh = observed.get("inputFresh")
            total = observed.get("inputTotal")
            inp += int(fresh if fresh is not None else (total if total is not None else 0))
            out += int(observed.get("output") or 0)
            reasoning += int(observed.get("reasoning") or 0)
            cache_read += int(observed.get("cacheRead") or 0)
            cache_write += int(observed.get("cacheWrite") or 0)

        if isinstance(msg.get("cost"), (int, float)):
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
                failed = state.get("status") == "error"
                tools[call_id] = (name, failed)

    tool_calls = len(tools)
    failed_tool_calls = sum(1 for _, failed in tools.values() if failed)
    edit_calls = sum(1 for name, _ in tools.values() if name in EDIT_TOOLS)
    failed_edit_calls = sum(1 for name, failed in tools.values() if name in EDIT_TOOLS and failed)

    return {
        "turns": len(assistants),
        "tool_calls": tool_calls,
        "failed_tool_calls": failed_tool_calls,
        "edit_calls": edit_calls,
        "failed_edit_calls": failed_edit_calls,
        "usage_present": usage_present,
        "input_tokens": inp,
        "output_tokens": out,
        "reasoning_tokens": reasoning,
        "cache_read_tokens": cache_read,
        "cache_write_tokens": cache_write,
        "cost_present": cost_present,
        "cost_usd": cost_usd,
    }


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
                "use a dedicated API-key benchmark profile or --mode ephemeral"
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
                        "use a dedicated API-key benchmark profile or --mode ephemeral"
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
        if approval == "auto":
            cmd.append("--auto")
        if mode == "ephemeral":
            cmd.extend(["--ephemeral", "--service", str(service_root), "--tool-lens", arm])
        else:
            isolated_svc = tmp_path / "service"
            clone_provider_profile(service_root, isolated_svc)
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
            return TaskResult(
                arm=arm,
                task_id=task_id,
                repeat=repeat,
                passed=False,
                exit_code=-1,
                verify_code=-1,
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
        verify_code = 0 if not verify_cmd else -1
        if proc.returncode == 0 and verify_cmd:
            v = subprocess.run(verify_cmd, shell=True, cwd=work, capture_output=True, check=False)
            verify_code = v.returncode
        passed = proc.returncode == 0 and verify_code == 0 and err_msg is None
        return TaskResult(
            arm=arm,
            task_id=task_id,
            repeat=repeat,
            passed=passed,
            exit_code=proc.returncode,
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
    ec = sum(r.edit_calls for r in rows)
    fec = sum(r.failed_edit_calls for r in rows)
    usage_rows = sum(1 for r in rows if r.usage_present)
    cost_rows = sum(1 for r in rows if r.cost_present)
    usage_complete = total > 0 and usage_rows == total
    cost_complete = total > 0 and cost_rows == total
    inp = sum(r.input_tokens for r in rows)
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
    return {
        "arm": arm,
        "passed": passed,
        "total": total,
        "turns": turns,
        "wall_s": wall_s,
        "tool_calls": tc,
        "failed_tool_calls": ftc,
        "edit_calls": ec,
        "failed_edit_calls": fec,
        "usage_present": usage_complete,
        "usage_rows": usage_rows,
        "input_tokens": inp,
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


def summarize(arms: list[str], results: list[TaskResult]) -> str:
    lines = [
        "| Arm | Pass | Turns | Wall (s) | Invalid Call | Edit Retry | Tok/Solve | Cache Hit | Cost ($) | $/Solve |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for arm in arms:
        m = arm_summary_metrics(arm, results)
        partial_u = m["usage_rows"] > 0 and not m["usage_present"]
        partial_c = m["cost_rows"] > 0 and not m["cost_present"]
        tps = (
            f"{m['tokens_per_solve']:.0f}"
            if m["tokens_per_solve"] is not None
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
        cost_s = (
            f"{m['cost_usd']:.4f}"
            if m["cost_present"]
            else (f"n/a ({m['cost_rows']}/{m['total']})" if partial_c else "n/a")
        )
        cps = (
            f"{m['cost_per_solve']:.4f}"
            if m["cost_per_solve"] is not None
            else (f"n/a ({m['cost_rows']}/{m['total']})" if partial_c else "n/a")
        )
        lines.append(
            f"| `{arm}` | {m['passed']}/{m['total']} | {m['turns']} | {m['wall_s']:.1f} | "
            f"{pct(m['failed_tool_calls'], m['tool_calls'])} | {pct(m['failed_edit_calls'], m['edit_calls'])} | "
            f"{tps} | {hit} | {cost_s} | {cps} |"
        )
    return "\n".join(lines)


def self_test() -> int:
    """Verify JSON stream decoding and assistant message aggregation on real wire shapes."""
    sample = (
        '{"session":"ses_1","message":"msg_u1"}{"data":[{"type":"assistant","id":"msg_a1",'
        '"cost":0.0125,"tokens":{"input":1000,"output":200,"reasoning":50,"cache":{"read":4000,"write":500}},'
        '"content":[{"type":"tool","id":"call_1","name":"apply_patch","state":{"status":"error"}},'
        '{"type":"tool","id":"call_2","name":"apply_patch","state":{"status":"completed"}}]}]}\n'
        '{"type":"session.messages.upsert","data":[{"type":"assistant","id":"msg_a1",'
        '"cost":0.015,"tokens":{"input":1200,"output":250,"reasoning":50,"cache":{"read":4000,"write":500}},'
        '"content":[{"type":"tool","id":"call_1","name":"apply_patch","state":{"status":"error"}},'
        '{"type":"tool","id":"call_2","name":"apply_patch","state":{"status":"completed"}}]},'
        '{"type":"assistant","id":"msg_a2","cost":0.005,'
        '"tokens":{"input":300,"output":100,"reasoning":0,"cache":{"read":5000,"write":0}},'
        '"content":[{"type":"tool","id":"call_3","name":"exec_command","state":{"status":"completed"}}]}]}\n'
    )
    records = decode_json_stream(sample)
    assert len(records) == 3, f"expected 3 records, got {len(records)}"
    m = extract_metrics(records)
    assert m["turns"] == 2, m
    assert m["input_tokens"] == 1500 and m["output_tokens"] == 350 and m["reasoning_tokens"] == 50, m
    assert m["cache_read_tokens"] == 9000 and m["cache_write_tokens"] == 500, m
    assert abs(m["cost_usd"] - 0.02) < 1e-9, m
    assert m["tool_calls"] == 3 and m["failed_tool_calls"] == 1, m
    assert m["edit_calls"] == 2 and m["failed_edit_calls"] == 1, m

    # Verify observedUsage with inputFresh == 0 does not fall back to inputTotal.
    zero_fresh = extract_metrics([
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
    ])
    assert zero_fresh["input_tokens"] == 0 and zero_fresh["cache_read_tokens"] == 5000, zero_fresh

    # Verify durable profile cloning: 0700 dir, 0600 credentials, required files, OAuth refusal.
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

    # Verify reasoning tokens, cache_write denominator, partial telemetry refusal, and timeout prefix decode.
    partial_recs = decode_json_stream_prefix(
        '{"data":[{"type":"assistant","id":"a1","cost":0.01,"tokens":{"input":100,"output":20,"reasoning":30,"cache":{"read":0,"write":0}}}]}\n{"truncated":'
    )
    partial_m = extract_metrics(partial_recs)
    assert partial_m["usage_present"] and partial_m["reasoning_tokens"] == 30 and abs(partial_m["cost_usd"] - 0.01) < 1e-9, partial_m

    sample_rows = [
        TaskResult("anthropic", "t1", 1, True, 0, 0, 1000, 2, 3, 0, 1, 0, True, 1000, 200, 50, 3000, 800, True, 0.04, None),
        TaskResult("anthropic", "t2", 1, False, 1, 0, 500, 1, 1, 1, 0, 0, True, 500, 100, 25, 400, 0, True, 0.02, "exit 1"),
        TaskResult("canonical", "t1", 1, True, 0, 0, 1000, 1, 1, 0, 0, 0, True, 1000, 100, 0, 1000, 0, True, 0.02, None),
        TaskResult("canonical", "t2", 1, False, -1, -1, 1000, 0, 0, 0, 0, 0, False, 0, 0, 0, 0, 0, False, 0.0, "timeout"),
    ]
    summary = arm_summary_metrics("anthropic", sample_rows)
    assert summary["tokens_per_solve"] == 6000.0 and summary["reasoning_tokens"] == 75, summary
    assert abs(summary["cost_per_solve"] - 0.06) < 1e-9, summary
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
    table = summarize(["anthropic", "canonical"], sample_rows)
    # Cache hit denominator includes cache_write: 3400 / (1500 + 3400 + 800) = 59.6%
    assert "Tok/Solve" in table and "$/Solve" in table and "59.6%" in table and "n/a (1/2)" in table, table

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
    if args.mode == "durable":
        with tempfile.TemporaryDirectory(prefix="grapt-ab-preflight-") as tmp:
            try:
                clone_provider_profile(service, Path(tmp) / "service")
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
                )
                results.append(res)
                status = "PASS" if res.passed else "FAIL"
                print(f"[r{rep} {arm}] {res.task_id}: {status} ({res.wall_ms}ms, {res.turns} turns)", flush=True)

    print()
    print(summarize(arms, results))
    if args.out is not None:
        out_path = args.out.resolve()
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(
            json.dumps(
                {
                    "model": args.model,
                    "mode": args.mode,
                    "repeats": args.repeats,
                    "arms": arms,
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
