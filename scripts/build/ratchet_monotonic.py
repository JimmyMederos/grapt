#!/usr/bin/env python3
"""Enforce monotonic shrinking of the structural ratchet ledgers against a base commit.

Local Rust tests read only the working tree (zero git-history dependency).
CI and the gate script invoke this checker with the trusted base commit so a
pull request cannot add new debt and edit the ledger in the same change.

usage: ratchet_monotonic.py <base-commit>
"""
from collections import Counter
import json
import os
from pathlib import Path
import subprocess
import sys

import module_cycles

ROOT = Path(__file__).resolve().parents[2]
INCLUDE_RATCHET = 'crates/grapt-types/tests/include-ratchet.json'
LEGACY_RATCHET = 'crates/grapt-types/tests/legacy-expect-ratchet.json'
CYCLES_RATCHET = 'scripts/build/module-cycles.json'
# `{"entries": {owner: {key: count}}}` ledgers of the structural_laws test.
STRUCTURAL_DIR = 'crates/grapt-types/tests/structural_laws'
STRUCTURAL_RATCHETS = tuple(
    f'{STRUCTURAL_DIR}/{name}-ratchet.json'
    for name in ('allow', 'super', 'reachability', 'test-weight', 'test-double',
                 'string-error', 'god-file', 'god-struct', 'mega-enum', 'micro-file'))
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


def live_workspace_configs(root):
    """Return (configs_set, error) of live target+feature configs from `cargo metadata`."""
    probe = subprocess.run(
        ['cargo', 'metadata', '--no-deps', '--format-version', '1'],
        cwd=root, capture_output=True, text=True, timeout=60,
    )
    if probe.returncode != 0:
        detail = probe.stderr.strip() or f'exit {probe.returncode}'
        return None, f'failed to read workspace configs from cargo metadata: {detail}'
    try:
        metadata = json.loads(probe.stdout)
    except json.JSONDecodeError as error:
        return None, f'invalid cargo metadata JSON: {error}'
    configs = set()
    for package in metadata.get('packages', []):
        name = package['name']
        kinds = {kind for target in package.get('targets', []) for kind in target.get('kind', [])}
        base_names = []
        if 'lib' in kinds:
            base_names.append(name)
        bins = sorted({target['name'] for target in package.get('targets', []) if 'bin' in target.get('kind', [])})
        for binary in bins:
            base_names.append(f'{name}:{binary}')
        for base_name in base_names:
            for label, _ in module_cycles.feature_configs(package):
                configs.add(base_name if label is None else f'{base_name}[{label}]')
    return configs, None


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


def check_cycles_ratchet(base_doc, head_doc, live_configs=None):
    if base_doc is None:
        return []
    problems = []
    # Lock deep/collapse prefixes: removing or altering a deep prefix can collapse
    # sub-modules and disguise cyclic edges as apparent shrinkage.
    base_deep = sorted(base_doc.get('deep', []))
    head_deep = sorted(head_doc.get('deep', []))
    if head_deep != base_deep:
        problems.append(
            f'{CYCLES_RATCHET}: deep prefixes changed from {base_deep} to {head_deep}; '
            'deep prefixes are policy-locked'
        )
    # Lock checked configuration set against actual live workspace target+feature
    # configs (never trusting the candidate ledger's own config list): dropping
    # any still-live config hides its cyclic edges, while removing a deleted
    # Cargo feature's or deleted target's config is allowed.
    base_configs = base_doc.get('configs')
    head_configs = head_doc.get('configs')
    if isinstance(base_configs, list):
        if not isinstance(head_configs, list):
            problems.append(f'{CYCLES_RATCHET}: configs list was removed vs base')
        else:
            head_config_set = set(head_configs)
            for cfg in sorted(set(base_configs) - head_config_set):
                if live_configs is None or cfg in live_configs:
                    problems.append(
                        f'{CYCLES_RATCHET}: checked config {cfg} was dropped while still live'
                    )
    if not isinstance(base_doc.get('edges'), dict):
        return problems
    base_config_set = set(base_configs) if isinstance(base_configs, list) else None
    base_cycles = base_doc.get('cycles', {})
    head_cycles = head_doc.get('cycles', {})
    base_edges = base_doc['edges']
    head_edges = head_doc.get('edges', {})
    for target, groups in sorted(head_cycles.items()):
        lookup = module_cycles.baseline_key_for(target, base_config_set, live_configs)
        prior = base_cycles.get(lookup, [])
        for group in groups:
            if not any(set(group) <= set(old) for old in prior):
                problems.append(f'{CYCLES_RATCHET}: {target} new or larger cycle {group} vs base')
    for target, edges in sorted(head_edges.items()):
        lookup = module_cycles.baseline_key_for(target, base_config_set, live_configs)
        prior_edges = {tuple(edge) for edge in base_edges.get(lookup, [])}
        for edge in edges:
            pair = tuple(edge)
            if pair not in prior_edges:
                problems.append(
                    f'{CYCLES_RATCHET}: {target} new cyclic edge {pair[0]} -> {pair[1]} vs base')
    return problems


def check(root, base, live_configs=None):
    base_error = verify_base_commit(root, base)
    if base_error is not None:
        return [base_error]
    if live_configs is None:
        live_configs, meta_error = live_workspace_configs(root)
        if meta_error is not None:
            return [meta_error]
    structural, listing_error = structural_ratchets(root, base)
    if listing_error is not None:
        return [listing_error]
    moved = byte_identical_move(root, base)
    problems = []
    for relpath, checker in (
        (INCLUDE_RATCHET, check_include_ratchet),
        (LEGACY_RATCHET, check_legacy_ratchet),
        (CYCLES_RATCHET, lambda b, h: check_cycles_ratchet(b, h, live_configs=live_configs)),
        *((path, lambda b, h, path=path: check_entries_ratchet(path, b, h, moved))
          for path in structural),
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
