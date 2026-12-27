"""Unit tests for release build path-remapping env and binary leak scanner."""
from __future__ import annotations

import hashlib
import os
import shlex
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import build_artifacts
import package
import shipped


class BuildCargoEnvTests(unittest.TestCase):
    def test_encoded_rustflags_dedup_longest_first_and_unsets_rustflags(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp).resolve()
            real_root = base / "real-src"
            real_root.mkdir()
            link_root = base / "link-src"
            link_root.symlink_to(real_root)
            target_dir = base / "real-src" / "target-out"
            target_dir.mkdir()
            home_dir = base / "home"
            cargo_home = home_dir / ".cargo"
            cargo_home.mkdir(parents=True)

            env = build_artifacts.build_cargo_env(
                {
                    "HOME": str(home_dir),
                    "CARGO_HOME": str(cargo_home),
                    "RUSTFLAGS": "-C target-cpu=native -C link-arg=-Wl,--as-needed",
                },
                target="x86_64-unknown-linux-gnu",
                root=link_root,
                target_dir=str(target_dir),
            )

            self.assertNotIn("RUSTFLAGS", env)
            flags = env["CARGO_ENCODED_RUSTFLAGS"].split("\x1f")
            self.assertEqual(
                flags[:4],
                ["-C", "target-cpu=native", "-C", "link-arg=-Wl,--as-needed"],
            )
            remaps = [flag for flag in flags if flag.startswith("--remap-path-prefix=")]
            # Deduplicated across raw and resolved forms; symlink adds both forms.
            self.assertEqual(len(remaps), len(set(remaps)))
            prefixes = [flag.split("=", 2)[1] for flag in remaps]
            self.assertIn(str(link_root), prefixes)
            self.assertIn(str(real_root), prefixes)
            self.assertIn(str(target_dir), prefixes)
            self.assertIn(str(cargo_home), prefixes)
            self.assertIn(str(home_dir), prefixes)
            # Longest / most-specific prefix first.
            lengths = [len(p) for p in prefixes]
            self.assertEqual(lengths, sorted(lengths, reverse=True))
            self.assertLess(prefixes.index(str(target_dir)), prefixes.index(str(real_root)))
            self.assertLess(prefixes.index(str(cargo_home)), prefixes.index(str(home_dir)))

    def test_preserves_existing_cargo_encoded_rustflags(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp).resolve()
            root = base / "src"
            root.mkdir()
            target_dir = base / "target"
            target_dir.mkdir()

            env = build_artifacts.build_cargo_env(
                {
                    "CARGO_ENCODED_RUSTFLAGS": "-C\x1fdebuginfo=0",
                    "RUSTFLAGS": "-C opt-level=1",
                },
                target="x86_64-unknown-linux-gnu",
                root=root,
                target_dir=str(target_dir),
            )

            self.assertNotIn("RUSTFLAGS", env)
            flags = env["CARGO_ENCODED_RUSTFLAGS"].split("\x1f")
            self.assertEqual(flags[:2], ["-C", "debuginfo=0"])
            self.assertNotIn("opt-level=1", flags)
            self.assertIn(f"--remap-path-prefix={target_dir}=/build/target", flags)
            self.assertIn(f"--remap-path-prefix={root}=/build/src", flags)

    def test_target_cflags_linux_gnu(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp).resolve()
            root = base / "src"
            root.mkdir()
            target_dir = base / "target"
            target_dir.mkdir()

            env = build_artifacts.build_cargo_env(
                {"CFLAGS_x86_64_unknown_linux_gnu": "-O2"},
                target="x86_64-unknown-linux-gnu",
                root=root,
                target_dir=str(target_dir),
            )

            cflags = shlex.split(env["CFLAGS_x86_64_unknown_linux_gnu"])
            self.assertEqual(cflags[0], "-O2")
            self.assertIn(f"-ffile-prefix-map={target_dir}=/build/target", cflags)
            self.assertIn(f"-ffile-prefix-map={root}=/build/src", cflags)
            self.assertNotIn("/DWIN32_LEAN_AND_MEAN", cflags)

    def test_target_cflags_windows_msvc_preserves_rquickjs_flags(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp).resolve()
            root = base / "src"
            root.mkdir()
            target_dir = base / "target"
            target_dir.mkdir()

            env = build_artifacts.build_cargo_env(
                {},
                target="x86_64-pc-windows-msvc",
                root=root,
                target_dir=str(target_dir),
            )

            cflags = shlex.split(env["CFLAGS_x86_64_pc_windows_msvc"])
            self.assertIn("/DWIN32_LEAN_AND_MEAN", cflags)
            self.assertIn("/std:c11", cflags)
            self.assertIn("/experimental:c11atomics", cflags)
            self.assertIn(f"/clang:-ffile-prefix-map={target_dir}=/build/target", cflags)
            self.assertIn(f"/clang:-ffile-prefix-map={root}=/build/src", cflags)

    def test_target_cflags_parenthesized_target_dir_is_not_shell_quoted(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp).resolve()
            root = base / "src"
            root.mkdir()
            target_dir = base / "rustc_1.97.1_(8bab26f4f_2026-07-14)" / "wt"
            target_dir.mkdir(parents=True)

            env = build_artifacts.build_cargo_env(
                {},
                target="x86_64-unknown-linux-gnu",
                root=root,
                target_dir=str(target_dir),
            )

            raw = env["CFLAGS_x86_64_unknown_linux_gnu"]
            self.assertNotIn("'", raw)
            self.assertNotIn("CC_SHELL_ESCAPED_FLAGS", env)
            self.assertIn(f"-ffile-prefix-map={target_dir}=/build/target", raw.split())

    def test_target_cflags_with_spaces_sets_cc_shell_escaped_flags(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp).resolve()
            root = base / "src dir"
            root.mkdir()
            target_dir = base / "target"
            target_dir.mkdir()

            env = build_artifacts.build_cargo_env(
                {},
                target="x86_64-unknown-linux-gnu",
                root=root,
                target_dir=str(target_dir),
            )

            self.assertEqual(env.get("CC_SHELL_ESCAPED_FLAGS"), "1")
            cflags = shlex.split(env["CFLAGS_x86_64_unknown_linux_gnu"])
            self.assertIn(f"-ffile-prefix-map={root}=/build/src", cflags)


    def test_target_cflags_honors_inherited_cc_shell_escaped_flags(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp).resolve()
            root = base / "src"
            root.mkdir()
            target_dir = base / "rustc_1.97.1_(8bab26f4f_2026-07-14)"
            target_dir.mkdir()

            env = build_artifacts.build_cargo_env(
                {"CC_SHELL_ESCAPED_FLAGS": "true"},
                target="x86_64-unknown-linux-gnu",
                root=root,
                target_dir=str(target_dir),
            )

            self.assertEqual(env.get("CC_SHELL_ESCAPED_FLAGS"), "true")
            cflags = shlex.split(env["CFLAGS_x86_64_unknown_linux_gnu"])
            self.assertIn(f"-ffile-prefix-map={target_dir}=/build/target", cflags)
            self.assertIn("'", env["CFLAGS_x86_64_unknown_linux_gnu"])

    def test_target_cxxflags_linux_gnu_mirrors_prefix_maps(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp).resolve()
            root = base / "src"
            root.mkdir()
            target_dir = base / "target"
            target_dir.mkdir()

            env = build_artifacts.build_cargo_env(
                {"CXXFLAGS_x86_64_unknown_linux_gnu": "-O2 -fno-exceptions"},
                target="x86_64-unknown-linux-gnu",
                root=root,
                target_dir=str(target_dir),
            )

            cxxflags = shlex.split(env["CXXFLAGS_x86_64_unknown_linux_gnu"])
            self.assertEqual(cxxflags[:2], ["-O2", "-fno-exceptions"])
            self.assertIn(f"-ffile-prefix-map={target_dir}=/build/target", cxxflags)
            self.assertIn(f"-fdebug-prefix-map={target_dir}=/build/target", cxxflags)
            self.assertIn(f"-ffile-prefix-map={root}=/build/src", cxxflags)
            self.assertIn(f"-fdebug-prefix-map={root}=/build/src", cxxflags)
            self.assertNotIn("/std:c11", cxxflags)
            self.assertNotIn("CC_SHELL_ESCAPED_FLAGS", env)

    def test_target_cxxflags_windows_msvc_excludes_c11_flags(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp).resolve()
            root = base / "src"
            root.mkdir()
            target_dir = base / "target"
            target_dir.mkdir()

            env = build_artifacts.build_cargo_env(
                {},
                target="x86_64-pc-windows-msvc",
                root=root,
                target_dir=str(target_dir),
            )

            cxxflags = shlex.split(env["CXXFLAGS_x86_64_pc_windows_msvc"])
            self.assertNotIn("/std:c11", cxxflags)
            self.assertNotIn("/experimental:c11atomics", cxxflags)
            self.assertIn(f"/clang:-ffile-prefix-map={target_dir}=/build/target", cxxflags)
            self.assertIn(f"/clang:-fdebug-prefix-map={target_dir}=/build/target", cxxflags)
            self.assertIn(f"/clang:-ffile-prefix-map={root}=/build/src", cxxflags)
            self.assertIn(f"/clang:-fdebug-prefix-map={root}=/build/src", cxxflags)

    def test_target_cxxflags_parenthesized_target_dir_is_not_shell_quoted(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp).resolve()
            root = base / "src"
            root.mkdir()
            target_dir = base / "rustc_1.97.1_(8bab26f4f_2026-07-14)" / "wt"
            target_dir.mkdir(parents=True)

            env = build_artifacts.build_cargo_env(
                {},
                target="x86_64-unknown-linux-gnu",
                root=root,
                target_dir=str(target_dir),
            )

            raw = env["CXXFLAGS_x86_64_unknown_linux_gnu"]
            self.assertNotIn("'", raw)
            self.assertNotIn("CC_SHELL_ESCAPED_FLAGS", env)
            self.assertIn(f"-ffile-prefix-map={target_dir}=/build/target", raw.split())
            self.assertIn(f"-fdebug-prefix-map={target_dir}=/build/target", raw.split())

    def test_target_cxxflags_with_spaces_sets_cc_shell_escaped_flags_for_both(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp).resolve()
            root = base / "src"
            root.mkdir()
            target_dir = base / "rustc_1.97.1_(8bab26f4f_2026-07-14)"
            target_dir.mkdir()

            env = build_artifacts.build_cargo_env(
                {"CXXFLAGS_x86_64_unknown_linux_gnu": "-DMACRO='value with space'"},
                target="x86_64-unknown-linux-gnu",
                root=root,
                target_dir=str(target_dir),
            )

            self.assertEqual(env.get("CC_SHELL_ESCAPED_FLAGS"), "1")
            # Both CFLAGS and CXXFLAGS must be shell-escaped once CC_SHELL_ESCAPED_FLAGS=1 is set.
            self.assertIn("'", env["CFLAGS_x86_64_unknown_linux_gnu"])
            self.assertIn("'", env["CXXFLAGS_x86_64_unknown_linux_gnu"])
            cxxflags = shlex.split(env["CXXFLAGS_x86_64_unknown_linux_gnu"])
            self.assertIn("-DMACRO=value with space", cxxflags)
            self.assertIn(f"-ffile-prefix-map={target_dir}=/build/target", cxxflags)

    def test_target_cxxflags_honors_inherited_cc_shell_escaped_flags(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp).resolve()
            root = base / "src"
            root.mkdir()
            target_dir = base / "rustc_1.97.1_(8bab26f4f_2026-07-14)"
            target_dir.mkdir()

            env = build_artifacts.build_cargo_env(
                {"CC_SHELL_ESCAPED_FLAGS": "true"},
                target="x86_64-unknown-linux-gnu",
                root=root,
                target_dir=str(target_dir),
            )

            self.assertEqual(env.get("CC_SHELL_ESCAPED_FLAGS"), "true")
            cxxflags = shlex.split(env["CXXFLAGS_x86_64_unknown_linux_gnu"])
            self.assertIn(f"-ffile-prefix-map={target_dir}=/build/target", cxxflags)
            self.assertIn("'", env["CXXFLAGS_x86_64_unknown_linux_gnu"])


class ReceiptTests(unittest.TestCase):
    def test_every_target_the_builder_knows_has_the_packagers_suffix(self) -> None:
        suffixes = {target: recipe["suffix"] for target, recipe in build_artifacts.TARGETS.items()}
        self.assertEqual(suffixes, shipped.SUFFIX)

    def test_a_macos_build_is_native_remapped_and_attested(self) -> None:
        target = "aarch64-apple-darwin"
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp).resolve()
            root, target_dir = base / "src", base / "target"
            root.mkdir()
            built = []

            def run(argv, _timeout, env=None):
                build_artifacts.STEPS.append({"argv": argv, "cwd": "."})
                if argv[0] != "cargo":
                    return
                built.append((argv, env))
                release = target_dir / target / "release"
                release.mkdir(parents=True)
                for name in build_artifacts.BINARIES:
                    (release / name).write_bytes(f"Mach-O {name}".encode())

            argv = ["build_artifacts.py", "--target", target, "--root", str(root)]
            environment = {"CARGO_TARGET_DIR": str(target_dir), "HOME": str(base / "home")}
            with mock.patch.multiple(
                build_artifacts, run=run, require_toolchain=mock.DEFAULT, STEPS=[], ROOT=root,
                OUTPUT=root, TARGET=target, custody=mock.Mock(return_value=("a" * 40, "")),
            ), mock.patch.object(sys, "argv", argv), mock.patch.dict(os.environ, environment, clear=True):
                self.assertEqual(build_artifacts.main(), 0)

            [(command, env)] = built
            self.assertEqual(command[2:7], ["build", "--release", "--locked", "--target", target])
            self.assertIn(f"-ffile-prefix-map={root}=/build/src", env["CFLAGS_aarch64_apple_darwin"])
            path = root / "artifacts" / build_artifacts.RECEIPT_NAME
            receipt = package.load_receipt(path)
            package.complete(sorted(receipt["outputs"]), path, shipped.suffix_for(target))
            package.accounted_for(receipt, path, sorted(receipt["outputs"]))
            self.assertEqual((receipt["target"], receipt["tree_dirty"]), (target, False))
            for name, row in receipt["outputs"].items():
                copied = (root / "artifacts" / name).read_bytes()
                self.assertEqual(row["sha256"], hashlib.sha256(copied).hexdigest())


class BinaryPathLeakScanTests(unittest.TestCase):
    def test_accepts_remapped_build_paths(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp).resolve()
            binary = base / "clean-bin"
            binary.write_bytes(
                b"\x7fELF\x00/build/target/x86_64-unknown-linux-gnu/release/app\x00"
                b"/build/src/crates/grapt-app/src/main.rs\x00"
                b"/build/cargo/registry/src/foo.rs\x00"
                b"/build/home/example/.rustup\x00"
            )
            build_artifacts.assert_no_host_path_leaks(
                binary,
                root=base / "src",
                target_dir=str(base / "target"),
                env={"HOME": str(base / "home")},
            )

    def test_rejects_mnt_and_home_markers(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp).resolve()
            for leaked in (
                b"\x00/mnt/nvme/workspace/crates/grapt-app/src/main.rs\x00",
                b"\x00/home/example/.cargo/registry/src/foo.rs\x00",
                b"\x00/Users/example/src/lib.rs\x00",
            ):
                binary = base / "leaked-bin"
                binary.write_bytes(b"\x7fELF" + leaked)
                with self.assertRaises(RuntimeError) as ctx:
                    build_artifacts.assert_no_host_path_leaks(
                        binary,
                        root=base / "src",
                        target_dir=str(base / "target"),
                        env={"HOME": str(base / "home")},
                    )
                self.assertIn("host path leak(s) detected", str(ctx.exception))

    def test_rejects_custom_root_or_target_across_chunk_boundary(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp).resolve()
            root = base / "custom-checkout"
            root.mkdir()
            target_dir = base / "custom-target"
            target_dir.mkdir()
            binary = base / "boundary-bin"
            payload = b"A" * 60 + str(root).encode("utf-8") + b"/src/lib.rs\x00"
            binary.write_bytes(payload)

            findings = build_artifacts.scan_binary_for_host_paths(
                binary,
                root=root,
                target_dir=str(target_dir),
                env={},
                chunk_size=64,
            )
            self.assertTrue(findings)
            self.assertTrue(any("custom-checkout" in item for item in findings))


    def test_accepts_literal_home_roots_pattern_without_host_segment(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp).resolve()
            binary = base / "home-roots-bin"
            # Matches grapt-provider error_mask::secret_shapes::HOME_ROOTS in .rodata.
            binary.write_bytes(b"\x7fELF\x00/home//users/\\users\\\x00/mnt/\x00/Users/\x00")
            build_artifacts.assert_no_host_path_leaks(
                binary,
                root=base / "src",
                target_dir=str(base / "target"),
                env={"HOME": str(base / "home"), "CARGO_HOME": str(base / "cargo")},
            )

    def test_rejects_custom_cargo_home_outside_standard_roots(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp).resolve()
            custom_cargo = base / "opt-cargo-cache"
            custom_cargo.mkdir()
            binary = base / "cargo-home-leak-bin"
            binary.write_bytes(
                b"\x7fELF\x00" + str(custom_cargo).encode("utf-8") + b"/registry/src/crate/lib.rs\x00"
            )
            with self.assertRaises(RuntimeError) as ctx:
                build_artifacts.assert_no_host_path_leaks(
                    binary,
                    root=base / "src",
                    target_dir=str(base / "target"),
                    env={"HOME": str(base / "home"), "CARGO_HOME": str(custom_cargo)},
                )
            self.assertIn("opt-cargo-cache", str(ctx.exception))

    def test_rejects_windows_host_path_markers(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp).resolve()
            for leaked in (
                b"\x00" + b"C:\\Users\\example\\.cargo\\registry\\src\\foo.rs" + b"\x00",
                b"\x00" + b"c:\\users\\example\\work\\lib.rs" + b"\x00",
                b"\x00" + b"C:/Users/example/src/lib.rs" + b"\x00",
                b"\x00" + b"c:/users/example/src/lib.rs" + b"\x00",
                b"\x00" + b"\\\\?\\" + b"C:\\Users\\example\\src\\lib.rs" + b"\x00",
                b"\x00" + b"E:\\workspace\\crates\\grapt-app\\src\\main.rs" + b"\x00",
                b"\x00" + b"e:\\workspace\\crates\\grapt-app\\src\\main.rs" + b"\x00",
                b"\x00" + b"E:/workspace/crates/grapt-app/src/main.rs" + b"\x00",
                b"\x00" + b"e:/workspace/crates/grapt-app/src/main.rs" + b"\x00",
                b"\x00" + b"\\\\?\\" + b"E:\\workspace\\src\\main.rs" + b"\x00",
            ):
                binary = base / "win-leaked-bin"
                binary.write_bytes(b"MZ\x90\x00" + leaked)
                with self.assertRaises(RuntimeError, msg=f"expected leak refusal for {leaked!r}") as ctx:
                    build_artifacts.assert_no_host_path_leaks(
                        binary,
                        root=base / "src",
                        target_dir=str(base / "target"),
                        env={"HOME": str(base / "home")},
                    )
                self.assertIn("host path leak(s) detected", str(ctx.exception))

    def test_accepts_non_host_windows_marker_shapes_and_home_roots(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp).resolve()
            binary = base / "win-clean-bin"
            # Bare root literals, HOME_ROOTS \users\ table, URI schemes (file://),
            # and words ending in a drive-letter prefix must not false-positive.
            binary.write_bytes(
                b"MZ\x90\x00/home//users/\\users\\\x00"
                + b"C:\\Users\\" + b"\x00"
                + b"c:\\users\\" + b"\x00"
                + b"E:\\" + b"\x00"
                + b"e:/" + b"\x00"
                + b"file:///tmp/example\x00MIME:/foo/bar\x00type:/a/b\x00"
                + b"prefixC:\\Users\\example\\src\x00"
            )
            build_artifacts.assert_no_host_path_leaks(
                binary,
                root=base / "src",
                target_dir=str(base / "target"),
                env={"HOME": str(base / "home"), "CARGO_HOME": str(base / "cargo")},
            )


if __name__ == "__main__":
    unittest.main()
