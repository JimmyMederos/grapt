import json
from pathlib import Path
import subprocess
import tempfile
import unittest

import ratchet_monotonic as mono


class RatchetMonotonicTests(unittest.TestCase):
    def test_include_ratchet_refuses_new_carrier_or_fragment_and_allows_shrink(self):
        base = {'carriers': {'crates/a/src/lib.rs': ['crates/a/src/p1.rs', 'crates/a/src/p2.rs']}}
        shrank = {'carriers': {'crates/a/src/lib.rs': ['crates/a/src/p1.rs']}}
        self.assertEqual(mono.check_include_ratchet(base, shrank), [])

        added_carrier = {'carriers': {
            'crates/a/src/lib.rs': ['crates/a/src/p1.rs'],
            'crates/b/src/lib.rs': ['crates/b/src/x.rs'],
        }}
        self.assertTrue(any('new carrier' in p for p in mono.check_include_ratchet(base, added_carrier)))

        added_frag = {'carriers': {
            'crates/a/src/lib.rs': ['crates/a/src/p1.rs', 'crates/a/src/p3.rs'],
        }}
        self.assertTrue(any('new fragment' in p for p in mono.check_include_ratchet(base, added_frag)))

    def test_legacy_ratchet_refuses_new_file_growth_or_lint_swap(self):
        base = {'files': {'crates/a/src/lib.rs': {'clippy::too_many_lines': 2}}}
        shrank = {'files': {'crates/a/src/lib.rs': {'clippy::too_many_lines': 1}}}
        self.assertEqual(mono.check_legacy_ratchet(base, shrank), [])

        swapped = {'files': {'crates/a/src/lib.rs': {
            'clippy::too_many_lines': 1,
            'clippy::too_many_arguments': 1,
        }}}
        self.assertTrue(any('new lint' in p for p in mono.check_legacy_ratchet(base, swapped)))

        grew = {'files': {'crates/a/src/lib.rs': {'clippy::too_many_lines': 3}}}
        self.assertTrue(any('grew from 2 to 3' in p for p in mono.check_legacy_ratchet(base, grew)))

        added_file = {'files': {
            'crates/a/src/lib.rs': {'clippy::too_many_lines': 2},
            'crates/b/src/lib.rs': {'clippy::too_many_lines': 1},
        }}
        self.assertTrue(any('new file' in p for p in mono.check_legacy_ratchet(base, added_file)))

    def test_structural_ledgers_refuse_new_owner_new_key_or_growth(self):
        path = mono.STRUCTURAL_RATCHETS[0]
        base = {'entries': {'crates/a/src/lib.rs': {'dead_code': 2}}}
        shrank = {'entries': {'crates/a/src/lib.rs': {'dead_code': 1}}}
        self.assertEqual(mono.check_entries_ratchet(path, base, shrank), [])
        self.assertEqual(mono.check_entries_ratchet(path, base, {'entries': {}}), [])
        grew = {'entries': {'crates/a/src/lib.rs': {'dead_code': 3}}}
        self.assertTrue(any('grew from 2 to 3' in p for p in mono.check_entries_ratchet(path, base, grew)))
        new_key = {'entries': {'crates/a/src/lib.rs': {'dead_code': 2, 'unused': 1}}}
        self.assertTrue(any('new key unused' in p for p in mono.check_entries_ratchet(path, base, new_key)))
        new_owner = {'entries': {'crates/a/src/lib.rs': {'dead_code': 2}, 'crates/b/src/lib.rs': {'x': 1}}}
        self.assertTrue(any('new owner' in p for p in mono.check_entries_ratchet(path, base, new_owner)))
        # A moved owner inherits its one source's entries but never grows them;
        # a source still listed on head, or already claimed, is not inherited.
        moved_from_a = lambda owner, sources: 'crates/a/src/lib.rs' if 'crates/a/src/lib.rs' in sources else None
        moved = {'entries': {'crates/b/src/lib.rs': {'dead_code': 2}}}
        self.assertEqual(mono.check_entries_ratchet(path, base, moved, moved_from_a), [])
        moved_grew = {'entries': {'crates/b/src/lib.rs': {'dead_code': 3}}}
        self.assertTrue(any('grew from 2 to 3' in p
                            for p in mono.check_entries_ratchet(path, base, moved_grew, moved_from_a)))
        self.assertTrue(any('new owner crates/b/src/lib.rs' in p
                            for p in mono.check_entries_ratchet(path, base, new_owner, moved_from_a)))
        twice = {'entries': {'crates/b/src/lib.rs': {'dead_code': 2}, 'crates/c/src/lib.rs': {'dead_code': 2}}}
        self.assertEqual([p for p in mono.check_entries_ratchet(path, base, twice, moved_from_a)],
                         [f'{path}: new owner crates/c/src/lib.rs added vs base'])
        self.assertEqual(len(mono.STRUCTURAL_RATCHETS), 11)
        for ledger in mono.STRUCTURAL_RATCHETS:
            self.assertTrue((mono.ROOT / ledger).is_file(), ledger)

    def test_test_weight_denominator_rebases_once_and_never_silently(self):
        weight = lambda entries, **fields: {**fields, 'entries': entries}
        base = weight({'w': {'k': 1000}})
        # The listed change re-bases: a raised or new entry is accepted once.
        rebased = weight({'w': {'k': 1100}, 'x': {'k': 1200}}, denominator='shipped')
        self.assertEqual(mono.check_denominator(base, rebased), (True, []))
        # The same denominator compares as before.
        self.assertEqual(mono.check_denominator(rebased, rebased), (False, []))
        # Dropping or swapping the denominator afterwards is refused.
        for head in (weight({'w': {'k': 1}}), weight({'w': {'k': 1}}, denominator='other')):
            rebased_again, problems = mono.check_denominator(rebased, head)
            self.assertFalse(rebased_again)
            self.assertTrue(any('denominator changed' in p for p in problems), problems)
        # A ledger new on head has nothing to compare with.
        self.assertEqual(mono.check_denominator(None, rebased), (False, []))
        # Every accepted head is the denominator the Rust law computes, and
        # the checked-in ledger records it.
        law = (mono.ROOT / mono.STRUCTURAL_DIR / 'test_weight.rs').read_text(encoding='utf-8')
        computed = law.split('pub(crate) const DENOMINATOR: &str = "', 1)[1].split('"', 1)[0]
        self.assertEqual({head for _, head in mono.DENOMINATOR_CHANGES}, {computed})
        ledger = json.loads((mono.ROOT / mono.TEST_WEIGHT_RATCHET).read_text(encoding='utf-8'))
        self.assertEqual(ledger.get('denominator'), computed)

    @staticmethod
    def weight_ledger(product=1300, workspace=1127, **extra):
        entries = {'(workspace)': {mono.RATIO_KEY: workspace},
                   'grapt-product': {mono.RATIO_KEY: product}}
        entries.update({name: {mono.RATIO_KEY: ratio} for name, ratio in extra.items()})
        return {'denominator': 'shipped', 'entries': entries}

    def test_only_a_weighed_extraction_may_raise_grapt_product(self):
        base_weights = {'grapt-product': (125000, 165000), 'grapt-tools': (3000, 1800)}
        moved = {'grapt-product': (120000, 165000), 'grapt-tools': (8000, 1800)}
        weigh = lambda head: lambda: ((base_weights, head), None)
        base = self.weight_ledger()
        # Not raised: shrink-only as ever, and nothing is weighed.
        unweighed = lambda: self.fail('a landing that does not raise grapt-product weighs nothing')
        self.assertEqual(mono.check_test_weight(base, self.weight_ledger(1290), weigh=unweighed), [])
        problems = mono.check_test_weight(base, self.weight_ledger(workspace=1128), weigh=unweighed)
        self.assertTrue(any('grew from 1127 to 1128' in p for p in problems), problems)
        # Raised by a real extraction: production leaves, tests do not grow,
        # a target gains >= 90%, the ledger records the exact ratio, and nothing else rises.
        # ceil(165000 * 1000 / 120000) == 1375.
        raised = self.weight_ledger(1375)
        self.assertEqual(mono.check_test_weight(base, raised, weigh=weigh(moved)), [])
        for target in ('grapt-connections', 'grapt-engine', 'grapt-extensions',
                       'grapt-sandbox', 'grapt-session', 'grapt-tools'):
            with self.subTest(target=target):
                head_weights = {'grapt-product': (120000, 165000), 'grapt-tools': (3000, 1800)}
                head_weights[target] = (head_weights.get(target, (0, 0))[0] + 5000, 0)
                self.assertEqual(mono.check_test_weight(base, raised, weigh=weigh(head_weights)), [])
        # Exact ratio is required: +1 or +10 slack piggybacking is refused.
        for padded in (1376, 1385, 1374):
            with self.subTest(padded=padded):
                problems = mono.check_test_weight(base, self.weight_ledger(padded), weigh=weigh(moved))
                self.assertTrue(any('must match the exact weighed ratio 1375' in p for p in problems), problems)
        # Deleting 500 lines is not extracting them: 450 (90%) landing in a
        # target is a move, 449 (or old 80% = 400) is not.
        # ceil(165000 * 1000 / 124500) == 1326.
        raised_500 = self.weight_ledger(1326)
        landed = lambda lines: weigh({'grapt-product': (124500, 165000), 'grapt-tools': (lines, 1800)})
        for lines in (3500, 3450):
            self.assertEqual(mono.check_test_weight(base, raised_500, weigh=landed(lines)), [])
        for lines, gained in ((3449, 449), (3400, 400)):
            problems = mono.check_test_weight(base, raised_500, weigh=landed(lines))
            self.assertEqual(len(problems), 1, problems)
            self.assertIn(f'shed 500 production lines but the extraction targets gained only {gained}', problems[0])
            self.assertIn('at least 90%', problems[0])
        # Hard ceiling: grapt-product may rise up to 1650, never 1651.
        at_cap = {'grapt-product': (100000, 165000), 'grapt-tools': (28000, 1800)}
        self.assertEqual(mono.check_test_weight(base, self.weight_ledger(1650), weigh=weigh(at_cap)), [])
        over_cap = {'grapt-product': (99940, 165000), 'grapt-tools': (28060, 1800)}
        problems = mono.check_test_weight(base, self.weight_ledger(1651), weigh=unweighed)
        self.assertTrue(any('exceeds the extraction ceiling of 1650' in p for p in problems), problems)
        self.assertTrue(any('exceeds the extraction ceiling of 1650' in p
                            for p in mono.check_extraction(base_weights, over_cap, 1651)))
        # Explicit allowlist only: unapproved/unshipped crates never count as extraction targets.
        self.assertEqual(
            set(mono.EXTRACTION_TARGETS),
            {'grapt-connections', 'grapt-engine', 'grapt-extensions',
             'grapt-sandbox', 'grapt-session', 'grapt-tools'},
        )
        for forbidden in ('grapt-shell', 'grapt-coding', 'grapt-store', '*'):
            self.assertNotIn(forbidden, mono.EXTRACTION_TARGETS)
            moved_unapproved = {'grapt-product': (120000, 165000), 'grapt-tools': (3000, 1800), forbidden: (5000, 0)}
            self.assertNotEqual(mono.check_test_weight(base, raised, weigh=weigh(moved_unapproved)), [])
        for target in mono.EXTRACTION_TARGETS:
            self.assertTrue((mono.ROOT / 'crates' / target).is_dir(), target)
        refused = {
            'product tests grew': (self.weight_ledger(1376), {**moved, 'grapt-product': (120000, 165001)}),
            'product production held': (raised, {**moved, 'grapt-product': (125000, 165000)}),
            'no target gained': (raised, {'grapt-product': (120000, 165000), 'grapt-tools': (3000, 1)}),
            'deleted, not moved': (raised_500, {'grapt-product': (124500, 165000), 'grapt-tools': (3001, 1800)}),
            'workspace rose': (self.weight_ledger(1375, workspace=1128), moved),
            'another crate is new': (self.weight_ledger(1375, **{'grapt-store': 1200}), moved),
        }
        for case, (head, weights) in refused.items():
            with self.subTest(case):
                self.assertNotEqual(mono.check_test_weight(base, head, weigh=weigh(weights)), [])
        # A target must stay below the ceiling, even one listed on base.
        listed = self.weight_ledger(**{'grapt-tools': 1001})
        problems = mono.check_test_weight(
            listed, self.weight_ledger(1380, **{'grapt-tools': 1001}), weigh=weigh(moved))
        self.assertTrue(any('extraction targets must stay' in p for p in problems), problems)
        # Weights that could not be had, or no way to weigh, refuse.
        problem = mono.check_test_weight(base, raised, weigh=lambda: (None, 'weighing failed'))
        self.assertEqual(problem, ['weighing failed'])
        self.assertTrue(mono.check_test_weight(base, raised))
        # A raise is weighed only once the ledger itself holds.
        store = self.weight_ledger(**{'grapt-store': 1100})
        problems = mono.check_test_weight(
            store, self.weight_ledger(1380, **{'grapt-store': 1101}), weigh=unweighed)
        self.assertTrue(any('grapt-store' in p and 'grew from 1100 to 1101' in p for p in problems))

    def test_end_to_end_raise_without_a_weighable_tree_refuses(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            subprocess.run(['git', 'init', '-q'], cwd=root, check=True)
            subprocess.run(['git', 'config', 'user.name', 'Test'], cwd=root, check=True)
            subprocess.run(['git', 'config', 'user.email', 'test@example.invalid'], cwd=root, check=True)
            for rel, doc in ((mono.INCLUDE_RATCHET, {'carriers': {}}), (mono.LEGACY_RATCHET, {'files': {}}),
                             *((path, {'entries': {}}) for path in mono.STRUCTURAL_RATCHETS)):
                (root / rel).parent.mkdir(parents=True, exist_ok=True)
                (root / rel).write_text(json.dumps(doc) + '\n', encoding='utf-8')
            ledger = root / mono.TEST_WEIGHT_RATCHET
            ledger.write_text(json.dumps(self.weight_ledger()) + '\n', encoding='utf-8')
            subprocess.run(['git', 'add', '.'], cwd=root, check=True)
            subprocess.run(['git', 'commit', '-q', '-m', 'base'], cwd=root, check=True)
            base = subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=root, text=True).strip()
            self.assertEqual(mono.check(root, base), [])
            ledger.write_text(json.dumps(self.weight_ledger(1380)) + '\n', encoding='utf-8')
            problems = mono.check(root, base)
            self.assertEqual(len(problems), 1, problems)
            self.assertIn(f'{mono.TEST_WEIGHT_RATCHET}: ', problems[0])

    def test_law_weights_read_the_laws_own_lines_and_refuse_without_them(self):
        from unittest import mock
        printed = '\n'.join(['running 1 test', 'law root: /base', 'production #[allow]: 9 recorded across 2 owners',
                              'grapt-product: 165000 test / 125000 production lines',
                              '(workspace): 449298 test / 398895 production lines', 'test ok'])
        done = lambda stdout, code=0: subprocess.CompletedProcess([], code, stdout, 'build failed')
        with mock.patch.object(mono.subprocess, 'run', return_value=done(printed, 101)) as run:
            weights, problem = mono.law_weights(Path('/head'), Path('/base'))
        self.assertIsNone(problem)
        self.assertEqual(weights['grapt-product'], (125000, 165000))
        self.assertEqual(run.call_args.kwargs['env'][mono.LAW_ROOT], '/base')
        # Head is weighed by its own root, never an inherited override, and
        # weights of any root but the one asked for refuse.
        with mock.patch.dict(mono.os.environ, {mono.LAW_ROOT: '/forged'}), \
                mock.patch.object(mono.subprocess, 'run', return_value=done(printed)) as run:
            weights, problem = mono.law_weights(Path('/head'))
        self.assertNotIn(mono.LAW_ROOT, run.call_args.kwargs['env'])
        self.assertIsNone(weights)
        self.assertIn("asked to weigh /head, the law weighed ['/base']", problem)
        for stated in (printed.replace('law root: /base\n', ''), printed + '\nlaw root: /base'):
            with self.subTest(stated), mock.patch.object(mono.subprocess, 'run', return_value=done(stated)):
                self.assertIsNone(mono.law_weights(Path('/head'), Path('/base'))[0])
        for result in (done('running 0 tests', 101), OSError('no cargo')):
            with self.subTest(str(result)), mock.patch.object(mono.subprocess, 'run', side_effect=[result]):
                weights, problem = mono.law_weights(Path('/head'), Path('/base'))
                self.assertIsNone(weights)
                self.assertIn(mono.TEST_WEIGHT_RATCHET, problem)
        # The names, the root override and the printed line are the law's own.
        law = (mono.ROOT / 'crates/grapt-types/tests/structural_laws.rs').read_text(encoding='utf-8')
        self.assertIn(f'std::env::var_os("{mono.LAW_ROOT}")', law)
        self.assertIn(f'println!("{mono.LAW_ROOT_LINE}{{}}", root.display());', law)
        self.assertIn('if set.is_some() && root.starts_with(&own) {', law)
        for source in mono.LAW_SOURCES:
            self.assertTrue(list(mono.ROOT.glob(source.removeprefix(f':(glob)'))), source)
        self.assertIn(f'fn {mono.LAW_TEST[-3]}()', law)
        self.assertIn('"{owner}: {} test / {} production lines"', law)
        self.assertTrue((mono.ROOT / 'crates' / mono.EXTRACTION_SOURCE).is_dir())

    @staticmethod
    def git_repo(root, files):
        subprocess.run(['git', 'init', '-q'], cwd=root, check=True)
        subprocess.run(['git', 'config', 'user.name', 'Test'], cwd=root, check=True)
        subprocess.run(['git', 'config', 'user.email', 'test@example.invalid'], cwd=root, check=True)
        for rel, text in files.items():
            (root / rel).parent.mkdir(parents=True, exist_ok=True)
            (root / rel).write_text(text, encoding='utf-8')
        subprocess.run(['git', 'add', '.'], cwd=root, check=True)
        subprocess.run(['git', 'commit', '-q', '-m', 'base'], cwd=root, check=True)
        return subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=root, text=True).strip()

    def test_a_raise_is_weighed_only_by_base_law(self):
        law = 'crates/grapt-types/tests/structural_laws/test_weight.rs'
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            base = self.git_repo(root, {law: 'fn weigh() {}\n', mono.TEST_WEIGHT_RATCHET: '{}\n'})
            (root / mono.TEST_WEIGHT_RATCHET).write_text('{"raised": true}\n', encoding='utf-8')
            self.assertIsNone(mono.law_changed(root, base))
            (root / law).write_text('fn weigh() { /* lighter */ }\n', encoding='utf-8')
            self.assertIn(law, mono.law_changed(root, base))
            self.assertEqual(mono.extraction_weights(root, base), (None, mono.law_changed(root, base)))
            self.assertIn('could not compare', mono.law_changed(root, 'f' * 40))

    def test_a_repository_cargo_config_may_not_set_the_law_root(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.git_repo(root, {'.cargo/config.toml': '[env]\nRUST_LOG = "info"\n',
                                 'crates/x/.cargo/config': '[build]\njobs = 2\n'})
            self.assertEqual(mono.check_cargo_config(root), [])
            forged = ('[env]\nGRAPT_LAW_ROOT = { value = "fake", force = true, relative = true }\n',
                      '[env]\n"GRAPT_LAW_\\u0052OOT" = "/tmp/fake"\n', 'env.grapt_law_root = "/tmp/fake"\n')
            for text in forged:
                for rel in ('.cargo/config.toml', 'crates/x/.cargo/config'):
                    with self.subTest(text=text, rel=rel):
                        (root / rel).write_text(text, encoding='utf-8')
                        subprocess.run(['git', 'add', rel], cwd=root, check=True)
                        problems = mono.check_cargo_config(root)
                        self.assertEqual(len(problems), 1, problems)
                        self.assertIn(f'{rel}: a repository cargo config may not set', problems[0])
                        subprocess.run(['git', 'checkout', 'HEAD', '--', rel], cwd=root, check=True)
            (root / '.cargo/config.toml').write_text('[env\n', encoding='utf-8')
            self.assertIn('unreadable cargo config', mono.check_cargo_config(root)[0])

    def test_end_to_end_denominator_change_skips_only_the_test_weight_ledger(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            subprocess.run(['git', 'init', '-q'], cwd=root, check=True)
            subprocess.run(['git', 'config', 'user.name', 'Test'], cwd=root, check=True)
            subprocess.run(['git', 'config', 'user.email', 'test@example.invalid'], cwd=root, check=True)
            for rel, doc in (
                (mono.INCLUDE_RATCHET, {'carriers': {}}),
                (mono.LEGACY_RATCHET, {'files': {}}),
                *((path, {'entries': {'a': {'k': 1000}}}) for path in mono.STRUCTURAL_RATCHETS),
            ):
                p = root / rel
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text(json.dumps(doc) + '\n', encoding='utf-8')
            subprocess.run(['git', 'add', '.'], cwd=root, check=True)
            subprocess.run(['git', 'commit', '-q', '-m', 'base'], cwd=root, check=True)
            base = subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=root, text=True).strip()
            raised = {'denominator': 'shipped', 'entries': {'a': {'k': 1100}}}
            for path in mono.STRUCTURAL_RATCHETS:
                (root / path).write_text(json.dumps(raised) + '\n', encoding='utf-8')
            problems = mono.check(root, base)
            self.assertFalse(any(mono.TEST_WEIGHT_RATCHET in p for p in problems), problems)
            others = [path for path in mono.STRUCTURAL_RATCHETS if path != mono.TEST_WEIGHT_RATCHET]
            for path in others:
                self.assertTrue(any(f'{path}: a k grew from 1000 to 1100' in p for p in problems), path)

    def test_end_to_end_git_check_catches_candidate_ledger_inflation(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            subprocess.run(['git', 'init', '-q'], cwd=root, check=True)
            subprocess.run(['git', 'config', 'user.name', 'Test'], cwd=root, check=True)
            subprocess.run(['git', 'config', 'user.email', 'test@example.invalid'], cwd=root, check=True)
            for rel, doc in (
                (mono.INCLUDE_RATCHET, {'carriers': {'crates/a/src/lib.rs': ['crates/a/src/p.rs']}}),
                (mono.LEGACY_RATCHET, {'files': {'crates/a/src/lib.rs': {'clippy::too_many_lines': 1}}}),
                *((path, {'entries': {'crates/a/src/lib.rs': {'dead_code': 1}}})
                  for path in mono.STRUCTURAL_RATCHETS),
            ):
                p = root / rel
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text(json.dumps(doc) + '\n', encoding='utf-8')
            subprocess.run(['git', 'add', '.'], cwd=root, check=True)
            subprocess.run(['git', 'commit', '-q', '-m', 'base'], cwd=root, check=True)
            base = subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=root, text=True).strip()

            self.assertEqual(mono.check(root, base), [])
            # Inflate candidate legacy ratchet
            (root / mono.LEGACY_RATCHET).write_text(
                json.dumps({'files': {'crates/a/src/lib.rs': {'clippy::too_many_arguments': 1}}}) + '\n',
                encoding='utf-8',
            )
            problems = mono.check(root, base)
            self.assertTrue(any('new lint clippy::too_many_arguments' in p for p in problems))
            # Inflate a structural ledger in the candidate
            (root / mono.STRUCTURAL_RATCHETS[0]).write_text(
                json.dumps({'entries': {'crates/a/src/lib.rs': {'dead_code': 2}}}) + '\n',
                encoding='utf-8',
            )
            problems = mono.check(root, base)
            self.assertTrue(any('dead_code grew from 1 to 2' in p for p in problems))
            # A new ledger on head is checked, and an invalid one is refused.
            extra = root / mono.STRUCTURAL_DIR / 'extra-ratchet.json'
            extra.write_text('{not json', encoding='utf-8')
            problems = mono.check(root, base)
            self.assertTrue(any('extra-ratchet.json: unreadable' in p for p in problems))

            # Unknown/invalid base commit must fail closed (never silently pass).
            bad_base = mono.check(root, '0000000000000000000000000000000000000000')
            self.assertTrue(any('unknown or invalid base commit' in p for p in bad_base))

    def test_moved_owner_inherits_debt_only_for_byte_identical_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git = lambda *args: subprocess.run(['git', *args], cwd=root, check=True)
            git('init', '-q')
            git('config', 'user.name', 'Test')
            git('config', 'user.email', 'test@example.invalid')
            item = '#[allow(dead_code)]\nfn kept() {}\nfn used() {}\n'
            source, cr_source = 'crates/a/src/lib.rs', 'crates/a/src/m\r.rs'

            def write(rel, text):
                (root / rel).parent.mkdir(parents=True, exist_ok=True)
                (root / rel).write_bytes(text.encode('utf-8'))

            def ledgers(owners):
                for rel, doc in (
                    (mono.INCLUDE_RATCHET, {'carriers': {}}),
                    (mono.LEGACY_RATCHET, {'files': {}}),
                    *((path, {'entries': {owner: {'dead_code': 1} for owner in owners}})
                      for path in mono.STRUCTURAL_RATCHETS),
                ):
                    write(rel, json.dumps(doc) + '\n')

            def new_owners(owners):
                ledgers(owners)
                return sorted({p.split('new owner ')[1].split(' added')[0]
                               for p in mono.check(root, base) if 'new owner' in p})

            write(source, item)
            write(cr_source, item + '// cr\n')
            ledgers([source, cr_source])
            git('add', '.')
            git('commit', '-q', '-m', 'base')
            base = subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=root, text=True).strip()

            # Byte-identical moves carry their debt, under any path spelling.
            (root / 'crates/b/src').mkdir(parents=True)
            (root / source).rename(root / 'crates/b/src/lib.rs')
            (root / cr_source).rename(root / 'crates/b/src/m\r.rs')
            self.assertEqual(new_owners(['crates/b/src/lib.rs', 'crates/b/src/m\r.rs']), [])
            # A CR-named move never credits a LF-named twin, and one source is
            # inherited once, even by a second byte-identical copy.
            write('crates/b/src/m\n.rs', item + '// lf\n')
            write('crates/c/src/lib.rs', item)
            self.assertEqual(
                new_owners(['crates/b/src/lib.rs', 'crates/b/src/m\r.rs',
                            'crates/b/src/m\n.rs', 'crates/c/src/lib.rs']),
                ['crates/b/src/m\n.rs', 'crates/c/src/lib.rs'])
            (root / 'crates/b/src/m\n.rs').unlink()
            (root / 'crates/c/src/lib.rs').unlink()
            # Widening item scope to module scope on a near-identical move is new debt.
            write('crates/b/src/lib.rs', '#![allow(dead_code)]\nfn kept() {}\nfn used() {}\n')
            self.assertEqual(new_owners(['crates/b/src/lib.rs', 'crates/b/src/m\r.rs']),
                             ['crates/b/src/lib.rs'])
            # A copy whose source survives on head, or a symlink, inherits nothing.
            write('crates/b/src/lib.rs', item)
            write(source, item)
            self.assertEqual(new_owners(['crates/b/src/lib.rs', 'crates/b/src/m\r.rs']),
                             ['crates/b/src/lib.rs'])
            (root / source).unlink()
            (root / 'crates/b/src/lib.rs').unlink()
            write('crates/b/src/target.rs', item)
            (root / 'crates/b/src/lib.rs').symlink_to('target.rs')
            self.assertEqual(new_owners(['crates/b/src/lib.rs', 'crates/b/src/m\r.rs']),
                             ['crates/b/src/lib.rs'])

    def test_moved_owner_compares_git_blobs_under_autocrlf_checkout(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git = lambda *args: subprocess.run(['git', *args], cwd=root, check=True)
            git('init', '-q')
            git('config', 'user.name', 'Test')
            git('config', 'user.email', 'test@example.invalid')
            git('config', 'core.autocrlf', 'true')
            source, owner = 'crates/a/src/lib.rs', 'crates/b/src/lib.rs'

            def write(rel, text):
                (root / rel).parent.mkdir(parents=True, exist_ok=True)
                (root / rel).write_bytes(text.encode('utf-8'))

            def ledgers(owners):
                for rel, doc in (
                    (mono.INCLUDE_RATCHET, {'carriers': {}}),
                    (mono.LEGACY_RATCHET, {'files': {}}),
                    *((path, {'entries': {o: {'dead_code': 1} for o in owners}})
                      for path in mono.STRUCTURAL_RATCHETS),
                ):
                    write(rel, json.dumps(doc) + '\n')

            def new_owners(owners):
                ledgers(owners)
                return sorted({p.split('new owner ')[1].split(' added')[0]
                               for p in mono.check(root, base) if 'new owner' in p})

            write(source, '#[allow(dead_code)]\nfn kept() {}\n')
            ledgers([source])
            git('add', '.')
            git('commit', '-q', '-m', 'base')
            base = subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=root, text=True).strip()
            # The committed blob is LF; a clean autocrlf checkout holds CRLF bytes.
            self.assertNotIn(b'\r', subprocess.check_output(
                ['git', 'cat-file', 'blob', f'{base}:{source}'], cwd=root))
            (root / source).unlink()
            write(owner, '#[allow(dead_code)]\r\nfn kept() {}\r\n')
            self.assertEqual(new_owners([owner]), [])
            # Widening item scope to module scope is still new debt under CRLF.
            write(owner, '#![allow(dead_code)]\r\nfn kept() {}\r\n')
            self.assertEqual(new_owners([owner]), [owner])

    def test_moved_owner_pairs_one_source_with_one_owner_across_ledgers(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git = lambda *args: subprocess.run(['git', *args], cwd=root, check=True)
            git('init', '-q')
            git('config', 'user.name', 'Test')
            git('config', 'user.email', 'test@example.invalid')
            item = '#[allow(dead_code)]\nfn kept() {}\n'
            source, dest_a, dest_b = 'crates/a/src/lib.rs', 'crates/b/src/lib.rs', 'crates/c/src/lib.rs'
            reachability = f'{mono.STRUCTURAL_DIR}/reachability-ratchet.json'
            test_double = f'{mono.STRUCTURAL_DIR}/test-double-ratchet.json'

            def write(rel, text):
                (root / rel).parent.mkdir(parents=True, exist_ok=True)
                (root / rel).write_bytes(text.encode('utf-8'))

            def ledgers(owners_by_ledger):
                for rel, doc in (
                    (mono.INCLUDE_RATCHET, {'carriers': {}}),
                    (mono.LEGACY_RATCHET, {'files': {}}),
                    *((path, {'entries': {o: {'debt': 1} for o in owners_by_ledger.get(path, [])}})
                      for path in mono.STRUCTURAL_RATCHETS),
                ):
                    write(rel, json.dumps(doc) + '\n')

            def new_owners(owners_by_ledger):
                ledgers(owners_by_ledger)
                return sorted(p for p in mono.check(root, base) if 'new owner' in p)

            write(source, item)
            ledgers({reachability: [source], test_double: [source]})
            git('add', '.')
            git('commit', '-q', '-m', 'base')
            base = subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=root, text=True).strip()
            (root / source).unlink()
            write(dest_a, item)
            write(dest_b, item)
            # One source split across two destinations in different ledgers is refused.
            self.assertEqual(new_owners({reachability: [dest_a], test_double: [dest_b]}),
                             [f'{test_double}: new owner {dest_b} added vs base'])
            # One source moved to a single destination listed in both ledgers passes.
            (root / dest_b).unlink()
            self.assertEqual(new_owners({reachability: [dest_a], test_double: [dest_a]}), [])

    def test_git_show_json_fails_closed_on_git_errors(self):
        from unittest.mock import patch

        class Failed:
            returncode = 128
            stdout = ''
            stderr = 'fatal: unable to read tree'

        with patch.object(mono.subprocess, 'run', return_value=Failed()):
            doc, err = mono.git_show_json(Path('.'), 'HEAD', mono.INCLUDE_RATCHET)
        self.assertIsNone(doc)
        self.assertIsNotNone(err)
        self.assertIn('failed to inspect base commit', err)


if __name__ == '__main__':
    unittest.main()
