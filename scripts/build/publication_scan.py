"""Publication scan for new commits: identity, trailer, shape and message hygiene.

Checks every new commit between base and head, merges included, and the lines
each commit adds to its first parent, so content committed and later removed
is still caught. A moved file is new at its destination for path-bound rules.
Every failure names the commit or file and the rule it broke.
Upstream/license phrases and the fixed test sentinels never flag, but they
exempt only the known value or span. Only the scanner's own
control file is an excluded path: it necessarily carries its patterns.
"""
import argparse
from hashlib import sha256
import os
from pathlib import Path
import re
import stat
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
# form-suspend-settle-after-replacement/expected/durable.jsonl (crates/grapt-store/tests/forms/form_service.rs).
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
)
SEAT_NAMES = (
    "Alpha|Beta|Gamma|Delta|Epsilon|Zeta|Eta|Theta|Iota|Kappa|Lambda|Mu|Nu|Xi|"
    "Omicron|Pi|Rho|Sigma|Tau|Upsilon|Phi|Chi|Psi|Omega"
)
SEAT_FOLDER = re.compile(
    rf"(?<![A-Za-z0-9])(?i:(?:{SEAT_NAMES})"
    r"(?:[-_]seat(?![a-z])|(?:-[a-z0-9]+)+-20[0-9]{6}(?![0-9])|-r[0-9]+(?![a-z0-9])))"
    rf"|(?<![A-Za-z0-9])(?:{SEAT_NAMES.upper()})-R[0-9]",
)
# These are the title-case labels used as standalone names in fleet prose.
BARE_SEAT_NAMES = (
    "Alpha|Beta|Gamma|Delta|Epsilon|Zeta|Eta|Theta|Iota|Kappa|Lambda|Mu|Nu|Xi|Omicron|Rho|Sigma|Tau"
)
SEAT_HINT = re.compile(SEAT_NAMES + r"|lane|review", re.IGNORECASE)
SEAT_NAME = re.compile(rf"(?<![A-Za-z])(?:{BARE_SEAT_NAMES})(?![A-Za-z])")
SEAT_LANE = re.compile(
    rf"\b(?i:lane|review)[ \t-]+(?:(?i:{SEAT_NAMES})\b|[A-Z]-H[0-9]+\b|"
    r"[A-Z](?=[ \t]*(?:$|[.,;:!?)\]`'\"])))"
)
SELF_PATH = "scripts/build/publication_scan.py"

# Text detection is independent of Git attributes. A NUL may be a fixture
# byte in a designated text file and cannot opt that file out of inspection.
TEXT_SUFFIXES = frozenset({
    ".0", ".cjs", ".html", ".js", ".json", ".jsonc", ".jsonl", ".lark", ".lock", ".log",
    ".md", ".mjs", ".orig", ".pem", ".ps1", ".psm1", ".py", ".rs", ".sbpl", ".sh",
    ".stderr", ".toml", ".tsv", ".txt", ".yaml", ".yml",
})
WINDOWS_DRIVE = re.compile(r"""(?<![\w$])[A-Za-z]:[/\\]+[^"'`<>|;,)\]}\t\r\n]*""")
FLEET_RUN = re.compile(r"(?<![A-Za-z0-9])R[0-9]+(?:-[A-Z][A-Z0-9]+){2,}-[0-9]{2,}(?![A-Za-z0-9])", re.IGNORECASE)
DATED_RUN = re.compile(r"(?<![A-Za-z0-9])[0-9]{14}-[a-f0-9]{16}(?![A-Za-z0-9])", re.IGNORECASE)
# These frozen receipt keys are part of the verified input data.
DATED_RUN_DIGESTS = {
    "fixtures/qualification-custody/qcu201-genuine-receipt.json": {"ddd99dc78e8f7590466f7d45747cab2e393b2ef8f7bf299200550f437934d821"},
    "fixtures/toolchain-activation/receipts/tma-188ea36a-workspace-final-windows-serialized-run.json": {
        "84d0f16d03fa4f37f9a468a4aaa6c4686fb2025e6cae0cec052bc8fcfc85545d", "942ad4b221fd9aa95bdb9b3bf87a1e886a691b95aeadf194a9e156c23b4ff798",
    },
    "fixtures/toolchain-activation/receipts/tma-2e4946a1-workspace-final-carrier-run.json": {
        "942ad4b221fd9aa95bdb9b3bf87a1e886a691b95aeadf194a9e156c23b4ff798",
    },
    "fixtures/toolchain-activation/receipts/tma-2e4946a1-workspace-final-windows-serialized-run.json": {
        "84d0f16d03fa4f37f9a468a4aaa6c4686fb2025e6cae0cec052bc8fcfc85545d", "942ad4b221fd9aa95bdb9b3bf87a1e886a691b95aeadf194a9e156c23b4ff798",
    },
    "fixtures/toolchain-activation/receipts/tma-e495a153-carrier-run.json": {"7959153221220c214db818006ec27c873d6d5dab872a3e82c8468ff801392999"},
}
LEGACY_COPY = re.compile(
    r"\b(?:SE(?:['’]s|[ \t]+(?:Code|compacts|summary))|unavailable[ \t]+in[ \t]+this[ \t]+slice)\b",
    re.IGNORECASE,
)
# Decode only ASCII escapes within the branding check. Other rules operate on
# the original spelling, including escaped Windows paths in source strings.
ASCII_ESCAPE = re.compile(r"\\x([0-7][0-9a-fA-F])|\\u\{(0*[0-7]?[0-9a-fA-F])\}")
LEGACY_SHELL_MARKER = re.compile(r"# (?:End )?SE Code build environment\b")
LEGACY_BUILD_MARKER = re.compile(r"# Local SE Code (?:shared )?build defaults\.")
LEGACY_BUILD_MARKER_FILES = frozenset({
    "scripts/build/configure-worktree.sh",
    "scripts/build/test_cache.py",
})
LEGACY_PROVENANCE_LINES = {
    "third-party/conpty-oxide-0.1.2/PROVENANCE.md":
        "SE Code records the specific failed console creation, anonymous-pipe creation,",
    "third-party/windows-spawn-0.1.0/PROVENANCE.md":
        "SE Code adds scoped, bounded observations of failed native calls, preserving the",
    "third-party/windows-spawn-0.1.0/src/diagnostics.rs":
        "//! SE Code's diagnostic-only addition. Native calls and their error values",
}

# Known path examples by exact file and normalized token.
WINDOWS_PATH_EXAMPLES = {
    "crates/grapt-api/R4HA_RESIDUALS.md": {'c:/workspace/repo/fixtures/rust-reconstruction'},
    "crates/grapt-api/src/wire/routes_form_tests.rs": {'e:/project'},
    "crates/grapt-cli/src/installation/acl/tests.rs": {
        'c:\\users\\example\\appdata\\local', 'c:\\users\\example\\appdata\\local\\grapt\\versions',
        'c:\\windows\\system32', 'c:\\windows\\system32\\windowspowershell\\v1.0',
        'c:\\windows\\system32\\windowspowershell\\v1.0\\powershell.exe',
    },
    "crates/grapt-cli/src/installation/mod.rs": {'c:\\...'},
    "crates/grapt-cli/src/installation/user_path.rs": {
        'c:/my tool/bin/', 'c:/users/example/bin/', 'c:\\%other%\\bin', 'c:\\another\\bin',
        'c:\\foreign', 'c:\\later', 'c:\\my tool\\bin', 'c:\\new\\bin', 'c:\\other', 'c:\\owned\\bin',
        'c:\\shadow', 'c:\\users\\example\\bin', 'c:\\users\\example\\bin-extra',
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
        'c:/my tools/grapt', 'c:/users/example/grapt', 'c:\\$cash', 'c:\\con',
        'c:\\my tools\\grapt\\bin', 'c:\\my tools\\工具', 'c:\\my tools\\工具\\bin', 'c:\\name.',
        'c:\\name.\\bin', 'c:\\next package', 'c:\\o', 'c:\\o‘brien\\工具', 'c:\\o‘‘brien\\工具\\bin',
        'c:\\o’brien\\工具', 'c:\\o’’brien\\工具\\bin', 'c:\\o‚brien\\工具', 'c:\\o‚‚brien\\工具\\bin',
        'c:\\o‛brien\\工具', 'c:\\o‛‛brien\\工具\\bin', 'c:\\packages\\b', 'c:\\packages\\b\\grapt.exe',
        'c:\\private\\grapt', 'c:\\tools\\grapt', 'c:\\tools\\grapt\\bin', 'c:\\users\\example\\grapt',
        'c:\\users\\example\\my repo', 'c:\\{', 'e:/temp/package', 'e:\\temp\\package',
    },
    "crates/grapt-cli/src/seat/tests.rs": {
        'e:/private/remote.json', 'e:/private/seat.json',
    },
    "crates/grapt-cli/src/server_log/tests.rs": {
        'c:\\users\\example\\my profile', 'c:\\users\\example\\my profile\\logs\\server.log',
    },
    "crates/grapt-cli/tests/first_run_command.rs": {
        'c:\\users\\example\\appdata\\roaming',
        'c:\\users\\example\\appdata\\roaming\\grapt\\default',
    },
    "crates/grapt-cli/tests/public_seams/acp.rs": {
        'c:/acp-fork', 'c:/catalog-retry', 'c:/workspace',
    },
    "crates/grapt-client/src/http.rs": {'c:\\work\\project a&b'},
    "crates/grapt-client/src/wire/tests.rs": {'c:/git/usr/bin/ssh.exe'},
    "crates/grapt-config/src/reload.rs": {'c:\\'},
    "crates/grapt-config/tests/support/mod.rs": {'c:\\'},
    "crates/grapt-session/src/instruction/instruction_service_tests.rs": {'c:/workspace'},
    "crates/grapt-login/src/profile_security/windows_protocol.rs": {
        'c:/private/account', 'c:/private/account synthetic_credential_not_valid',
    },
    "crates/grapt-mcp/src/host/declaration.rs": {
        'c:/../x', 'c:/x', 'c:\\work', 'c:\\work\\..\\..\\x', 'c:\\work\\child\\..', 'c:\\x',
    },
    "crates/grapt-permission/src/command_safety/lexer.rs": {'c:\\work'},
    "crates/grapt-permission/src/command_safety/tests.rs": {
        'c:/work/other/a.txt', 'c:/work/repo', 'c:\\outside\\a.txt -destination .', 'c:\\windows',
        'c:\\windows -command new-item x', 'c:\\windows\\',
        'c:\\windows\\system32\\cmd.exe /c rd /s /q build', 'c:\\windows\\x -value y',
        'c:\\work\\repo', 'c:\\work\\repo\\a', 'c:\\work\\repo\\a.txt', 'c:\\x', 'c:\\x.exe',
        'c:\\x.log', 'd:\\backup /mir', 'd:\\x',
    },
    "crates/grapt-permission/src/preset/tests.rs": {
        'c:\\profile\\service.conf', 'c:\\repo\\grapt.json', 'c:\\repo\\grapt.jsonc',
    },
    "crates/grapt-permission/src/service/http/consequences.rs": {
        'c:/git/usr/bin/literal*ssh.exe', 'c:/git/usr/bin/literal-other-ssh.exe',
    },
    "crates/grapt-permission/src/service/http/msys.rs": {'c:/git/bash.exe'},
    "crates/grapt-permission/tests/permission_http/call_literals.rs": {
        'c:/outside/approved[a', 'c:/probe', 'c:\\*', 'c:\\outside\\approved[?',
    },
    "crates/grapt-platform/src/model_inventory.rs": {'c:/absolute.json'},
    "crates/grapt-plugin/src/claude.rs": {'c:/outside'},
    "crates/grapt-engine/src/checkpoint/tests/capture.rs": {
        'c:/disposable/checkpoint-workspace', 'c:/disposable/head-change',
        'c:/disposable/input-refusals', 'c:/disposable/provider-refusal', 'c:/disposable/vcs-states',
        'c:/disposable/worktree-change', 'c:/git/common', 'c:/git/worktree', 'c:/other/common',
        'c:/other/worktree', 'c:/somewhere-else',
    },
    "crates/grapt-engine/src/checkpoint/tests/journal.rs": {'c:/disposable/journal'},
    "crates/grapt-engine/src/checkpoint/tests/restore.rs": {
        'c:/disposable/degraded-rescue', 'c:/disposable/interrupted-applied',
        'c:/disposable/interrupted-quarantine', 'c:/disposable/mismatched-receipt',
        'c:/disposable/missing-rescue', 'c:/disposable/preconditions',
        'c:/disposable/provider-vcs-assertion', 'c:/disposable/rescue-unsupported',
        'c:/disposable/restore-complete', 'c:/disposable/restore-provider-refusal',
        'c:/disposable/wrong-authority',
    },
    "crates/grapt-product/src/catalogs/tests.rs": {'e:/catalog-cache'},
    "crates/grapt-product/src/application/committed_projection_tests.rs": {
        'e:/inputs', 'e:/projection', 'e:/selection',
    },
    "crates/grapt-engine/src/continuation/tool_outputs.rs": {
        'c:\\work', 'c:\\work\\nstderr tail: not applicable\\nnext: use shell/ssh for other trees.',
    },
    "crates/grapt-product/src/execution/publication.rs": {
        'e:/project', 'e:\\project',
    },
    "crates/grapt-product/src/history_json/recovery_tests.rs": {'c:\\work'},
    "crates/grapt-product/src/mcp/resolution_tests.rs": {'c:/windows/system32/cmd.exe'},
    "crates/grapt-product/src/mcp/tests/bounds.rs": {
        'e:/projects/alpha', 'e:/projects/beta', 'e:/projects/fast', 'e:/projects/new',
        'e:/projects/one', 'e:/projects/p0', 'e:/projects/p1', 'e:/projects/p{index',
        'e:/projects/slow', 'e:/projects/two',
    },
    "crates/grapt-product/src/mcp/tests/fixtures.rs": {'e:/projects/fixture'},
    "crates/grapt-product/src/mcp/tests/liveness.rs": {
        'e:/projects/fast', 'e:/projects/slow',
    },
    "crates/grapt-product/src/mcp/tests/registry.rs": {
        'e:/projects/evict-{ordinal', 'e:/projects/one', 'e:/projects/runtime',
    },
    "crates/grapt-product/src/mcp/tests/retirement.rs": {'e:/projects/one'},
    "crates/grapt-engine/src/continuation/tool_policies.rs": {
        'c:\\work', 'c:\\work /mnt/work',
    },
    "crates/grapt-product/src/application/rewind_selection_tests.rs": {'e:/rewind-selection'},
    "crates/grapt-engine/src/file_undo/origin.rs": {'c:/origin-root'},
    "crates/grapt-product/src/tools/coding/tests/windows_paths.rs": {'c:/'},
    "crates/grapt-product/src/tools/terminal/windows_process.rs": {
        'c:\\trailing \\shell.exe', 'c:\\trailing.\\shell.exe', 'c:\\windows\\powershell.exe',
    },
    "crates/grapt-product/src/tools/tests.rs": {'e:/projects/fixture'},
    "crates/grapt-product/tests/headless/provider_error_text.rs": {
        'c:\\users\\private_profile\\project\\file',
    },
    "crates/grapt-product/tests/headless/provider_fixture.rs": {'c:\\temp'},
    "crates/grapt-product/tests/headless/tui_busy_seat.rs": {'s:\\n{'},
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
    "crates/grapt-release/tests/r6_migration.rs": {'c:/work\\'},
    "crates/grapt-runtime/src/attempt_admission/tests/session_application/runtime_and_harness/races_and_direct_placement.rs": {
        'c:/users/example', 'c:/work/canon', 'c:\\users\\example', 'c:\\work\\canon',
    },
    "crates/grapt-runtime/tests/session_application.rs": {'e:\\public-refusal'},
    "crates/grapt-sandbox/src/tests.rs": {'c:\\windows'},
    "crates/grapt-service/src/custody.rs": {
        'c:/workspace/repo', 'c:\\workspace', 'c:\\workspace\\repo', 'c:\\workspace\\repo-receipts',
        'c:\\workspace\\repo\\out', 'c:\\workspace\\repo\\receipts',
    },
    "crates/grapt-service/tests/operator_contract.rs": {
        'c:/fixtures', 'c:/workspace/repo',
    },
    "crates/grapt-service/tests/operator_contract/capability.rs": {
        'c:/fixtures', 'c:/workspace/repo', 'c:/workspace/repo-receipts', 'c:/workspace/repo/receipts',
    },
    "crates/grapt-service/tests/operator_contract/refusal.rs": {'c:/workspace/repo'},
    "crates/grapt-session/src/deletion.rs": {'e:\\legacy\\work'},
    "crates/grapt-session/tests/session_list_keyset.rs": {
        'c:/workspace/repo', 'c:\\workspace/repo', 'c:\\workspace\\repo',
    },
    "crates/grapt-stateengine-ipc/src/wire.rs": {
        'c:/se.exe', 'c:\\se.exe',
    },
    "crates/grapt-store/src/migration_engine.rs": {'e:/w'},
    "crates/grapt-store/src/migration_engine/tests.rs": {
        'c:\\', 'c:\\m\\', 'c:\\s', 'c:\\m\\s', 'c:/m/s', 'c:\\mx\\s', 'd:\\s',
    },
    "crates/grapt-store/tests/event_feed.rs": {'c:\\workspace\\repo'},
    "crates/grapt-store/tests/owned_open.rs": {'e:/w'},
    "crates/grapt-store/tests/production_migration.rs": {'e:/w\\'},
    "crates/grapt-tools/src/local/search/pattern.rs": {'c:/x'},
    "crates/grapt-tools/src/local/terminal/shim_protocol.rs": {
        'c:\\program files\\powershell\\7\\pwsh.exe', 'c:\\windows\\system32\\cmd.exe',
    },
    "crates/grapt-tui/src/backend/diff_labels.rs": {
        'c:\\work\\.known-root', 'c:\\work\\.known-root\\crates',
        'c:\\work\\.known-root\\crates\\a.rs',
    },
    "crates/grapt-tui/src/slash/expand.rs": {
        'c:\\src\\a b.rs', 'c:\\src\\a b.rs then 界 path',
    },
    "crates/grapt-types/src/capture_cursor.rs": {'c:\\workspace\\repo'},
    "crates/grapt-types/src/location.rs": {
        'c:/', 'c:/work', 'c:/work/', 'c:/workspace/repo', 'c:/x', 'c:\\workspace\\repo', 'e:/',
        'e:\\',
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
    "fixtures/rust-reconstruction/r4-operator-preflight-contract/actions.jsonl": {
        'c:/fixtures', 'c:/workspace/repo', 'c:/workspace/repo-receipts', 'c:/workspace/repo/receipts',
    },
    "fixtures/rust-reconstruction/r4-operator-preflight-contract/expected/durable.jsonl": {
        'c:/fixtures', 'c:/workspace/repo-receipts',
    },
    "fixtures/rust-reconstruction/r4-operator-preflight-contract/expected/state.json": {

        'c:/workspace/repo/receipts lies inside the repository: writing any file into the tree while a battery runs voids the run',
    },
    "fixtures/toolchain-activation/receipts/base-6fe79ddf-counterexample.json": {
        'c:\\fixtures\\rust-toolchain-delta-r1',
    },
    "fixtures/toolchain-activation/receipts/tma-188ea36a-workspace-final-windows-serialized-run.json": {
        'c:\\fixtures\\rust-toolchain-delta-r1',
        'c:\\workspace\\repo\\fixtures\\rust-reconstruction (test step',
        'e:\\temp\\tma-compose-fe4e3fa6\\tma-188ea36a-workspace-final-windows-serialized.json',
    },
    "fixtures/toolchain-activation/receipts/tma-2e4946a1-workspace-final-carrier-run.json": {
        'c:/windows/system32/openssh/ssh.exe',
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
        'c:/windows/system32/openssh/ssh.exe',
        'c:\\fixtures\\toolchain-delta-r1\\20260917222036-31cfbd65bc8a4848',
        'c:\\fixtures\\toolchain-delta-r1\\20260917222036-31cfbd65bc8a4848\\artifacts\\artifacts\\tma-mutations-receipt.json',
        'c:\\fixtures\\toolchain-delta-r1\\20260917222036-31cfbd65bc8a4848\\logs.tar.gz',
        'c:\\windows\\system32\\openssh\\scp.exe',
    },
    "remote-compute/test_profile.py": {
        'c:/workspace', 'c:/workspace/repo/fixtures/rust-reconstruction', 'c:\\workspace\\repo',
    },
    "scripts/build/gate_scratch.py": {'c:\\temp'},
    "scripts/build/removed_inputs.py": {'c:\\fixtures\\'},
    "scripts/build/test_gate_scratch.py": {'c:\\temp'},
    "scripts/build/test_publication_scan.py": {'c:\\users\\'},
    "scripts/build/test_removed_inputs.py": {'c:\\{'},
    "scripts/cache/seat-day-codex.mjs": {'d:\\d\\d:\\d\\d(?:\\.\\d{1'},
    "scripts/cache/seat-day-operations.mjs": {'d:\\d\\d:\\d\\d(?:\\.\\d+'},
    "scripts/package/windows_package.py": {'c:\\program files'},
    "scripts/release/build_artifacts.py": {
        'c:/users/', 'c:\\users\\', 'e:/', 'e:\\',
    },
    "scripts/release/test_build_artifacts.py": {
        'c:/users/example/src/lib.rs',
        'c:\\users\\',
        'c:\\users\\example\\.cargo\\registry\\src\\foo.rs',
        'c:\\users\\example\\src\\lib.rs',
        'c:\\users\\example\\work\\lib.rs',
        'e:/',
        'e:/workspace/crates/grapt-app/src/main.rs',
        'e:\\',
        'e:\\workspace\\crates\\grapt-app\\src\\main.rs',
        'e:\\workspace\\src\\main.rs',
    },
    "third-party/conpty-oxide-0.1.2/src/backend_tests.rs": {
        'c:\\a', 'c:\\a\\0b',
    },
    "third-party/conpty-oxide-0.1.2/src/error_tests.rs": {
        'c:\\app', 'c:\\app\\conpty.dll',
    },
    "third-party/regress-0.10.5/tests/escape_tests.rs": {'c:\\program files\\myapp'},
    "third-party/regress-0.10.5/tests/pcre_tests.rs": {'d:\\d\\d'},
    "third-party/se-windows-ipc-client-0.1.4/src/volume.rs": {'c:\\state'},
    "third-party/windows-spawn-0.1.0/README.md": {'c:\\windows\\system32\\cmd.exe'},
    "third-party/windows-spawn-0.1.0/examples/managed_output.rs": {'c:\\windows\\system32\\cmd.exe'},
    "third-party/windows-spawn-0.1.0/examples/suspended_inspection.rs": {'c:\\windows\\system32\\cmd.exe'},
    "third-party/windows-spawn-0.1.0/src/plan.rs": {'c:\\'},
    "third-party/windows-spawn-0.1.0/src/transaction.rs": {'c:\\path with spaces\\'},
}

# Exact drive tokens in captured fixture data, operator examples and held automation.
# Hash the spelling so the policy does not republish those paths.
WINDOWS_PATH_DIGESTS = {
    "crates/grapt-api/tests/j01_real_model_catalog.json": {
        "3834d600c9d8ba9994ef3b998195aecf11476fc853b715d2e8caaaf91ab07627",
        "49968e7463f474b83326a2bc3e6abeb8644b01102e7527dbc2992ba87934a275",
    },
    "crates/grapt-api/tests/model_list_capacity.rs": {
        "3834d600c9d8ba9994ef3b998195aecf11476fc853b715d2e8caaaf91ab07627",
        "49968e7463f474b83326a2bc3e6abeb8644b01102e7527dbc2992ba87934a275",
    },
    "docs/BUILD-AND-LAND.md": {
        "a110a23dda4e30e9b1e42fac27d80dd5bfa80605c78203861503f491630769e2",
    },
    "docs/SANDBOX.md": {
        "37ac0dfe42cc4e189607720d504e7d992a5a01934441c7ec12a0f4d59abac913",
    },
    "docs/daily-driver/PERMISSIONS.md": {
        "0f000a71b69ca54357a14301c0115f5a5cc76da79618828f8c45008242ad9c1e",
        "dbc675eccf840deb4d31fa3c315d345f3a99eb61ddd105a51f888539bfee82ce",
    },
    "docs/daily-driver/STATEENGINE-SEAT.md": {
        "376a2819feed6b832e1faff975721747b391f6470638ea6902ccd4f61a70dce9",
        "cbd6cbc46074b567f8de5b30d21011d0001403a7d85545b2c8c1029ac91d5997",
        "ed7edf001f980dd89637dc80e3af15fac8602b4a017e7f4b0eaf7e532779cd7b",
    },
    "docs/guides/HOOKS.md": {
        "bfb4e5aa1dedbd2d3998e2f91728e95e6527b3d3ab6a5777ac90851a0fe537af",
    },
    "docs/guides/WINDOWS_TOOLS.md": {
        "00b11ba79163903f0fdc25f7372e2914b0c9465b8cf4cfb02800a38ab18b92a8",
    },
    "docs/stateengine-native/WORKFLOW.md": {
        "026c8be4f8540aeca9f904e867df199bd2a5850afe2922dfae85854b25610993",
        "4b2b4ecabbc9df3bc5bf2c03487219516f189719a1fa4d8ebb1d0cada5d2924c",
        "4c5c53ba0bd3195c609a912a6946fab2015a0e9dca76156a1f668eb3fc077e28",
        "6d77799c59ef59cace9a06915672778e845e0ae320b0e4591e408c020da7f6ca",
        "82a97e38618d9a2e95987639990e6b926d684c62bb57ed4a516549c7cfeee4e5",
        "8682ae202412190ae46de54e0d189031f4f1eb982cff94bdde57632957635fb3",
        "8b80fe4ba1595a29dd17990d265a00d0a6eca6bbf088f7da54f4178c32e7ab11",
    },
    "scripts/build/install_windows_retention.ps1": {
        "b70a29cd8c3e951b4853fd525aa4e7c7e534bfcf9b9bb686d8e934bedb59231d",
    },
    "scripts/build/test_batch_pipeline.py": {
        "4bea9b0c6f990cd44671de82eff37dbec6e4d573a15a93ad8b9a58ac56bc54ba",
    },
    "scripts/build/test_batch_reconcile.py": {
        "4bea9b0c6f990cd44671de82eff37dbec6e4d573a15a93ad8b9a58ac56bc54ba",
    },
    "scripts/build/test_merge_batch.py": {
        "fa38719c2a1a6d91ae8a1b22a0629d3c665710b39d0e99a0017614114433181e",
    },
    "scripts/build/test_nightly_remote.py": {
        "fa38719c2a1a6d91ae8a1b22a0629d3c665710b39d0e99a0017614114433181e",
    },
    "scripts/build/windows_native.ps1": {
        "2669b9f11655db24a153dd6fcee0e615aa3d415d0e4ae0dc8b4ac7151f4843ba",
    },
    "scripts/build/windows_native.py": {
        "2f1e302555d8c8a565bf17d70c838005dd350c17ac5dc0fab3842db97461ec13",
        "4e9c2e1b5c0ff46460ada4e4b1c948870a184800c283c086ce201cab3b002dd3",
    },
    "scripts/build/windows_native_environment.py": {
        "80b2aeecc1015ab3b83966565baf3db5ea25e5923cfc99b0db6b3c206c4d0868",
    },
    "scripts/build/windows_native_worker.py": {
        "2628e43d24e8f0aae1263c5f4d4919df98f31fba47c1700354e96632cf4dd05a",
        "6df795b464868dbadee5756c9f93838e68225153af0f88dc56090809621ea982",
    },
    "scripts/native-tui/ATTENDED-RUNBOOK.md": {
        "0b2308fc70ca6cf4b1cec9919d3119165ca657114a1ba7261a212f8cac94ac39",
        "1b08870de9c890dde29ce1814219ea334fdae4f4f5be807ad37a1974feb2537b",
        "24dc01e70d7a4d831a620617ffc814cc4b384a4655aaaf09dd0003c6f938c323",
        "2617b403d4cc574a964f084256b485c70827b1fd248503b77a80094853e57481",
        "32cf7db1ff2a8ecc613e5675e0cfc49a37ccf8f885b3a7782a7bf2990a54fccc",
        "46d381b7a7a7e3c0a210ec1163a4ba7a1463f0b40cf190dd3dcadd7324fb30f0",
        "51048fc1bb2068ff2c1909855341427462f660bb488b45e2cb0417d0093ee54f",
        "7c55ff8ea12e1fb25e71511da8392810b7269b48f946713fbdff9dd4ea2ad704",
        "99cf86b22177ce567f84a5c6f550138a22ecbeec8c2fad210a910ba517bf9fc7",
        "c2df05ad52ccb74aafd7bf67725c5016c4ef2de353c3e6d33955d2c75fa6622a",
        "f1118e373cfe0a9bc97bd5731388f3a88456f42e50bf2e19f6704baad2b03ca7",
        "f5c302e4dc76e998b80270d0324b34d3539c2aef5b3bf05bd08d89cf24cbe21c",
        "f6d35f2746aca1df8b4d1f38ade6b25bbedff48c3b86e82cce502d527f990096",
    },
    "scripts/package/native_package.py": {
        "137a07acd799d7953772c924a8118cb989849b89e51831abd932b639f32c948b",
    },
    "scripts/stateengine-native/WINDOWS-BOUND-MCP.md": {
        "11ab412e135caf905cd56a3382db0a445e1a2559d559f3add1cc556335e9cbea",
    },
    "scripts/stateengine-native/r_windows_reliability.py": {
        "563d99aca82dd0cabcb905d63eaeb3af0816430bb7cf0bee7fea62eadbc8a2c8",
        "b00330a6cd06c215437d075d700562a36ac0148927906ba1f93779aeae9d4d5c",
    },
    "scripts/stateengine-native/r_windows_tools.py": {
        "a110a23dda4e30e9b1e42fac27d80dd5bfa80605c78203861503f491630769e2",
    },
    "scripts/stateengine-native/real_seat_control.py": {
        "6a36db542a3a8febe40492f1c6428235df1f26d9a724446a1f1f548e6b3297e8",
        "a110a23dda4e30e9b1e42fac27d80dd5bfa80605c78203861503f491630769e2",
    },
    "scripts/stateengine-native/test_real_seat.py": {
        "6036a76bcac5a8e8be38efef2812c50aba9813ae8e5732b6715302ab8f5f46c0",
        "6de0628c5b5de714a73226768fbb605993d4c30f272c710076bbacee99ff8df1",
        "973f0804122fd0dae69e4bd5a7d86bf6e842844be8a0670ce97c739828b7e1cb",
        "9fff7691af7bd1ed8e82015252c1ddf8c037529e5e67d084982200781345be9c",
    },
    "scripts/stateengine-native/test_real_seat_launch.py": {
        "255c4de68d2b2eb85fb8bbff7c760bea667bc35cf49668cfce7f5f001b40bcc0",
        "9151b5313338068ca9dd64a1d5f21da949fe205f4507a0ac671f9925b66e7149",
        "a996cf9a345d697d0e07ed1bec697e52eabb8c569cd39e4f10fbee2ff9a7ee43",
        "c61dad70ef350dfd7b25180fa138b498573bc7fa73c1061f2b6f7939fd38289c",
    },
    "scripts/stateengine-native/windows_bound_mcp.py": {
        "563d99aca82dd0cabcb905d63eaeb3af0816430bb7cf0bee7fea62eadbc8a2c8",
        "a110a23dda4e30e9b1e42fac27d80dd5bfa80605c78203861503f491630769e2",
        "f92d16f967a1b34701a0e772ed17c57aa9e1462f1e4db5baa95583fd158c50e4",
    },
    "scripts/windows/tests/recover-legacy-sign-in.ps1": {
        "76b96482d9d20554b0805759d1dc3eaa9627e51a5a3d3d0caacd17c8885c377d",
    },
}

# Exact provenance records preserve the historical attribution.
LEGACY_NOTICE_DIGESTS = {
    "notices/10-adoptions/compaction-recovery-reference.md":
        "b8d4e42bfcb721a109253c1a767a02ec0663c98a2bfa591cb283254381806635",
    "notices/10-adoptions/current-request-summary.md":
        "2c991e2df41cebfcd99192cd018955a72d6742fe6c4d277bbbe49ffc9fda233c",
    "notices/10-adoptions/summary-request-quotes.md":
        "5d48717a301d93a97b92775c03539790463ecf51c9f61b63693ec1381d2252f9",
}


def _publication_violation(line, path):
    examples = WINDOWS_PATH_EXAMPLES.get(path, ())
    digests = WINDOWS_PATH_DIGESTS.get(path, ())
    for match in WINDOWS_DRIVE.finditer(line) if ":" in line else ():
        spelling = re.sub(r"\\+", r"\\", match.group().rstrip()).casefold()
        if spelling not in examples and (not digests or sha256(spelling.encode()).hexdigest() not in digests):
            return "windows-drive-path"
    dated_digests = DATED_RUN_DIGESTS.get(path, ())
    if "-" in line and (FLEET_RUN.search(line) or any(
            (not dated_digests or sha256(match.group().encode()).hexdigest() not in dated_digests)
            for match in DATED_RUN.finditer(line))):
        return "fleet-run-id"
    if line.rstrip("\r") == LEGACY_PROVENANCE_LINES.get(path):
        return None
    notice_digest = LEGACY_NOTICE_DIGESTS.get(path)
    if notice_digest and sha256(line.rstrip("\r").encode()).hexdigest() == notice_digest:
        return None
    if path == "scripts/build/install_schedules.py":
        line = LEGACY_SHELL_MARKER.sub("", line)
    if path in LEGACY_BUILD_MARKER_FILES:
        line = LEGACY_BUILD_MARKER.sub("", line)
    if "\\" in line:
        line = ASCII_ESCAPE.sub(lambda match: chr(int(match.group(1) or match.group(2), 16)), line)
    if LEGACY_COPY.search(line):
        return "legacy-product-copy"
    return None


def _git_bytes(*args):
    return subprocess.check_output(["git", *args])


def _decode(data):
    # Decode without newline translation so LF is the only line delimiter.
    return data.decode("utf-8", "replace")


def _git(*args):
    return _decode(_git_bytes(*args))


def _is_text(path, data):
    return b"\0" not in data or Path(path).suffix.lower() in TEXT_SUFFIXES


def _text_lines(path, data):
    if _is_text(path, data):
        yield from _decode(data).split("\n")


def commits_between(base, head="HEAD"):
    """New commits between base and head, merges included."""
    return _git("rev-list", base + ".." + head).split()


def _commit_changes(sha):
    parents = _git("log", "-1", "--format=%P", sha).split()
    comparison = (parents[0], sha) if parents else ("--root", sha)
    # A move is a deletion and an addition. Inspect the entire destination
    # blob under destination rules, even when its bytes have not changed.
    records = iter(_git_bytes(
        "diff-tree", "-r", "--raw", "--no-abbrev", "--no-commit-id", "--no-renames",
        "--diff-filter=AMT", "-z", *comparison,
    ).split(b"\0")[:-1])
    for header, raw_path in zip(records, records, strict=True):
        old_mode, new_mode, old_blob, new_blob, _status = _decode(header[1:]).split()
        path = os.fsdecode(raw_path)
        if path != SELF_PATH:
            yield path, old_mode, new_mode, old_blob, new_blob


def _changed_lines(path, old_mode, new_mode, old_blob, new_blob):
    if new_mode == "160000" or old_blob == new_blob:
        return
    data = _git_bytes("cat-file", "blob", new_blob)
    if old_mode != new_mode and (old_mode in {"000000", "160000", "120000"} or new_mode == "120000"):
        yield from _text_lines(path, data)
        return
    if not _is_text(path, data):
        return
    # Blob IDs keep the diff independent of path attributes. Force text for
    # designated text that contains NUL, and use only LF-delimited hunk lines.
    in_hunk = False
    for line in _git("diff", "--text", "--no-ext-diff", "--no-textconv", "--no-color", "-U0",
                     "--output-indicator-new=+", old_blob, new_blob).split("\n"):
        if line.startswith("@@"):
            in_hunk = True
        elif in_hunk and line.startswith("+"):
            yield line[1:]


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


SEAT_RULES = (("seat-lane-name", SEAT_LANE), ("seat-folder", SEAT_FOLDER), ("seat-name", SEAT_NAME))


def _seat_violation(line):
    for rule, pattern in SEAT_RULES:
        if pattern.search(line):
            return rule
    return None


def _hygiene_violation(line, name=None, path=None, *, checkout=False):
    seat_candidate = SEAT_HINT.search(line)
    if checkout and not seat_candidate:
        return _publication_violation(line, path)
    filtered = _exempt(line, path)
    if not checkout:
        tokens = re.findall(r'[A-Z][a-z]+', REQUIRED_AUTHOR_NAME if name is None else name)
        if tokens and re.search(r'(^|[^A-Za-z])(?:' + '|'.join(map(re.escape, tokens)) +
                                r')($|[^A-Za-z])', filtered):
            return 'personal-name'
        for rule, rx in HYGIENE:
            if rx.search(filtered):
                return rule
    if seat_candidate and (rule := _seat_violation(filtered)):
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
        for path, *blobs in _commit_changes(sha):
            rule = _hygiene_violation(path, identity[0])
            if rule:
                out.append(f"publication-scan: {sha[:10]}: {path}: {rule}: file path")
            for line in _changed_lines(path, *blobs):
                if not line.strip():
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


def _checkout_bytes(root, path):
    file = root / path
    if not file.parent.resolve().is_relative_to(root):
        raise ValueError(f"Tracked path leaves the checkout: {path!r}")
    try:
        mode = file.lstat().st_mode
        if stat.S_ISLNK(mode):
            return os.fsencode(os.readlink(file))
        if stat.S_ISREG(mode):
            return file.read_bytes()
    except FileNotFoundError:
        return None  # A tracked file can be absent from a sparse or dirty checkout.
    return None  # Directory or other non-file entry.


def check_checkout():
    """Check tracked paths and publication copy in the working tree."""
    root = Path(_git("rev-parse", "--show-toplevel").removesuffix("\n")).resolve()
    violations = []
    paths = _git_bytes("ls-files", "--cached", "--deduplicate", "--full-name", "-z").split(b"\0")[:-1]
    for raw_path in paths:
        path = os.fsdecode(raw_path)
        if path == SELF_PATH:
            continue
        rule = _hygiene_violation(path, checkout=True)
        if rule:
            violations.append(f"publication-scan: {path}: {rule}: file path")
        data = _checkout_bytes(root, path)
        if data is None:
            continue
        for number, line in enumerate(_text_lines(path, data), 1):
            rule = _hygiene_violation(line, path=path, checkout=True)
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
