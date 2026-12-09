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
        # A renamed owner inherits its source's entries but never grows them,
        # and a source still listed on head cannot be inherited twice.
        renames = {'crates/b/src/lib.rs': 'crates/a/src/lib.rs'}
        moved = {'entries': {'crates/b/src/lib.rs': {'dead_code': 2}}}
        self.assertEqual(mono.check_entries_ratchet(path, base, moved, renames), [])
        moved_grew = {'entries': {'crates/b/src/lib.rs': {'dead_code': 3}}}
        self.assertTrue(any('grew from 2 to 3' in p
                            for p in mono.check_entries_ratchet(path, base, moved_grew, renames)))
        moved_new_key = {'entries': {'crates/b/src/lib.rs': {'dead_code': 2, 'unused': 1}}}
        self.assertTrue(any('new key unused' in p
                            for p in mono.check_entries_ratchet(path, base, moved_new_key, renames)))
        duplicated = {'entries': {'crates/a/src/lib.rs': {'dead_code': 2},
                                  'crates/b/src/lib.rs': {'dead_code': 2}}}
        self.assertTrue(any('new owner crates/b/src/lib.rs' in p
                            for p in mono.check_entries_ratchet(path, base, duplicated, renames)))
        self.assertTrue(any('new owner' in p for p in mono.check_entries_ratchet(path, base, moved)))
        self.assertEqual(len(mono.STRUCTURAL_RATCHETS), 5)
        for ledger in mono.STRUCTURAL_RATCHETS:
            self.assertTrue((mono.ROOT / ledger).is_file(), ledger)

    def test_cycles_ratchet_refuses_new_cycle_or_new_edge_within_existing_scc(self):
        base = {
            'cycles': {'t': [['c::a', 'c::b', 'c::d']]},
            'edges': {'t': [['c::a', 'c::b'], ['c::b', 'c::d'], ['c::d', 'c::a']]},
        }
        shrank = {
            'cycles': {'t': [['c::a', 'c::b']]},
            'edges': {'t': [['c::a', 'c::b']]},
        }
        self.assertEqual(mono.check_cycles_ratchet(base, shrank), [])

        new_edge_in_scc = {
            'cycles': {'t': [['c::a', 'c::b', 'c::d']]},
            'edges': {'t': [['c::a', 'c::b'], ['c::b', 'c::d'], ['c::d', 'c::a'], ['c::a', 'c::d']]},
        }
        problems = mono.check_cycles_ratchet(base, new_edge_in_scc)
        self.assertTrue(any('new cyclic edge c::a -> c::d' in p for p in problems))

        new_target = {
            'cycles': {'t': [['c::a', 'c::b', 'c::d']], 'u': [['u::x', 'u::y']]},
            'edges': {'t': base['edges']['t'], 'u': [['u::x', 'u::y'], ['u::y', 'u::x']]},
        }
        self.assertTrue(any('new or larger cycle' in p for p in mono.check_cycles_ratchet(base, new_target)))

    def test_end_to_end_git_check_catches_candidate_ledger_inflation(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            subprocess.run(['git', 'init', '-q'], cwd=root, check=True)
            subprocess.run(['git', 'config', 'user.name', 'Test'], cwd=root, check=True)
            subprocess.run(['git', 'config', 'user.email', 'test@example.invalid'], cwd=root, check=True)
            for rel, doc in (
                (mono.INCLUDE_RATCHET, {'carriers': {'crates/a/src/lib.rs': ['crates/a/src/p.rs']}}),
                (mono.LEGACY_RATCHET, {'files': {'crates/a/src/lib.rs': {'clippy::too_many_lines': 1}}}),
                (mono.CYCLES_RATCHET, {'cycles': {}, 'edges': {}}),
                *((path, {'entries': {'crates/a/src/lib.rs': {'dead_code': 1}}})
                  for path in mono.STRUCTURAL_RATCHETS),
            ):
                p = root / rel
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text(json.dumps(doc) + '\n', encoding='utf-8')
            subprocess.run(['git', 'add', '.'], cwd=root, check=True)
            subprocess.run(['git', 'commit', '-q', '-m', 'base'], cwd=root, check=True)
            base = subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=root, text=True).strip()

            self.assertEqual(mono.check(root, base, live_configs=set()), [])
            # Inflate candidate legacy ratchet
            (root / mono.LEGACY_RATCHET).write_text(
                json.dumps({'files': {'crates/a/src/lib.rs': {'clippy::too_many_arguments': 1}}}) + '\n',
                encoding='utf-8',
            )
            problems = mono.check(root, base, live_configs=set())
            self.assertTrue(any('new lint clippy::too_many_arguments' in p for p in problems))
            # Inflate a structural ledger in the candidate
            (root / mono.STRUCTURAL_RATCHETS[0]).write_text(
                json.dumps({'entries': {'crates/a/src/lib.rs': {'dead_code': 2}}}) + '\n',
                encoding='utf-8',
            )
            problems = mono.check(root, base, live_configs=set())
            self.assertTrue(any('dead_code grew from 1 to 2' in p for p in problems))
            # A source file moved with its debt is not new debt; a copy is.
            source = root / 'crates/a/src/lib.rs'
            source.parent.mkdir(parents=True, exist_ok=True)
            source.write_text('fn kept() {}\n' * 20, encoding='utf-8')
            for path in mono.STRUCTURAL_RATCHETS:
                (root / path).write_text(
                    json.dumps({'entries': {'crates/a/src/lib.rs': {'dead_code': 1}}}) + '\n',
                    encoding='utf-8')
            subprocess.run(['git', 'add', '.'], cwd=root, check=True)
            subprocess.run(['git', 'commit', '-q', '-m', 'source'], cwd=root, check=True)
            moved_base = subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=root, text=True).strip()
            (root / 'crates/b/src').mkdir(parents=True)
            subprocess.run(['git', 'mv', 'crates/a/src/lib.rs', 'crates/b/src/lib.rs'], cwd=root, check=True)
            for path in mono.STRUCTURAL_RATCHETS:
                (root / path).write_text(
                    json.dumps({'entries': {'crates/b/src/lib.rs': {'dead_code': 1}}}) + '\n',
                    encoding='utf-8')
            self.assertEqual(mono.check(root, moved_base, live_configs=set()), [])
            subprocess.run(['git', 'mv', 'crates/b/src/lib.rs', 'crates/a/src/lib.rs'], cwd=root, check=True)
            (root / 'crates/b/src/lib.rs').write_text(source.read_text(encoding='utf-8'), encoding='utf-8')
            subprocess.run(['git', 'add', '.'], cwd=root, check=True)
            problems = mono.check(root, moved_base, live_configs=set())
            self.assertTrue(any('new owner crates/b/src/lib.rs' in p for p in problems))
            subprocess.run(['git', 'reset', '-q', '--hard', base], cwd=root, check=True)

            # A new ledger on head is checked, and an invalid one is refused.
            extra = root / mono.STRUCTURAL_DIR / 'extra-ratchet.json'
            extra.write_text('{not json', encoding='utf-8')
            problems = mono.check(root, base, live_configs=set())
            self.assertTrue(any('extra-ratchet.json: unreadable' in p for p in problems))

            # Unknown/invalid base commit must fail closed (never silently pass).
            bad_base = mono.check(root, '0000000000000000000000000000000000000000', live_configs=set())
            self.assertTrue(any('unknown or invalid base commit' in p for p in bad_base))

    def test_cycles_ratchet_locks_deep_prefixes_and_live_workspace_configs(self):
        base = {
            'deep': ['grapt_product::dogfood'],
            'configs': [
                'grapt-api',
                'grapt-product',
                'grapt-product[all-features]',
                'grapt-product[feature:legacy-ui]',
            ],
            'cycles': {'grapt-api': [['a::x', 'a::y']], 'grapt-product': [['c::a', 'c::b']]},
            'edges': {
                'grapt-api': [['a::x', 'a::y'], ['a::y', 'a::x']],
                'grapt-product': [['c::a', 'c::b'], ['c::b', 'c::a']],
            },
        }
        live = {
            'grapt-api',
            'grapt-product',
            'grapt-product[all-features]',
            'grapt-product[feature:legacy-ui]',
        }
        broadened_deep = dict(base, deep=['grapt_product'])
        self.assertTrue(any('deep prefixes' in p for p in mono.check_cycles_ratchet(base, broadened_deep, live)))

        dropped_config = dict(base, configs=['grapt-api', 'grapt-product', 'grapt-product[feature:legacy-ui]'])
        self.assertTrue(any('checked config grapt-product[all-features] was dropped' in p
                            for p in mono.check_cycles_ratchet(base, dropped_config, live)))

        # Deleting ALL entries for a still-live target (grapt-api) must fail closed.
        deleted_live_target = {
            'deep': ['grapt_product::dogfood'],
            'configs': ['grapt-product', 'grapt-product[all-features]', 'grapt-product[feature:legacy-ui]'],
            'cycles': {'grapt-product': [['c::a', 'c::b']]},
            'edges': {'grapt-product': [['c::a', 'c::b'], ['c::b', 'c::a']]},
        }
        self.assertTrue(any('checked config grapt-api was dropped' in p
                            for p in mono.check_cycles_ratchet(base, deleted_live_target, live)))

        # Deleting entries for a genuinely removed workspace target is allowed.
        self.assertEqual(
            mono.check_cycles_ratchet(
                base,
                deleted_live_target,
                {'grapt-product', 'grapt-product[all-features]', 'grapt-product[feature:legacy-ui]'},
            ),
            [],
        )

        # Deleting a removed Cargo feature's config while the library target still exists is allowed.
        deleted_feature = dict(base, configs=['grapt-api', 'grapt-product', 'grapt-product[all-features]'])
        live_without_feature = {'grapt-api', 'grapt-product', 'grapt-product[all-features]'}
        self.assertEqual(mono.check_cycles_ratchet(base, deleted_feature, live_without_feature), [])
        # Dropping that feature config while it is still live must still fail closed.
        self.assertTrue(any('checked config grapt-product[feature:legacy-ui] was dropped' in p
                            for p in mono.check_cycles_ratchet(base, deleted_feature, live)))

    def test_cycles_ratchet_wires_new_feature_baseline_inheritance(self):
        c2, e2 = [['c::a', 'c::b']], [['c::a', 'c::b'], ['c::b', 'c::a']]
        base = {'configs': ['p'], 'cycles': {'p': c2}, 'edges': {'p': e2}}
        head = {'configs': ['p', 'p[feature:frozen]'],
                'cycles': {'p': c2, 'p[feature:frozen]': c2},
                'edges': {'p': e2, 'p[feature:frozen]': e2}}
        self.assertEqual(mono.check_cycles_ratchet(base, head, {'p', 'p[feature:frozen]'}), [])
        self.assertTrue(mono.check_cycles_ratchet(base, head, {'p'}))
        grown = {**head, 'edges': {'p': e2, 'p[feature:frozen]': e2 + [['c::a', 'c::c']]}}
        problems = mono.check_cycles_ratchet(base, grown, {'p', 'p[feature:frozen]'})
        self.assertTrue(any('new cyclic edge c::a -> c::c' in p for p in problems))

    def test_git_show_json_fails_closed_on_git_errors(self):
        from unittest.mock import patch

        class Failed:
            returncode = 128
            stdout = ''
            stderr = 'fatal: unable to read tree'

        with patch.object(mono.subprocess, 'run', return_value=Failed()):
            doc, err = mono.git_show_json(Path('.'), 'HEAD', mono.CYCLES_RATCHET)
        self.assertIsNone(doc)
        self.assertIsNotNone(err)
        self.assertIn('failed to inspect base commit', err)


if __name__ == '__main__':
    unittest.main()
