#!/usr/bin/env python3
"""Enforce monotonic shrinking of the structural ratchet ledgers against a base commit.

Local Rust tests read only the working tree (zero git-history dependency).
CI and the gate script invoke this checker with the trusted base commit so a
pull request cannot add new debt and edit the ledger in the same change.

usage: ratchet_monotonic.py <base-commit>
"""
from collections import Counter
import io
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tarfile
import tempfile
import tomllib


ROOT = Path(__file__).resolve().parents[2]
INCLUDE_RATCHET = 'crates/grapt-types/tests/include-ratchet.json'
LEGACY_RATCHET = 'crates/grapt-types/tests/legacy-expect-ratchet.json'
# `{"entries": {owner: {key: count}}}` ledgers of the structural_laws test.
STRUCTURAL_DIR = 'crates/grapt-types/tests/structural_laws'
STRUCTURAL_RATCHETS = tuple(
    f'{STRUCTURAL_DIR}/{name}-ratchet.json'
    for name in ('allow', 'super', 'reachability', 'test-weight', 'test-double',
                 'string-error', 'god-file', 'god-struct', 'mega-enum', 'micro-file',
                 'module-cycles'))
TEST_WEIGHT_RATCHET = f'{STRUCTURAL_DIR}/test-weight-ratchet.json'
# REVIEW GATE: each accepted change of what the test-weight law divides by,
# as (base denominator, head denominator). Ratios over different
# denominators cannot be compared, so a listed change skips the comparison
# of the test-weight ledger for that one landing; it re-bases the ledger.
# - It is inert once the base carries the head's denominator: the pair only
#   matches a base that still lacks it.
# - Any unlisted change, including dropping the field again, is refused.
# - The head must be the denominator the Rust law computes
#   (`DENOMINATOR` in structural_laws/test_weight.rs); a test ties them.
# Adding a pair is a policy change: it needs its own reviewed justification.
DENOMINATOR_CHANGES = frozenset({(None, 'shipped')})


# REVIEW GATE (owner ruling): grapt-product's test-weight entry may rise only
# when its code is extracted into the layer crates below. A landing that does
# not raise it runs nothing extra and carries no extra ledger field. One that
# does is weighed: head's own law weighs the head and base trees, so both
# sides are counted by the same rules, and any missing weight refuses.
EXTRACTION_SOURCE = 'grapt-product'
EXTRACTION_TARGETS = (
    'grapt-connections',
    'grapt-engine',
    'grapt-extensions',
    'grapt-sandbox',
    'grapt-session',
    'grapt-tools',
)
EXTRACTION_MAX_RATIO = 1650
RATIO_KEY = 'test lines per 1000 production lines'
# The law weighs the tree `GRAPT_LAW_ROOT` names (head's own tree when it is
# unset), prints that tree's canonical root and each crate's weight; a test
# ties these to structural_laws.rs. The law refuses an override inside its
# own workspace, and `check_cargo_config` refuses one a repository `.cargo`
# config would set, so head cannot point the law at a forged tree.
LAW_ROOT = 'GRAPT_LAW_ROOT'
LAW_ROOT_LINE = 'law root: '
# A raise is weighed only by the law as base has it, so one change cannot
# both raise the entry and weaken what weighs it.
LAW_SOURCES = ('crates/grapt-types/Cargo.toml', 'crates/grapt-types/tests/structural_laws.rs',
               f':(glob){STRUCTURAL_DIR}/**/*.rs')
CARGO_CONFIG = re.compile(r'(^|/)\.cargo/config(\.toml)?$')
LAW_TEST = ('cargo', 'test', '--locked', '-p', 'grapt-types', '--test', 'structural_laws', '--',
            'production_source_obeys_structural_laws', '--exact', '--nocapture')
WEIGHT_LINE = re.compile(r'(\S+): (\d+) test / (\d+) production lines')


def law_weights(root, tree=None):
    """Return ({crate: (production, test)}, problem) as head's law weighs
    `tree`, or head itself, with no override, when `tree` is None."""
    env = {name: value for name, value in os.environ.items() if name != LAW_ROOT}
    if tree is not None:
        env[LAW_ROOT] = str(tree)
    wanted = str(Path(root if tree is None else tree).resolve())
    try:
        run = subprocess.run(LAW_TEST, cwd=root, env=env, capture_output=True, text=True, timeout=3600)
    except (OSError, subprocess.TimeoutExpired) as error:
        return None, f'{TEST_WEIGHT_RATCHET}: could not weigh {tree}: {error}'
    weights = {}
    for line in run.stdout.splitlines():
        match = WEIGHT_LINE.fullmatch(line.strip())
        if match:
            weights[match[1]] = (int(match[3]), int(match[2]))
    if EXTRACTION_SOURCE not in weights:
        detail = run.stderr.strip()[-400:] or f'exit {run.returncode}'
        return None, f'{TEST_WEIGHT_RATCHET}: weighing {wanted} gave no {EXTRACTION_SOURCE} weight: {detail}'
    weighed = [line.strip()[len(LAW_ROOT_LINE):].removeprefix('\\\\?\\')
               for line in run.stdout.splitlines() if line.strip().startswith(LAW_ROOT_LINE)]
    if weighed != [wanted]:
        return None, f'{TEST_WEIGHT_RATCHET}: asked to weigh {wanted}, the law weighed {weighed or "no stated root"}'
    return weights, None


def law_changed(root, base):
    """A problem when head's law differs from base's, else None."""
    try:
        run = subprocess.run(['git', 'diff', '--name-only', base, '--', *LAW_SOURCES], cwd=root,
                             capture_output=True, text=True, timeout=60)
    except (OSError, subprocess.TimeoutExpired) as error:
        return f'{TEST_WEIGHT_RATCHET}: could not compare the law with base: {error}'
    if run.returncode != 0:
        return f'{TEST_WEIGHT_RATCHET}: could not compare the law with base: {run.stderr.strip()}'
    changed = run.stdout.splitlines()
    if changed:
        return (f'{TEST_WEIGHT_RATCHET}: {EXTRACTION_SOURCE} may rise only under the law base has; '
                f'land these changes separately first: {changed}')
    return None


def check_cargo_config(root):
    """Problems for any tracked cargo config that would set the law's root."""
    listing = subprocess.run(['git', 'ls-files', '-z'], cwd=root, capture_output=True, timeout=60)
    if listing.returncode != 0:
        return [f'could not list tracked files to find cargo configs: exit {listing.returncode}']
    problems = []
    for rel in filter(CARGO_CONFIG.search, listing.stdout.decode(errors='replace').split('\0')):
        try:
            env = tomllib.loads((Path(root) / rel).read_text(encoding='utf-8')).get('env', {})
        except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError) as error:
            problems.append(f'{rel}: unreadable cargo config: {error}')
            continue
        if not isinstance(env, dict) or any(name.upper() == LAW_ROOT for name in env):
            problems.append(f'{rel}: a repository cargo config may not set {LAW_ROOT}; '
                            'it would point the structural laws at another tree')
    return problems


def extraction_weights(root, base):
    """Return ((base, head) weights, problem), both weighed by head's law,
    which must be base's own."""
    problem = law_changed(root, base)
    if problem is not None:
        return None, problem
    head, problem = law_weights(root)
    if problem is not None:
        return None, problem
    archive = subprocess.run(['git', 'archive', '--format=tar', base], cwd=root,
                             capture_output=True, timeout=600)
    if archive.returncode != 0:
        detail = archive.stderr.decode(errors='replace').strip() or f'exit {archive.returncode}'
        return None, f'{TEST_WEIGHT_RATCHET}: failed to export base {base!r}: {detail}'
    with tempfile.TemporaryDirectory() as scratch:
        try:
            with tarfile.open(fileobj=io.BytesIO(archive.stdout)) as tree:
                tree.extractall(scratch, filter='data')
        except (OSError, tarfile.TarError) as error:
            return None, f'{TEST_WEIGHT_RATCHET}: failed to unpack base {base!r}: {error}'
        weighed, problem = law_weights(root, scratch)
    return (None, problem) if problem is not None else ((weighed, head), None)


def exact_per_mille(production, test):
    """Exact ceil(test * 1000 / production), matching Rust test_weight::Weight::per_mille."""
    return (test * 1000 + production - 1) // production


def check_extraction(base, head, head_ratio):
    """Problems with raising grapt-product's entry; empty only for a real extraction."""
    prefix = f'{TEST_WEIGHT_RATCHET}: {EXTRACTION_SOURCE} rose without a verified extraction:'
    (base_prod, base_test), (head_prod, head_test) = base[EXTRACTION_SOURCE], head[EXTRACTION_SOURCE]
    problems = []
    if head_ratio > EXTRACTION_MAX_RATIO:
        problems.append(
            f'{prefix} ledger entry {head_ratio} exceeds the extraction ceiling of '
            f'{EXTRACTION_MAX_RATIO}; migrate tests alongside code')
    if head_test > base_test:
        problems.append(f'{prefix} its test lines grew from {base_test} to {head_test}')
    if head_prod <= 0:
        problems.append(f'{prefix} its production lines fell to {head_prod}')
    elif head_prod >= base_prod:
        problems.append(f'{prefix} its production lines did not shrink ({base_prod} -> {head_prod})')
    if head_prod > 0:
        exact = exact_per_mille(head_prod, head_test)
        if head_ratio != exact:
            problems.append(
                f'{prefix} ledger entry {head_ratio} must match the exact weighed ratio {exact}')
    moved_from = sum(base.get(target, (0, 0))[0] for target in EXTRACTION_TARGETS)
    moved_to = sum(head.get(target, (0, 0))[0] for target in EXTRACTION_TARGETS)
    if moved_to <= moved_from:
        problems.append(f'{prefix} no extraction target gained production lines '
                        f'({moved_from} -> {moved_to})')
    # Extraction moves code, it does not delete it: at least 90% of the
    # production lines grapt-product sheds must land in the targets.
    elif (moved_to - moved_from) * 10 < (base_prod - head_prod) * 9:
        problems.append(f'{prefix} it shed {base_prod - head_prod} production lines but the '
                        f'extraction targets gained only {moved_to - moved_from}; at least 90% must land there')
    return problems


def source_ratio(doc):
    entries = doc.get('entries')
    entry = entries.get(EXTRACTION_SOURCE) if isinstance(entries, dict) else None
    ratio = entry.get(RATIO_KEY) if isinstance(entry, dict) else None
    return ratio if type(ratio) is int else None


def check_test_weight(base_doc, head_doc, moved=None, weigh=None):
    """The test-weight ledger: shrink-only, except a weighed extraction may
    raise grapt-product's entry. Every other entry, the workspace included,
    is compared exactly as any ledger is; `weigh` runs only for a raise."""
    if base_doc is None:
        return []
    base_ratio, head_ratio = source_ratio(base_doc), source_ratio(head_doc)
    if base_ratio is None or head_ratio is None or head_ratio <= base_ratio:
        return check_entries_ratchet(TEST_WEIGHT_RATCHET, base_doc, head_doc, moved)
    entries = head_doc['entries']
    held = {**head_doc, 'entries': {
        **entries, EXTRACTION_SOURCE: {**entries[EXTRACTION_SOURCE], RATIO_KEY: base_ratio}}}
    problems = check_entries_ratchet(TEST_WEIGHT_RATCHET, base_doc, held, moved)
    if head_ratio > EXTRACTION_MAX_RATIO:
        problems.append(
            f'{TEST_WEIGHT_RATCHET}: {EXTRACTION_SOURCE} ratio {head_ratio} exceeds '
            f'the extraction ceiling of {EXTRACTION_MAX_RATIO}; migrate tests alongside code')
    listed = sorted(target for target in EXTRACTION_TARGETS if target in entries)
    if listed:
        problems.append(f'{TEST_WEIGHT_RATCHET}: extraction targets must stay at or below 1000: {listed}')
    if problems:
        return problems
    if weigh is None:
        return [f'{TEST_WEIGHT_RATCHET}: {EXTRACTION_SOURCE} rose and nothing weighed an extraction']
    weights, problem = weigh()
    return [problem] if problem is not None else check_extraction(*weights, head_ratio)


def check_denominator(base_doc, head_doc):
    """Return (rebased, problems) for the test-weight ledger's denominator."""
    if base_doc is None:
        return False, []
    base = base_doc.get('denominator')
    head = head_doc.get('denominator')
    if base == head:
        return False, []
    if (base, head) in DENOMINATOR_CHANGES:
        return True, []
    return False, [f'{TEST_WEIGHT_RATCHET}: denominator changed from {base!r} to {head!r}; '
                   'only a change listed in DENOMINATOR_CHANGES may re-base the ledger']


def structural_ratchets(root, base):
    """Every structural ledger known, present on head or on base, so a new
    or deleted ledger cannot escape the check."""
    found = set(STRUCTURAL_RATCHETS)
    found.update(path.relative_to(root).as_posix()
                 for path in Path(root, STRUCTURAL_DIR).glob('*-ratchet.json'))
    listing = subprocess.run(['git', 'ls-tree', '--name-only', base, '--', STRUCTURAL_DIR + '/'],
                             cwd=root, capture_output=True, text=True, timeout=30)
    if listing.returncode != 0:
        return None, f'{STRUCTURAL_DIR}: failed to list base commit {base!r}: {listing.stderr.strip()}'
    found.update(line for line in listing.stdout.splitlines() if line.endswith('-ratchet.json'))
    return sorted(found), None


def verify_base_commit(root, base):
    """Fail closed if `base` is not a valid commit in `root`."""
    if not base or not base.strip():
        return 'base commit must not be empty'
    probe = subprocess.run(['git', 'rev-parse', '--verify', '--quiet', f'{base}^{{commit}}'],
                           cwd=root, capture_output=True, text=True, timeout=30)
    if probe.returncode != 0:
        return f'unknown or invalid base commit {base!r}'
    return None


def git_show_json(root, base, relpath):
    """Return (doc, error) at base:relpath.

    Returns (None, None) ONLY when `git ls-tree` succeeds and proves the path
    did not exist in `base`. Any git/IO error or invalid JSON fails closed.
    """
    probe = subprocess.run(['git', 'ls-tree', '--name-only', base, '--', relpath],
                           cwd=root, capture_output=True, text=True, timeout=30)
    if probe.returncode != 0:
        detail = probe.stderr.strip() or f'exit {probe.returncode}'
        return None, f'{relpath}: failed to inspect base commit {base!r}: {detail}'
    if not probe.stdout.strip():
        return None, None
    read = subprocess.run(['git', 'show', f'{base}:{relpath}'],
                          cwd=root, capture_output=True, text=True, timeout=30)
    if read.returncode != 0:
        detail = read.stderr.strip() or f'exit {read.returncode}'
        return None, f'{relpath}: failed to read blob at {base!r}: {detail}'
    try:
        return json.loads(read.stdout), None
    except json.JSONDecodeError as error:
        return None, f'{relpath}: invalid JSON at {base!r}: {error}'


def normalize_include_carriers(document):
    carriers = document.get('carriers', {})
    out = {}
    for carrier, entry in carriers.items():
        fragments = entry.get('fragments', []) if isinstance(entry, dict) else entry
        out[carrier] = Counter(fragments)
    return out


def check_include_ratchet(base_doc, head_doc):
    if base_doc is None:
        return []
    base = normalize_include_carriers(base_doc)
    head = normalize_include_carriers(head_doc)
    problems = []
    for carrier, fragments in sorted(head.items()):
        if carrier not in base:
            problems.append(f'{INCLUDE_RATCHET}: new carrier {carrier} added vs base')
            continue
        base_counts = base[carrier]
        for fragment, count in sorted(fragments.items()):
            base_count = base_counts.get(fragment, 0)
            if count > base_count:
                problems.append(
                    f'{INCLUDE_RATCHET}: new fragment {fragment} added under {carrier} '
                    f'({count} > {base_count}) vs base')
    return problems


def check_legacy_ratchet(base_doc, head_doc):
    if base_doc is None:
        return []
    base = base_doc.get('files', {})
    head = head_doc.get('files', {})
    problems = []
    for path, lints in sorted(head.items()):
        if path not in base:
            problems.append(f'{LEGACY_RATCHET}: new file {path} added vs base')
            continue
        base_lints = base[path]
        if not isinstance(base_lints, dict) or not isinstance(lints, dict):
            problems.append(f'{LEGACY_RATCHET}: {path} must map lint names to counts')
            continue
        for lint, count in sorted(lints.items()):
            if lint not in base_lints:
                problems.append(f'{LEGACY_RATCHET}: new lint {lint} added in {path} vs base')
            elif count > base_lints[lint]:
                problems.append(
                    f'{LEGACY_RATCHET}: {path} lint {lint} grew from {base_lints[lint]} to {count} vs base')
    return problems


def byte_identical_move(root, base):
    """Return moved(owner, sources): the one source an owner was moved from.

    A source qualifies only when it is gone from head and its committed blob
    on base is the exact blob Git would store for the head owner (checkout
    filters such as `core.autocrlf` applied), so the moved file cannot carry
    wider or different debt. A git error matches nothing. Pairings are shared
    by every ledger checked with this `moved`: a source moves to one owner and
    an owner comes from one source, so one file cannot split its debt.
    """
    committed = {}
    paired = {}

    def git_oid(*args):
        out = subprocess.run(['git', *args], cwd=root, capture_output=True, timeout=60)
        return out.stdout.strip() if out.returncode == 0 and out.stdout.strip() else None

    def base_oid(path):
        if path not in committed:
            committed[path] = git_oid('rev-parse', '--verify', '--quiet', f'{base}:{path}')
        return committed[path]

    def moved(owner, sources):
        # Only a regular in-workspace file reached through no symlink or `..`.
        workspace = Path(root).resolve()
        target = workspace.joinpath(*Path(owner).parts)
        if (target.resolve() != target or not target.is_relative_to(workspace)
                or not target.is_file()):
            return None
        head = git_oid('hash-object', '--', owner)
        if head is None:
            return None
        taken = {source: dest for dest, source in paired.items()}
        source = next((source for source in sources
                       if paired.get(owner, source) == source
                       and taken.get(source, owner) == owner
                       and not os.path.lexists(workspace / source) and base_oid(source) == head),
                      None)
        if source is not None:
            paired[owner] = source
        return source

    return moved


def check_entries_ratchet(relpath, base_doc, head_doc, moved=None):
    """No new owner or key, and no count above its base value.

    An owner new on head inherits the entries of a base owner it was moved
    from (`moved`), when that base owner is no longer listed; each base owner
    is inherited at most once.
    """
    if base_doc is None:
        return []
    base = base_doc.get('entries', {})
    head = head_doc.get('entries')
    if not isinstance(head, dict):
        return [f'{relpath}: entries must be an object']
    unclaimed = sorted(owner for owner in base if owner not in head)
    if moved is not None:
        base = dict(base)
        for owner in sorted(owner for owner in head if owner not in base):
            source = moved(owner, unclaimed)
            if source is not None:
                unclaimed.remove(source)
                base[owner] = base[source]
    problems = []
    for owner, keys in sorted(head.items()):
        if owner not in base:
            problems.append(f'{relpath}: new owner {owner} added vs base')
            continue
        if not isinstance(keys, dict) or not isinstance(base[owner], dict):
            problems.append(f'{relpath}: {owner} must map keys to counts')
            continue
        for key, count in sorted(keys.items()):
            if key not in base[owner]:
                problems.append(f'{relpath}: new key {key} added under {owner} vs base')
            elif not isinstance(count, int) or count > base[owner][key]:
                problems.append(
                    f'{relpath}: {owner} {key} grew from {base[owner][key]} to {count} vs base')
    return problems


def check(root, base):
    base_error = verify_base_commit(root, base)
    if base_error is not None:
        return [base_error]
    structural, listing_error = structural_ratchets(root, base)
    if listing_error is not None:
        return [listing_error]
    moved = byte_identical_move(root, base)
    problems = check_cargo_config(root)
    for relpath, checker in (
        (INCLUDE_RATCHET, check_include_ratchet),
        (LEGACY_RATCHET, check_legacy_ratchet),
        *((path, lambda b, h, path=path: check_entries_ratchet(path, b, h, moved))
          for path in structural if path != TEST_WEIGHT_RATCHET),
        (TEST_WEIGHT_RATCHET, lambda b, h: check_test_weight(
            b, h, moved, lambda: extraction_weights(root, base))),
    ):
        head_path = Path(root) / relpath
        if not head_path.is_file():
            problems.append(f'{relpath}: missing ratchet ledger')
            continue
        try:
            head_doc = json.loads(head_path.read_text(encoding='utf-8'))
        except (OSError, UnicodeDecodeError, json.JSONDecodeError) as error:
            problems.append(f'{relpath}: unreadable ratchet ledger: {error}')
            continue
        base_doc, read_error = git_show_json(root, base, relpath)
        if read_error is not None:
            problems.append(read_error)
            continue
        if relpath == TEST_WEIGHT_RATCHET:
            rebased, refused = check_denominator(base_doc, head_doc)
            problems.extend(refused)
            if rebased or refused:
                continue
        problems.extend(checker(base_doc, head_doc))
    return problems


def main():
    if len(sys.argv) != 2:
        raise SystemExit(__doc__)
    problems = check(ROOT, sys.argv[1])
    for problem in problems:
        print(problem)
    return 1 if problems else 0


if __name__ == '__main__':
    sys.exit(main())
