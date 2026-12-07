from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import publication_scan


def git(root, *args):
    return subprocess.check_output(["git", *args], cwd=root, text=True).strip()


class AddedLineTests(unittest.TestCase):
    def test_a_moved_file_adds_only_the_lines_its_move_edits(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            git(root, "init", "-q")
            git(root, "config", "user.email", "fixture@example.invalid")
            git(root, "config", "user.name", "fixture")
            body = "".join(f"line {n}\n" for n in range(40))
            (root / "old").mkdir()
            (root / "old" / "lib.rs").write_text(body)
            git(root, "add", "-A")
            git(root, "commit", "-q", "-m", "seed")
            (root / "new").mkdir()
            git(root, "mv", "old/lib.rs", "new/lib.rs")
            (root / "new" / "lib.rs").write_text(body.replace("line 7\n", "line seven\n"))
            git(root, "add", "-A")
            git(root, "commit", "-q", "-m", "move")
            with patch.object(publication_scan, "_git",
                              lambda *args: subprocess.check_output(["git", *args], cwd=root).decode()):
                added = publication_scan.commit_added_lines(git(root, "rev-parse", "HEAD"))
            self.assertEqual(added, [("new/lib.rs", "line seven")])


class HygieneTests(unittest.TestCase):
    # Flagged words are assembled so this file never carries them literally.
    WORD = "Del" + "ta"

    def test_a_short_message_id_is_flagged(self):
        self.assertEqual(publication_scan._hygiene_violation("see msg-" + "0123abcd", "fixture"),
                         "floor-msg-id")
        self.assertIsNone(publication_scan._hygiene_violation("see msg-" + "0123abc", "fixture"))

    def test_only_the_exact_identifier_forms_are_exempt(self):
        for line in (f"pub(super) struct {self.WORD} {{", f"fn diff() -> {self.WORD} {{",
                     f"        {self.WORD} {{", f"    {self.WORD}(#[from] Instruction{self.WORD}Error),",
                     f"Err(InstructionError::{self.WORD}(x))"):
            self.assertIsNone(publication_scan._hygiene_violation(line, "fixture"), line)
        for line in (f"{self.WORD} ruled it", f"struct {self.WORD} reviewed by {self.WORD}",
                     f"let name = \"{self.WORD}\";"):
            self.assertEqual(publication_scan._hygiene_violation(line, "fixture"), "seat-name", line)


    def test_only_the_exact_fixture_bound_lines_are_exempt(self):
        name = "Be" + "ta"
        exact = f'    svc.answer(&ev("evt_r")?, &id, &json!({{"name": "{name}"}}), 0)?,'
        self.assertIsNone(publication_scan._hygiene_violation(exact, "fixture"))
        for line in (exact + " // " + name, exact.replace("evt_r", "evt_s")):
            self.assertEqual(publication_scan._hygiene_violation(line, "fixture"), "seat-name", line)


    def test_model_release_stages_are_exempt_only_in_their_exact_form(self):
        alpha, beta = "Al" + "pha", "Be" + "ta"
        for line in (f'        {alpha} => "alpha",', f'        {beta} => "beta",'):
            self.assertIsNone(publication_scan._hygiene_violation(line, "fixture"), line)
        self.assertEqual(publication_scan._hygiene_violation(
            f'        {alpha} => "alpha", // {alpha} ruled', "fixture"), "seat-name")

    def test_upstream_data_exempts_only_its_words_on_its_exact_path(self):
        alpha, beta = "Al" + "pha", "Be" + "ta"
        message = "msg-" + "0123abcd"
        cases = {
            "crates/grapt-connections/src/catalog/models.dev-2026-11-03.json":
                f'{{"name":"Grok 4.20 {beta} Reasoning","description":"Aleph {alpha}\'s model"}}',
            "third-party/regress-0.10.5/src/unicodetables.rs":
                f'        "{alpha}" | "{alpha}betic" => Some({alpha}betic),',
            "third-party/regress-0.10.5/tests/unicode_property_escapes.rs":
                f'const REGEXES: [&str; 1] = ["^\\\\p{{{alpha}}}+$"];',
        }
        for path, line in cases.items():
            self.assertIsNone(publication_scan._hygiene_violation(line, "fixture", path), path)
            self.assertEqual(publication_scan._hygiene_violation(
                line + f" // {alpha} ruled this change", "fixture", path), "seat-name", path)
            self.assertEqual(publication_scan._hygiene_violation(line + " " + message, "fixture", path),
                             "floor-msg-id", path)
            self.assertEqual(publication_scan._hygiene_violation(line, "fixture", path + ".copy"),
                             "seat-name", path)
            self.assertEqual(publication_scan._hygiene_violation(line, "fixture"), "seat-name", path)


    def test_held_finding_keys_exempt_only_the_complete_identifier(self):
        seat = "E" + "TA"
        for path, key in [
            ("crates/grapt-runtime/mutations/manifest.json", f"{seat}-R1-F1"),
            ("crates/grapt-runtime/mutations/manifest.json", f"{seat}-R1-F2"),
            ("crates/grapt-runtime/src/provider_source/tests.rs", f"U2-{seat}-R1-F1"),
            ("crates/grapt-permission/mutations/manifest.json", f"{seat}-R2-01"),
        ]:
            with self.subTest(path=path, key=key):
                self.assertIsNone(publication_scan._hygiene_violation(f'"{key}"', "fixture", path))
                for suffix in ("0", "A", "_copy", "-copy"):
                    with self.subTest(suffix=suffix):
                        self.assertEqual(publication_scan._hygiene_violation(
                            f'"{key}{suffix}"', "fixture", path), "seat-folder")
                self.assertEqual(publication_scan._hygiene_violation(
                    f'"{key}"', "fixture", path+".copy"), "seat-folder")

    def test_held_windows_root_does_not_exempt_a_sibling_directory(self):
        root = "E:/temp/" + "ka" + "ppa-perf-bench02-20261024"
        worker = "scripts/build/windows_native_worker.py"
        self.assertIsNone(publication_scan._hygiene_violation(
            root + "/.pc-run.lock", "fixture", worker))
        self.assertEqual(publication_scan._hygiene_violation(
            root + "-copy/.pc-run.lock", "fixture", worker), "seat-folder")
        for path in (worker + ".copy", "scripts/stateengine-native/WINDOWS-BOUND-MCP.md"):
            with self.subTest(path=path):
                self.assertEqual(publication_scan._hygiene_violation(
                    root + "/.pc-run.lock", "fixture", path), "seat-folder")

    def test_a_bare_home_root_is_not_an_account(self):
        # A closing quote after the root, or a Windows root ending in a
        # separator, is not an account name: only a name character starts one.
        for line in ('const ROOTS: [&str; 1] = ["/home/"];',
                     'keeps("path /home/ then a space", &["/home/"]);',
                     "/home/" + "example/project", "/home/" + "user/project"):
            with self.subTest(line=line):
                self.assertIsNone(publication_scan._hygiene_violation(line, "fixture"), line)
        # A real account still fails, in prose and in a quoted path alike.
        # The account is assembled so this file never carries the literal.
        account = "ali" + "ce"
        for line in ("cannot read /home/" + account + "/project/file",
                     'r#"cannot read /home/' + account + '/project/file"#',
                     'r#"cannot open C:\\Users\\' + account + '\\project\\x"#'):
            with self.subTest(line=line):
                self.assertEqual(
                    publication_scan._hygiene_violation(line, "fixture"), "real-path", line)

    def test_an_account_segment_may_start_with_a_non_ascii_character(self):
        # A real account name is not restricted to ASCII: an ASCII-only first
        # character would exempt this segment from the scan entirely.
        team = "\u00e9" + "quipe"
        for line in ("cannot read /home/" + team + "/project/file",
                     'r#"cannot read /home/' + team + '/project/file"#',
                     'r#"cannot open C:\\Users\\' + team + '\\project\\x"#'):
            with self.subTest(line=line):
                self.assertEqual(
                    publication_scan._hygiene_violation(line, "fixture"), "real-path", line)


class ExemptDataThroughCommitsTests(unittest.TestCase):
    def test_an_unrelated_attribution_beside_catalog_data_is_still_flagged(self):
        path = "crates/grapt-connections/src/catalog/models.dev-2026-11-03.json"
        beta, alpha = "Be" + "ta", "Al" + "pha"
        clean = f'{{"name":"Grok 4.20 {beta} Reasoning"}}'
        for added, expected in ((clean, []), (clean + f" // {alpha} ruled this change", ["seat-name"])):
            with patch.object(publication_scan, "commit_added_lines", return_value=[(path, added)]), \
                 patch.object(publication_scan, "_scan_commit", return_value=[]):
                found = publication_scan.check_commits(["0" * 40], ("fixture", "fixture@example.invalid"))
            self.assertEqual([line.split(": ")[3] for line in found], expected, added)


class ContributorTests(unittest.TestCase):
    def test_a_contributor_pull_request_is_judged_by_its_content_alone(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            git(root, "init", "-q")
            git(root, "config", "user.email", "1+fixture@users.noreply.github.com")
            git(root, "config", "user.name", "Fixture")
            (root / "notes.txt").write_text("seed\n")
            git(root, "add", "-A")
            git(root, "commit", "-q", "-m", "docs(notes): seed\n\nCo-Authored-By: Claude <noreply@anthropic.com>")
            base = git(root, "rev-parse", "HEAD")
            outsider = ["-c", "user.name=Outside Contributor", "-c", "user.email=outside@example.invalid"]
            (root / "notes.txt").write_text("seed\nclearer wording\n")
            git(root, "add", "-A")
            git(root, *outsider, "commit", "-q", "-m",
                "Fix a typo\n\nSigned-off-by: Outside Contributor <outside@example.invalid>")
            run = (lambda *args: subprocess.check_output(["git", *args], cwd=root).decode())
            with patch.object(publication_scan, "_git", run), \
                 patch.object(publication_scan, "REQUIRED_AUTHOR_NAME", "Fixture"), \
                 patch.object(publication_scan, "REQUIRED_AUTHOR_EMAIL", "1+fixture@users.noreply.github.com"):
                self.assertEqual(publication_scan.check(base, contributor=True), [])
                strict = publication_scan.check(base)
                self.assertTrue(any("author-identity" in line for line in strict), strict)
                self.assertTrue(any("trailer" in line for line in strict), strict)
                (root / "notes.txt").write_text("seed\nclearer wording\nsee msg-" + "0123abcd\n")
                git(root, "add", "-A")
                git(root, *outsider, "commit", "-q", "-m", "More notes")
                leaked = publication_scan.check(base, contributor=True)
            self.assertEqual([line.split(": ")[-2] for line in leaked], ["floor-msg-id"], leaked)


class PublicCopyGateTests(unittest.TestCase):
    def test_checkout_and_commit_range_reject_publication_leaks(self):
        drive = "Q:" + "\\"
        cases = [
            (drive + "private\\candidate", "windows-drive-path"),
            ('"' + drive.replace("\\", "\\\\") + r'private\\candidate"', "windows-drive-path"),
            ("q:" + "\\", "windows-drive-path"),
            ("R6-" + "CUTOVER-SOAK-" + "99", "fleet-run-id"),
            ("20990101000000-" + "0123456789abcdef", "fleet-run-id"),
            ("review " + "B", "seat-lane-name"),
            ("lane-" + "sig" + "ma", "seat-lane-name"),
            ("review-" + "ome" + "ga", "seat-lane-name"),
            ("SE " + "Code", "legacy-product-copy"),
            ("unavailable in " + "this" + " slice", "legacy-product-copy"),
            ("se\t" + "compacts", "legacy-product-copy"),
            ("other providers use SE " + "summary", "legacy-product-copy"),
        ]
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            git(root, "init", "-q")
            git(root, "config", "user.name", "Fixture")
            git(root, "config", "user.email", "1+fixture@users.noreply.github.com")
            paths = ["docs/guide.md", "crates/example/src/lib.rs"]
            baseline = "The x-secode-request header uses secode.api.health.v1.\n"
            scanner = Path(publication_scan.__file__).resolve()

            def run_scan(*args):
                return subprocess.run([sys.executable, str(scanner), *args], cwd=root,
                                      capture_output=True, text=True, check=False)

            for path in paths:
                (root / path).parent.mkdir(parents=True)
                (root / path).write_text(baseline)
            git(root, "add", "--", *paths)
            git(root, "commit", "-qm", "docs(guide): seed")
            base = git(root, "rev-parse", "HEAD")
            self.assertEqual(run_scan().returncode, 0)
            for path in paths:
                (root / path).write_text(baseline + "\n".join(value for value, _ in cases) + "\n")
            git(root, "commit", "-qam", "docs(guide): introduce synthetic violations")
            result = run_scan()
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertEqual(result.stdout.splitlines(), [
                f"publication-scan: {path}:{number}: {rule}"
                for path in sorted(paths)
                for number, (_, rule) in enumerate(cases, 2)
            ])

            for path in paths:
                (root / path).write_text(baseline)
            git(root, "commit", "-qam", "docs(guide): remove synthetic violations")
            self.assertEqual(run_scan().returncode, 0)
            committed = run_scan(base, "--contributor")
            self.assertEqual(committed.returncode, 1, committed.stderr)
            self.assertEqual(
                [line.split(": ", 4)[3] for line in committed.stdout.splitlines()],
                [rule for _ in paths for _, rule in cases],
            )

    def test_windows_exception_is_bound_to_its_file_and_example(self):
        path = "crates/grapt-config/src/reload.rs"
        example = "C:" + "\\\\"
        denied = "Q:" + "\\private"
        cases = [
            (path, example, None),
            (path + ".copy", example, "windows-drive-path"),
            (path, example + " " + denied, "windows-drive-path"),
            (path, example + "private", "windows-drive-path"),
            (path, example + "private folder", "windows-drive-path"),
            (path, f'"{example}" SE ' + "Code", "legacy-product-copy"),
        ]
        for name, line, result in cases:
            with self.subTest(path=name, line=line):
                self.assertEqual(publication_scan._publication_violation(line, name), result)


if __name__ == "__main__":
    unittest.main()
