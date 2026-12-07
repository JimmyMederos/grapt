"""Publication scan for new commits: identity, trailer, shape and message hygiene.

Checks every new commit between base and head, merges included, and the lines
each commit adds to its first parent, so content committed and later removed
is still caught. Every failure names the commit or file and the rule it broke.
Upstream/license phrases and the fixed test sentinels never flag, but they
exempt only themselves, never the rest of their line. Only the scanner's own
control file is an excluded path: it necessarily carries its patterns.
"""
import argparse
import os
import re
import subprocess

def project_identity(field, root=None):
    override = os.environ.get('SECODE_COMMIT_AUTHOR_' + field.upper())
    if override:
        return override
    configured = subprocess.run(['git', 'config', 'user.' + field], cwd=root, capture_output=True, text=True)
    if configured.returncode not in (0, 1):
        raise ValueError('Cannot read the configured commit identity')
    if configured.stdout.strip():
        return configured.stdout.strip()
    return ''


REQUIRED_AUTHOR_NAME = project_identity('name')
REQUIRED_AUTHOR_EMAIL = project_identity('email')
SUBJECT_MAX = 72  # the subject must be under this many characters
BODY_MAX_LINES = 2  # the publication ruling; the upstream and trailer lines don't count

TRAILER_RE = re.compile(r"^Co-Authored-By: .+ <([^<>\s]+)@([^<>\s]+)>$")
# GitHub links co-authors by address, so the trailer names the harness that wrote
# the commit with a fixed address; any other name or address could credit a stranger.
CO_AUTHORS = frozenset({
    "Co-Authored-By: Claude <noreply@anthropic.com>",
    "Co-Authored-By: Codex <noreply@openai.com>",
    "Co-Authored-By: secode-seats <353560407+secode-seats[bot]@users.noreply.github.com>",
})
# Commits authored before 2026-11-11T00:00:00Z may keep their reviewed model trailers.
HARNESS_TRAILERS_FROM = 1794355200
SUBJECT_RE = re.compile(r"^[a-z][a-z0-9-]*\([a-z0-9./_-]+\): \S")
UPSTREAM_RE = re.compile(
    r"\bapache[- ]?2\.0|\bmit licen[cs]e|\bcopyright\b|adapted? from|ported from|"
    r"copied from|hard fork|\bopenai/codex\b|\banomalyco/opencode\b|\bxai-org/grok-build\b"
    r"|\bcrossterm-rs/crossterm\b", re.IGNORECASE)
# Fixed synthetic sentinels from the test fixtures; a line may quote them.
ALLOWED_SENTINELS = ("native-tui-r5", "private-secret", "env:NAME", "cred_openai")
# Rust identifiers and wire vocabulary that merely share a word with a seat name,
# by exact form: diff and instruction delta types, and model release stages.
EXEMPT_IDENTIFIERS = re.compile(
    r"\bInstructionError::Delta\b|^\s*Delta\(#\[from\] InstructionDeltaError\)"
    r"|\bstruct Delta\b|-> Delta\b|^\s*Delta \{$"
    r'|^\s*Alpha => "alpha",$|^\s*Beta => "beta",$')
# Exact test lines whose value must equal an external frozen fixture we do not own:
# form-suspend-settle-after-replacement/expected/durable.jsonl (crates/grapt-form/tests/form_service.rs).
EXEMPT_LINES = frozenset({
    'svc.answer(&ev("evt_r")?, &id, &json!({"name": "Beta"}), 0)?,',
    'svc.answer(&ev("evt_a1")?, &suspend_id, &json!({"name": "Beta"}), 0)?;',
})
# Upstream words in third-party data and vendored sources, by exact path and exact
# span; every other rule still applies to the rest of those lines.
CATALOG_TEXT = re.compile(r'"(?:name|description)":"((?:[^"\\]|\\.)*)"')
CATALOG_WORD = re.compile(r"(?<![A-Za-z])(?:Alpha|Beta)(?![A-Za-z])")


def _catalog_words(line):
    """Release stages and the vendor Aleph Alpha, only inside a catalog entry's
    `name` or `description` string value."""
    spans = []
    for value in CATALOG_TEXT.finditer(line):
        start = value.start(1)
        spans += [(start + word.start(), start + word.end())
                  for word in CATALOG_WORD.finditer(value.group(1))]
    return spans


def _regex_spans(pattern):
    return lambda line: [match.span() for match in pattern.finditer(line)]


EXEMPT_DATA = {
    "crates/grapt-connections/src/catalog/models.dev-2026-11-03.json": _catalog_words,
    # The Unicode property alias Alpha, for Alphabetic.
    "third-party/regress-0.10.5/src/unicodetables.rs":
        _regex_spans(re.compile(r'^\s*"Alpha"(?= \| "Alphabetic" =>)')),
    "third-party/regress-0.10.5/tests/unicode_property_escapes.rs":
        _regex_spans(re.compile(r'(?<=\\p\{)Alpha(?=\})')),
    # Review finding keys whose digests and cross-references name them.
    "crates/grapt-runtime/mutations/manifest.json": _regex_spans(re.compile(r"(?<![A-Za-z0-9_-])(?:U2-)?ETA-R1-F[12](?![A-Za-z0-9_-])")),
    "crates/grapt-runtime/src/provider_source/tests.rs": _regex_spans(re.compile(r"(?<![A-Za-z0-9_-])U2-ETA-R1-F[12](?![A-Za-z0-9_-])")),
    "crates/grapt-permission/mutations/manifest.json": _regex_spans(re.compile(r"(?<![A-Za-z0-9_-])ETA-R2-01(?![A-Za-z0-9_-])")),
    # A live Windows bench directory and its lock, held for the box-infra rename.
    "scripts/build/windows_native_worker.py": _regex_spans(re.compile(r"(?<![A-Za-z0-9_])E:/temp/kappa-perf-bench02-20261024(?![A-Za-z0-9_.-])")),
}
EXEMPT_DATA.update({
    f"fixtures/toolchain-activation/receipts/{name}.json": _regex_spans(re.compile(r"(?<![A-Za-z0-9_])C:\\\\fixtures\\\\(?:toolchain-delta-r1(?=\\\\)|rust-toolchain-delta-r1(?=\"))"))
    for name in (
        "base-6fe79ddf-counterexample",
        "tma-188ea36a-workspace-final-windows-serialized-run",
        "tma-2e4946a1-workspace-final-carrier-run",
        "tma-2e4946a1-workspace-final-windows-serialized-run",
        "tma-65ba30a7-workspace-final-windows-serialized-run",
        "tma-b139d590-workspace-final-windows-serialized-run",
        "tma-e495a153-carrier-run",
    )
})
HYGIENE = (
    # The account segment's first character may be anything that cannot close a
    # quoted bare root or end a path: no separator, whitespace, quote or closing
    # punctuation. So `"/home/"` (its closing quote would otherwise match) and a
    # Windows root ending in a separator are not read as accounts, while every
    # real segment is — including one that starts with a non-ASCII character,
    # which an ASCII-only class would silently exempt.
    ("real-path", re.compile(
        r"/home/(?!example(?:/|\b)|user(?:/|\b))[^/\\\s\"'`,;:)\]}>][^/\s]*|/mnt/[^/\s]+/(?:secode|grapt)|[A-Z]:[/\\](?:secode|rust-secode|grapt|rust-grapt)|[A-Z]:[/\\]Users[/\\](?!example(?:[/\\]|\b))[^/\\\s\"'`,;:)\]}>][^/\\\s]*")),
    ("seat-id", re.compile(r"agt-[a-z0-9]{4}-[a-z0-9]{4}-[a-z0-9]{4}")),
    ("floor-msg-id", re.compile(r"msg-[0-9a-f]{8,}")),
    ("seat-name", re.compile(r"(^|[^A-Za-z])(Alpha|Beta|Gamma|Delta|Epsilon|Zeta|Theta|Iota|"
                             r"Kappa|Lambda|Mu|Nu|Omicron|Rho|Sigma|Tau|Eta|Xi)($|[^A-Za-z])")),
    # Lowercase seat names as folder, run and round names, and seat finding keys.
    ("seat-folder", re.compile(
        r"(?<![A-Za-z0-9])(?:alpha|beta|gamma|delta|epsilon|zeta|eta|theta|iota|kappa|lambda)"
        r"(?:[-_]seat(?![a-z])|(?:-[a-z0-9]+)+-20[0-9]{6}(?![0-9])|-r[0-9]+(?![A-Za-z0-9]))"
        r"|(?<![A-Za-z0-9])(?:ALPHA|BETA|GAMMA|DELTA|EPSILON|ZETA|ETA|THETA|IOTA|KAPPA|LAMBDA)-R[0-9]")),
)
SELF_PATH = "scripts/build/publication_scan.py"
EMPTY_TREE = "4b825dc642cb6eb9a060e54bf8d69288fbee4904"

WINDOWS_DRIVE = re.compile(r"""(?<![\w$])[A-Za-z]:\\+[^"'`<>|;,)\]}\t\r\n]*""")
FLEET_RUN = re.compile(
    r"\bR[0-9]+(?:-[A-Z][A-Z0-9]+){2,}-[0-9]{2,}\b", re.IGNORECASE,
)
DATED_RUN = re.compile(r"\b[0-9]{14}-[a-f0-9]{16}\b", re.IGNORECASE)
# Frozen receipt inputs contain keys validated as part of custody or toolchain activation.
DATED_RUN_RECEIPTS = frozenset({
    "fixtures/qualification-custody/qcu201-genuine-receipt.json",
    "fixtures/toolchain-activation/receipts/tma-188ea36a-workspace-final-windows-serialized-run.json",
    "fixtures/toolchain-activation/receipts/tma-2e4946a1-workspace-final-carrier-run.json",
    "fixtures/toolchain-activation/receipts/tma-2e4946a1-workspace-final-windows-serialized-run.json",
    "fixtures/toolchain-activation/receipts/tma-e495a153-carrier-run.json",
})
SEAT_LANE = re.compile(
    r"\b(?i:lane|review)[ \t-]+(?:[A-Z](?:-H[0-9]+)?|"
    r"(?i:alpha|beta|gamma|delta|epsilon|zeta|eta|theta|iota|kappa|lambda|mu|nu|"
    r"xi|omicron|pi|rho|sigma|tau|upsilon|phi|chi|psi|omega))\b"
)
LEGACY_COPY = re.compile(r"\b(?:SE[ \t]+(?:Code|compacts|summary)|this[ \t]+slice)\b", re.IGNORECASE)
LEGACY_SHELL_MARKER = re.compile(r"# (?:End )?SE Code build environment\b")
LEGACY_BUILD_MARKER = re.compile(r"# Local SE Code (?:shared )?build defaults\.")
LEGACY_BUILD_MARKER_FILES = frozenset({
    "scripts/build/configure-worktree.sh",
    "scripts/build/test_cache.py",
})
LEGACY_PROVENANCE = frozenset({
    "third-party/conpty-oxide-0.1.2/PROVENANCE.md",
    "third-party/windows-spawn-0.1.0/PROVENANCE.md",
    "third-party/windows-spawn-0.1.0/src/diagnostics.rs",
})

# Dedicated Windows path fixtures. The other rules still apply to these files.
WINDOWS_PATH_FIXTURES = frozenset({
    "crates/grapt-cli/src/installation/acl/tests.rs",
    "crates/grapt-permission/src/command_safety/tests.rs",
    "third-party/conpty-oxide-0.1.2/src/backend_tests.rs",
    "third-party/conpty-oxide-0.1.2/src/error_tests.rs",
})
# Known path examples by exact file and normalized token.
WINDOWS_PATH_EXAMPLES = {
    "crates/grapt-cli/src/installation/mod.rs": {'c:\\...'},
    "crates/grapt-cli/src/installation/user_path.rs": {
        'c:\\%other%\\bin', 'c:\\another\\bin', 'c:\\foreign', 'c:\\later', 'c:\\my tool\\bin',
        'c:\\new\\bin', 'c:\\other', 'c:\\owned\\bin', 'c:\\shadow', 'c:\\users\\example\\bin',
        'c:\\users\\example\\bin-extra',
    },
    "crates/grapt-cli/src/installation/windows_acl_stage_tests.rs": {
        'c:\\program files\\powershell\\7\\modules', 'c:\\program files\\powershell\\modules',
        'c:\\users\\example\\documents\\powershell\\modules',
        'c:\\windows\\system32\\windowspowershell\\v1.0\\modules',
    },
    "crates/grapt-cli/src/installation/windows_bootstrap.rs": {
        'c:\\con', 'c:\\name', 'c:\\name.', 'c:\\package\\grapt.exe', 'c:\\prefix\\bin\\other.exe',
        'c:\\prefix\\versions\\1111111111111111111111111111111111111111\\bin\\grapt.exe',
        'c:\\users\\example\\appdata\\local\\grapt',
        'c:\\users\\example\\appdata\\local\\grapt\\bin\\grapt.exe', 'c:\\users\\example\\grapt',
        'c:\\{',
    },
    "crates/grapt-cli/src/installation/windows_stage_tests.rs": {'c:\\windows'},
    "crates/grapt-cli/src/operator_text.rs": {
        'c:\\$cash', 'c:\\con', 'c:\\my tools\\grapt\\bin', 'c:\\my tools\\工具',
        'c:\\my tools\\工具\\bin', 'c:\\name.', 'c:\\name.\\bin', 'c:\\next package', 'c:\\o',
        'c:\\o‘brien\\工具', 'c:\\o‘‘brien\\工具\\bin', 'c:\\o’brien\\工具', 'c:\\o’’brien\\工具\\bin',
        'c:\\o‚brien\\工具', 'c:\\o‚‚brien\\工具\\bin', 'c:\\o‛brien\\工具', 'c:\\o‛‛brien\\工具\\bin',
        'c:\\packages\\b', 'c:\\packages\\b\\grapt.exe', 'c:\\private\\grapt', 'c:\\tools\\grapt',
        'c:\\tools\\grapt\\bin', 'c:\\users\\example\\grapt', 'c:\\users\\example\\my repo',
        'c:\\{', 'e:\\temp\\package',
    },
    "crates/grapt-cli/src/server_log/tests.rs": {
        'c:\\users\\example\\my profile', 'c:\\users\\example\\my profile\\logs\\server.log',
    },
    "crates/grapt-cli/tests/first_run_command.rs": {
        'c:\\users\\example\\appdata\\roaming',
        'c:\\users\\example\\appdata\\roaming\\grapt\\default',
    },
    "crates/grapt-client-transport/src/http.rs": {'c:\\work\\project a&b'},
    "crates/grapt-config/src/reload.rs": {'c:\\'},
    "crates/grapt-config/tests/support/mod.rs": {'c:\\'},
    "crates/grapt-mcp/src/host/declaration.rs": {
        'c:\\work', 'c:\\work\\..\\..\\x', 'c:\\work\\child\\..', 'c:\\x',
    },
    "crates/grapt-permission/src/command_safety/lexer.rs": {'c:\\work'},
    "crates/grapt-permission/src/preset/tests.rs": {
        'c:\\profile\\service.conf', 'c:\\repo\\grapt.json', 'c:\\repo\\grapt.jsonc',
    },
    "crates/grapt-permission/tests/permission_http/call_literals.rs": {
        'c:\\*', 'c:\\outside\\approved[?',
    },
    "crates/grapt-product/src/dogfood/continuation/history_tool/skill_failure_tests.rs": {
        'c:\\work', 'c:\\work\\nstderr tail: not applicable\\nnext: use shell/ssh for other trees.',
    },
    "crates/grapt-product/src/dogfood/execution/publication.rs": {'e:\\project'},
    "crates/grapt-product/src/dogfood/history_json/recovery_tests.rs": {'c:\\work'},
    "crates/grapt-product/src/dogfood/path_display.rs": {
        'c:\\work', 'c:\\work /mnt/work',
    },
    "crates/grapt-product/src/dogfood/tools/terminal/windows_process.rs": {
        'c:\\trailing \\shell.exe', 'c:\\trailing.\\shell.exe', 'c:\\windows\\powershell.exe',
    },
    "crates/grapt-product/src/tools_local/terminal/shim_protocol.rs": {
        'c:\\program files\\powershell\\7\\pwsh.exe', 'c:\\windows\\system32\\cmd.exe',
    },
    "crates/grapt-product/tests/dogfood_headless/provider_error_text.rs": {
        'c:\\users\\private_profile\\project\\file',
    },
    "crates/grapt-product/tests/dogfood_headless/provider_fixture.rs": {'c:\\temp'},
    "crates/grapt-product/tests/dogfood_headless/tui_busy_seat.rs": {'s:\\n{'},
    "crates/grapt-provider/src/error_mask/secret_shapes.rs": {
        'c:\\users\\example\\…', 'c:\\users\\…',
    },
    "crates/grapt-provider/src/error_mask/secret_shapes_tests.rs": {
        'c:\\users\\example\\project\\file', 'c:\\users\\example\\project\\service.conf',
    },
    "crates/grapt-provider/src/transport/error_text.rs": {'c:\\users\\example\\project\\file'},
    "crates/grapt-provider/src/transport/fixtures/responses-terminal-usage.json": {
        'c:\\backend\\reply token-value-never-printed sk-private-echo',
    },
    "crates/grapt-provider/src/transport/fixtures/terminal_usage.rs": {'c:\\backend\\reply'},
    "crates/grapt-runtime/src/attempt_admission/tests/session_application/runtime_and_harness/races_and_direct_placement.rs": {
        'c:\\users\\example', 'c:\\work\\canon',
    },
    "crates/grapt-runtime/tests/session_application.rs": {'e:\\public-refusal'},
    "crates/grapt-sandbox/src/tests.rs": {'c:\\windows'},
    "crates/grapt-service/src/custody.rs": {
        'c:\\workspace', 'c:\\workspace\\repo', 'c:\\workspace\\repo-receipts',
        'c:\\workspace\\repo\\out', 'c:\\workspace\\repo\\receipts',
    },
    "crates/grapt-session/src/deletion.rs": {'e:\\legacy\\work'},
    "crates/grapt-session/tests/session_list_keyset.rs": {
        'c:\\workspace/repo', 'c:\\workspace\\repo',
    },
    "crates/grapt-stateengine-ipc/src/wire.rs": {'c:\\se.exe'},
    "crates/grapt-store/tests/event_feed.rs": {'c:\\workspace\\repo'},
    "crates/grapt-tui/src/backend/diff_labels.rs": {
        'c:\\work\\.known-root', 'c:\\work\\.known-root\\crates',
        'c:\\work\\.known-root\\crates\\a.rs',
    },
    "crates/grapt-tui/src/slash/expand.rs": {
        'c:\\src\\a b.rs', 'c:\\src\\a b.rs then 界 path',
    },
    "crates/grapt-types/src/capture_cursor.rs": {'c:\\workspace\\repo'},
    "crates/grapt-types/src/location.rs": {
        'c:\\workspace\\repo', 'e:\\',
    },
    "crates/grapt-types/src/path.rs": {
        'c:\\repo\\case', 'c:\\repo\\file',
    },
    "crates/grapt-worktree/src/path.rs": {
        'e:\\com¹\\child', 'e:\\con\\child', 'e:\\parent \\child', 'e:\\parent.\\child',
        'e:\\repo\\file:stream', 'e:\\temp\\isolated checkout',
    },
    "docs/permission/PRIOR-ART.md": {'c:\\workspace'},
    "fixtures/benchmarks/tasks.json": {'d:\\n   p=path(d'},
    "fixtures/toolchain-activation/receipts/base-6fe79ddf-counterexample.json": {
        'c:\\fixtures\\rust-toolchain-delta-r1',
    },
    "fixtures/toolchain-activation/receipts/tma-188ea36a-workspace-final-windows-serialized-run.json": {
        'c:\\fixtures\\rust-toolchain-delta-r1',
        'c:\\workspace\\repo\\fixtures\\rust-reconstruction (test step',
        'e:\\temp\\tma-compose-fe4e3fa6\\tma-188ea36a-workspace-final-windows-serialized.json',
    },
    "fixtures/toolchain-activation/receipts/tma-2e4946a1-workspace-final-carrier-run.json": {
        'c:\\fixtures\\toolchain-delta-r1\\20260918021252-db7af5d6b16a47d6',
        'c:\\fixtures\\toolchain-delta-r1\\20260918021252-db7af5d6b16a47d6\\logs.tar.gz',
        'c:\\windows\\system32\\openssh\\scp.exe',
    },
    "fixtures/toolchain-activation/receipts/tma-2e4946a1-workspace-final-windows-serialized-run.json": {
        'c:\\fixtures\\rust-toolchain-delta-r1',
        'c:\\workspace\\repo\\fixtures\\rust-reconstruction (test step',
        'e:\\temp\\tma-c3-windows-serialized\\tma-2e4946a1-workspace-final-windows-serialized.json',
    },
    "fixtures/toolchain-activation/receipts/tma-65ba30a7-workspace-final-windows-serialized-run.json": {
        'c:\\fixtures\\rust-toolchain-delta-r1',
        'c:\\workspace\\repo\\fixtures\\rust-reconstruction (test step',
        'e:\\temp\\tma-holdfix-65ba30a7\\tma-65ba30a7-workspace-final-windows-serialized.json',
    },
    "fixtures/toolchain-activation/receipts/tma-b139d590-workspace-final-windows-serialized-run.json": {
        'c:\\fixtures\\rust-toolchain-delta-r1',
        'c:\\workspace\\repo\\fixtures\\rust-reconstruction (test step',
        'e:\\temp\\tma-n1-b139d590\\tma-b139d590-workspace-final-windows-serialized.json',
    },
    "fixtures/toolchain-activation/receipts/tma-e495a153-carrier-run.json": {
        'c:\\fixtures\\toolchain-delta-r1\\20260917222036-31cfbd65bc8a4848',
        'c:\\fixtures\\toolchain-delta-r1\\20260917222036-31cfbd65bc8a4848\\artifacts\\artifacts\\tma-mutations-receipt.json',
        'c:\\fixtures\\toolchain-delta-r1\\20260917222036-31cfbd65bc8a4848\\logs.tar.gz',
        'c:\\windows\\system32\\openssh\\scp.exe',
    },
    "remote-compute/test_profile.py": {'c:\\workspace\\repo'},
    "scripts/build/gate_scratch.py": {'c:\\temp'},
    "scripts/build/removed_inputs.py": {'c:\\fixtures\\'},
    "scripts/build/test_gate_scratch.py": {'c:\\temp'},
    "scripts/build/test_publication_scan.py": {'c:\\users\\'},
    "scripts/build/test_removed_inputs.py": {'c:\\{'},
    "scripts/cache/seat-day-codex.mjs": {'d:\\d\\d:\\d\\d(?:\\.\\d{1'},
    "scripts/cache/seat-day-operations.mjs": {'d:\\d\\d:\\d\\d(?:\\.\\d+'},
    "scripts/package/windows_package.py": {'c:\\program files'},
    "third-party/regress-0.10.5/tests/escape_tests.rs": {'c:\\program files\\myapp'},
    "third-party/regress-0.10.5/tests/pcre_tests.rs": {'d:\\d\\d'},
    "third-party/se-windows-ipc-client-0.1.4/src/volume.rs": {'c:\\state'},
    "third-party/windows-spawn-0.1.0/README.md": {'c:\\windows\\system32\\cmd.exe'},
    "third-party/windows-spawn-0.1.0/examples/managed_output.rs": {'c:\\windows\\system32\\cmd.exe'},
    "third-party/windows-spawn-0.1.0/examples/suspended_inspection.rs": {'c:\\windows\\system32\\cmd.exe'},
    "third-party/windows-spawn-0.1.0/src/plan.rs": {'c:\\'},
    "third-party/windows-spawn-0.1.0/src/transaction.rs": {'c:\\path with spaces\\'},
}


def _publication_violation(line, path):
    """Check new publication rules against the original line, independently of old exemptions."""
    if path == SELF_PATH:
        return None
    if path not in WINDOWS_PATH_FIXTURES:
        examples = WINDOWS_PATH_EXAMPLES.get(path, ())
        for match in WINDOWS_DRIVE.finditer(line):
            spelling = re.sub(r"\\+", r"\\", match.group().rstrip()).casefold()
            if spelling not in examples:
                return "windows-drive-path"
    if FLEET_RUN.search(line) or (path not in DATED_RUN_RECEIPTS and DATED_RUN.search(line)):
        return "fleet-run-id"
    if SEAT_LANE.search(line):
        return "seat-lane-name"
    if path in LEGACY_PROVENANCE:
        line = line.replace("SE Code", "")
    if path == "scripts/build/install_schedules.py":
        line = LEGACY_SHELL_MARKER.sub("", line)
    if path in LEGACY_BUILD_MARKER_FILES:
        line = LEGACY_BUILD_MARKER.sub("", line)
    if LEGACY_COPY.search(line):
        return "legacy-product-copy"
    return None


def _git(*args):
    # Git output is byte-exact: decode without newline translation so an
    # embedded CR, VT or U+2028 cannot split the line that owns it.
    return subprocess.check_output(["git", *args]).decode("utf-8", "replace")


def commits_between(base, head="HEAD"):
    """New commits between base and head, merges included."""
    return _git("rev-list", base + ".." + head).split()


def commit_added_lines(sha):
    """Lines this commit adds to its first parent, per destination path."""
    parents = _git("log", "-1", "--format=%P", sha).split()
    base = parents[0] if parents else EMPTY_TREE
    out = []
    path = None
    in_hunk = False
    # Rename detection: a moved file's unchanged lines already exist in the
    # repository, so only lines the move edits count as new text.
    for line in _git("diff", "--find-renames", "-U0", base, sha).split("\n"):
        # Git delimits diff lines with LF only, and each file block starts at
        # 'diff --git'; its headers run until the first hunk, and inside a
        # hunk every line is content, so changed '--'/'++' text cannot be
        # mistaken for a file header.
        if line.startswith("diff --git "):
            path = None
            in_hunk = False
        elif line.startswith("@@"):
            in_hunk = True
        elif not in_hunk:
            if line.startswith("+++ "):
                path = line[4:].strip()
                if path.startswith("b/"):
                    path = path[2:]
        elif line.startswith("+") and path is not None and path != "/dev/null":
            out.append((path, line[1:]))
    return out


def _record(sha):
    return {
        "name": _git("log", "-1", "--format=%an", sha).strip(),
        "email": _git("log", "-1", "--format=%ae", sha).strip(),
        "subject": _git("log", "-1", "--format=%s", sha).strip(),
        "body": _git("log", "-1", "--format=%b", sha).strip(),
        "authored": int(_git("log", "-1", "--format=%at", sha).strip()),
    }


def _legacy_trailer_allowed(line):
    """Model-named trailers authored before the harness rule; never a GitHub account."""
    local, domain = TRAILER_RE.match(line).groups()
    if (local.lower(), domain.lower()) == ("353560407+secode-seats[bot]", "users.noreply.github.com"):
        return True
    return local.lower() == "noreply" and domain.lower() != "users.noreply.github.com"


def _exempt(line, path=None):
    """Remove the only exempted spans: upstream phrases and fixed sentinels."""
    if line.strip() in EXEMPT_LINES:
        return ""
    spans = [match.span() for match in UPSTREAM_RE.finditer(line)]
    spans += [match.span() for match in EXEMPT_IDENTIFIERS.finditer(line)]
    if path in EXEMPT_DATA:
        spans += EXEMPT_DATA[path](line)
    for sentinel in ALLOWED_SENTINELS:
        start = 0
        while True:
            at = line.find(sentinel, start)
            if at < 0:
                break
            spans.append((at, at + len(sentinel)))
            start = at + len(sentinel)
    kept, cursor = [], 0
    for start, end in sorted(spans):
        if start < cursor:
            continue
        kept.append(line[cursor:start])
        cursor = end
    kept.append(line[cursor:])
    return "".join(kept)


def _hygiene_violation(line, name=None, path=None):
    tokens = re.findall(r'[A-Z][a-z]+', REQUIRED_AUTHOR_NAME if name is None else name)
    if tokens and re.search(r'(^|[^A-Za-z])(?:' + '|'.join(map(re.escape, tokens)) +
                            r')($|[^A-Za-z])', _exempt(line, path)):
        return 'personal-name'
    for rule, rx in HYGIENE:
        if rx.search(_exempt(line, path)):
            return rule
    return _publication_violation(line, path)


def _trailer_index(lines):
    if lines and TRAILER_RE.match(lines[-1]):
        return len(lines) - 1
    return None


def _scan_message(sha, rec, identity=None):
    name, email = identity or (REQUIRED_AUTHOR_NAME, REQUIRED_AUTHOR_EMAIL)
    short = sha[:10]
    out = []
    if (rec["name"] != name or rec["email"] != email
            or re.fullmatch(r"[^\s@]+@users\.noreply\.github\.com", rec["email"]) is None):
        out.append(f"publication-scan: {short}: author-identity: "
                   f"{rec['name']} <{rec['email']}> != "
                   f"{name} <{email}>")
    if not SUBJECT_RE.match(rec["subject"]):
        out.append(f"publication-scan: {short}: subject-shape: not 'type(scope): summary'")
    if len(rec["subject"]) >= SUBJECT_MAX:
        out.append(f"publication-scan: {short}: subject-length: "
                   f"{len(rec['subject'])} characters, must be under {SUBJECT_MAX}")
    lines = [line for line in rec["body"].split("\n") if line.strip()]
    trailer_index = _trailer_index(lines)
    if trailer_index is None:
        earlier = [line for line in lines if TRAILER_RE.match(line)]
        detail = (f"must be the final line: {earlier[-1].strip()[:80]}" if earlier
                  else "missing final 'Co-Authored-By: <harness> <address>' line")
        out.append(f"publication-scan: {short}: trailer: {detail}")
    elif lines[-1].strip() not in CO_AUTHORS and not (
            rec.get("authored", HARNESS_TRAILERS_FROM) < HARNESS_TRAILERS_FROM
            and _legacy_trailer_allowed(lines[-1])):
        out.append(f"publication-scan: {short}: trailer: name the harness with its fixed line "
                   f"(Claude, Codex or secode-seats; see AGENTS.md): {lines[-1].strip()[:80]}")
    content = lines if trailer_index is None else lines[:trailer_index]
    upstream = min(sum(1 for line in content if UPSTREAM_RE.search(line)), 1)
    if len(content) - upstream > BODY_MAX_LINES:
        out.append(f"publication-scan: {short}: body-length: {len(content)} lines, "
                   f"at most {BODY_MAX_LINES} besides the upstream and trailer lines")
    return out


def _scan_commit(sha, identity, contributor=False):
    if contributor:
        # A pull request's author and messages are not the landing's; the
        # strict scan of the landed commits still judges those.
        return []
    rec = _record(sha)
    short = sha[:10]
    out = []
    out.extend(_scan_message(sha, rec, identity))
    lines = [line for line in rec["body"].split("\n") if line.strip()]
    body = lines if _trailer_index(lines) is None else lines[:-1]
    for line in [rec["subject"]] + body:
        rule = _hygiene_violation(line, identity[0])
        if rule:
            out.append(f"publication-scan: {short}: {rule}: {line.strip()[:80]}")
    return out


def _identity_from(commit):
    return (REQUIRED_AUTHOR_NAME or _git('log', '-1', '--format=%an', commit).strip(),
            REQUIRED_AUTHOR_EMAIL or _git('log', '-1', '--format=%ae', commit).strip())


def check_commits(shas, identity=None, contributor=False):
    """Return the violation lines for exactly these commits and the lines they add.

    `contributor` checks only the added content, for a pull request whose
    commits are not landed as written: any author, message or trailer."""
    if identity is None:
        # Anonymous checkout: the oldest commit's parent supplies what git config lacks.
        oldest = shas[-1] if shas else None
        parents = _git('log', '-1', '--format=%P', oldest).split() if oldest else []
        identity = _identity_from(parents[0] if parents else oldest) if oldest else ('', '')
    out = []
    for sha in shas:
        out.extend(_scan_commit(sha, identity, contributor))
        for path, line in commit_added_lines(sha):
            if path == SELF_PATH or not line.strip():
                continue
            rule = _hygiene_violation(line, identity[0], path)
            if rule:
                out.append(f"publication-scan: {sha[:10]}: {path}: {rule}: {line.strip()[:80]}")
    return out


def check(base, head="HEAD", contributor=False):
    """Return the violation lines for the new commits and the lines they add."""
    # An installed controller can be imported outside a repository. Resolve an
    # anonymous hosted checkout's identity only when a scan has an accepted base.
    return check_commits(commits_between(base, head), _identity_from(base),
                         contributor=contributor)


def check_checkout():
    """Check the new publication rules across all tracked text in the checkout."""
    # git grep selects candidates and ignores binary files. The same Python
    # rules and exceptions used by the per-commit gate decide each candidate.
    candidates = subprocess.run(
        ["git", "grep", "--full-name", "-nIz", "-iE", "-e",
         r"[A-Za-z]:\\|R[0-9]+-|[0-9]{14}-|lane|review|SE[[:blank:]]|this[[:blank:]]"],
        stdout=subprocess.PIPE, check=False,
    )
    if candidates.returncode not in (0, 1):
        candidates.check_returncode()
    violations = []
    for record in re.finditer(r"([^\0]+)\0([0-9]+)\0([^\n]*)\n",
                              candidates.stdout.decode("utf-8", "replace")):
        path, number, line = record.groups()
        rule = _publication_violation(line, path)
        if rule:
            violations.append(f"publication-scan: {path}:{number}: {rule}")
    return violations


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", nargs="?", help="accepted commit for the commit-range scan")
    parser.add_argument("head", nargs="?", default="HEAD")
    parser.add_argument("--contributor", action="store_true", help="skip commit identity and message checks")
    args = parser.parse_args()
    if args.contributor and args.base is None:
        parser.error("--contributor requires a base commit")
    violations = check_checkout() if args.base is None else check(args.base, args.head, args.contributor)
    print("\n".join(violations) if violations else "publication scan: clean")
    return int(bool(violations))


if __name__ == "__main__":
    raise SystemExit(main())
