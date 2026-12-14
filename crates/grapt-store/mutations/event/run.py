#!/usr/bin/env python3
"""Event codec mutation harness.

Guards, in order, none skippable:
  1. The manifest's SHA-256 (CRLF-canonicalized) must equal the pin below,
     verified BEFORE the JSON is parsed or any worktree exists — frozen ids
     freeze labels, not laws, so the pin covers the WHOLE manifest.
  2. The candidate tree must be clean and every targeted source file's digest
     is recorded before the run and re-verified after: the candidate is
     never mutated, only disposable detached worktrees are.
  3. Each row must declare a non-empty edit list, every edit's target path
     must stay strictly inside the repo/worktree root (no escapes, no
     duplicate target paths in one row), every `old != new`, and each `old`
     snippet must occur EXACTLY once in its file — zero is a dead pattern,
     two is ambiguous attribution; both refuse.
  4. Each declared witness must actually RUN (`--exact`, `ran == 1` parsed
     from the summary line — an empty cargo filter exits 0 and would report
     a fake red) and must FAIL under the mutant, and the harness records the
     panic MESSAGE (not only the location) as the mutation's evidence detail.
  5. Two mutations may not produce byte-identical (witness, detail) evidence
     — a duplicate means one law witnessed twice, not two laws witnessed.
"""

import argparse
import hashlib
import json
import re
import subprocess
import sys
import tempfile
from pathlib import Path

CANONICAL_MANIFEST_SHA256 = "b31b07dcd933d2bedd37dcfee4f249f963b0be1eecc8bab9e444db9880bdb3bc"

ROOT = Path(__file__).resolve().parents[4]
MANIFEST = Path(__file__).resolve().parent / "manifest.json"


def run(args, cwd, check=True):
    proc = subprocess.run(args, cwd=cwd, capture_output=True, text=True)
    if check and proc.returncode != 0:
        raise SystemExit(f"command failed ({args}): {proc.stderr[-2000:]}")
    return proc


def sha256_canonical(path: Path) -> str:
    data = path.read_bytes().replace(b"\r\n", b"\n")
    return hashlib.sha256(data).hexdigest()


def edits_of(row: dict) -> list[dict]:
    if "edits" in row:
        edits = row["edits"]
        if not isinstance(edits, list) or not edits:
            raise SystemExit(f"{row.get('id', '?')}: edits must be a non-empty list")
        return edits
    for key in ("file", "old", "new"):
        if key not in row or not isinstance(row[key], str):
            raise SystemExit(f"{row.get('id', '?')}: missing string field {key!r}")
    return [{"file": row["file"], "old": row["old"], "new": row["new"]}]


def contained_path(root: Path, relative: str, row_id: str) -> Path:
    if not isinstance(relative, str) or not relative:
        raise SystemExit(f"{row_id}: empty target path")
    rel = Path(relative)
    if rel.is_absolute():
        raise SystemExit(f"{row_id}: absolute path escapes root: {relative}")
    ceiling = root.resolve()
    candidate = root / rel
    if candidate.is_symlink():
        raise SystemExit(f"{row_id}: symlink target refused: {relative}")
    resolved = candidate.resolve()
    try:
        resolved.relative_to(ceiling)
    except ValueError:
        raise SystemExit(f"{row_id}: path escapes root: {relative}")
    return resolved


def validate_row(row: dict, root: Path) -> list[tuple[Path, dict]]:
    row_id = row["id"]
    edits = edits_of(row)
    seen: set[Path] = set()
    resolved_edits: list[tuple[Path, dict]] = []
    for edit in edits:
        for key in ("file", "old", "new"):
            if key not in edit or not isinstance(edit[key], str):
                raise SystemExit(f"{row_id}: edit missing string field {key!r}")
        if edit["old"] == edit["new"]:
            raise SystemExit(f"{row_id}: no-op edit (old == new) in {edit['file']}")
        target = contained_path(root, edit["file"], row_id)
        if target in seen:
            raise SystemExit(f"{row_id}: duplicate target path {edit['file']}")
        seen.add(target)
        text = target.read_text(encoding="utf-8").replace("\r\n", "\n")
        count = text.count(edit["old"])
        if count != 1:
            raise SystemExit(
                f"{row_id}: snippet occurs {count} times in {edit['file']} "
                "(need exactly 1 — dead or ambiguous pattern)"
            )
        resolved_edits.append((target, edit))
    return resolved_edits


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--preflight-only", action="store_true")
    parser.add_argument("--row")
    args = parser.parse_args()

    # Guard 1: manifest pin, before parse.
    actual = sha256_canonical(MANIFEST)
    if actual != CANONICAL_MANIFEST_SHA256:
        raise SystemExit(
            f"manifest pin mismatch: {actual} != {CANONICAL_MANIFEST_SHA256}; "
            "re-pin deliberately after reviewing the manifest edit"
        )
    manifest = json.loads(MANIFEST.read_text(encoding="utf-8"))
    mutations = manifest["mutations"]

    # Guard 3: validate non-empty edits, path containment, old != new, and
    # exact-once anchors on the candidate bytes before any worktree exists.
    targeted_paths: set[Path] = set()
    for m in mutations:
        for target, _ in validate_row(m, ROOT):
            targeted_paths.add(target)

    if args.preflight_only:
        print(f"preflight passed: {len(mutations)} rows verified")
        return

    if args.row is not None:
        selected = [m for m in mutations if m["id"] == args.row]
        if len(selected) != 1:
            raise SystemExit(f"selected row {args.row!r} not found in manifest")
    else:
        selected = mutations

    # Guard 2a: clean candidate.
    status = run(["git", "status", "--porcelain"], ROOT).stdout.strip()
    if status:
        raise SystemExit(f"candidate worktree is not clean:\n{status}")
    head = run(["git", "rev-parse", "HEAD"], ROOT).stdout.strip()
    before = {p: sha256_canonical(p) for p in sorted(targeted_paths)}

    evidence = {}
    for m in selected:
        with tempfile.TemporaryDirectory(prefix=f"f2a-mut-{m['id']}-") as tmp:
            wt = Path(tmp) / "wt"
            run(["git", "worktree", "add", "--detach", str(wt), head], ROOT)
            try:
                resolved_edits = validate_row(m, wt)
                for target, edit in resolved_edits:
                    text = target.read_text(encoding="utf-8").replace("\r\n", "\n")
                    target.write_text(
                        text.replace(edit["old"], edit["new"], 1),
                        encoding="utf-8",
                        newline="\n",
                    )
                proc = run(
                    [
                        "cargo",
                        "test",
                        "-p",
                        "grapt-store",
                        "--lib",
                        m["witness"],
                        "--",
                        "--exact",
                    ],
                    wt,
                    check=False,
                )
                out = proc.stdout + proc.stderr
                summary = re.search(
                    r"test result: (\w+)\. (\d+) passed; (\d+) failed", out
                )
                if not summary:
                    raise SystemExit(
                        f"{m['id']}: no test summary parsed:\n{out[-2000:]}"
                    )
                ran = int(summary.group(2)) + int(summary.group(3))
                # Guard 4: the filter must have run exactly one test.
                if ran != 1:
                    raise SystemExit(
                        f"{m['id']}: witness filter '{m['witness']}' ran {ran} "
                        "tests (need exactly 1)"
                    )
                if int(summary.group(3)) == 0:
                    raise SystemExit(
                        f"{m['id']}: witness '{m['witness']}' stayed GREEN "
                        "under the mutant — the law is not witnessed"
                    )
                detail = ""
                message = re.search(r"panicked at [^\n]*\n([^\n]*)", out)
                if message:
                    detail = message.group(1).strip()
                if not detail:
                    detail = f"assertion in {m['witness']} failed"
                evidence[m["id"]] = (m["witness"], detail)
                print(f"{m['id']}: RED — {m['witness']}: {detail[:120]}")
            finally:
                run(["git", "worktree", "remove", "--force", str(wt)], ROOT, check=False)

    # Guard 5: unique (witness, detail) evidence.
    seen = {}
    for mid, pair in evidence.items():
        if pair in seen:
            raise SystemExit(
                f"duplicate evidence: {mid} and {seen[pair]} both produced "
                f"{pair!r} — one law witnessed twice is not two laws"
            )
        seen[pair] = mid

    # Guard 2b: candidate untouched.
    for p, digest in before.items():
        if sha256_canonical(p) != digest:
            raise SystemExit(f"candidate file {p} changed during the run")
    if run(["git", "rev-parse", "HEAD"], ROOT).stdout.strip() != head:
        raise SystemExit("candidate HEAD moved during the run")
    if run(["git", "status", "--porcelain"], ROOT).stdout.strip():
        raise SystemExit("candidate worktree dirty after the run")

    print(
        f"mutation harness passed: {len(selected)}/{len(selected)} RED, "
        "evidence unique, candidate unchanged"
    )


if __name__ == "__main__":
    main()
