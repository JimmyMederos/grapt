"""A signed Linux package verifies with OpenSSL; every altered one does not."""
import hashlib
import json
from pathlib import Path
import shutil
import subprocess

import pytest

import sign_release
import signing_check
import update_journey
from test_package_refusals import build_fixture, run_packager

pytestmark = pytest.mark.skipif(shutil.which("openssl") is None, reason="signing needs OpenSSL")


def signing_key(path: Path) -> tuple[Path, str]:
    subprocess.run(["openssl", "genpkey", "-algorithm", "ed25519", "-out", path], check=True)
    return path, sign_release.public_key(path)


def assembled(tmp_path: Path, embedded: str, **changes: object) -> Path:
    target = signing_check.LINUX_TARGET
    artifacts, receipt = build_fixture(tmp_path, target=target)
    binary = f"embeds {embedded}".encode()
    (artifacts / "grapt").write_bytes(binary)
    document = json.loads(receipt.read_text(encoding="utf-8"))
    document["outputs"]["grapt"].update(
        sha256=hashlib.sha256(binary).hexdigest(), bytes=len(binary))
    receipt.write_text(json.dumps(document), encoding="utf-8")
    assert run_packager(tmp_path, artifacts, receipt, target=target) == 0
    package = tmp_path / "package"
    (package / "plugin-bridge").mkdir()
    (package / "plugin-bridge/index.mjs").write_bytes(b"bridge")
    path = package / signing_check.MANIFEST
    manifest = json.loads(path.read_text(encoding="utf-8"))
    # The checkout running these tests may be dirty; a release's may not.
    manifest["assembly_provenance"]["clean"] = True
    manifest["plugin_runtime"] = {"status": "included", "assets": {"plugin-bridge/index.mjs": {
        "sha256": hashlib.sha256(b"bridge").hexdigest(), "bytes": 6}}}
    path.write_text(json.dumps({**manifest, **changes}), encoding="utf-8")
    return package


def states(package: Path, key: str | None) -> list[str]:
    observed = signing_check.check_target(package, signing_check.LINUX_TARGET, release_key=key)
    assert observed["all_signed"] == (observed["states_observed"] == ["signed"])
    return observed["states_observed"]


def test_a_signed_package_verifies_and_any_altered_file_does_not(tmp_path: Path, monkeypatch) -> None:
    private, key = signing_key(tmp_path / "key.pem")
    package = assembled(tmp_path, key.upper())
    assert states(package, key) == ["unsigned"]
    monkeypatch.chdir(tmp_path)
    assert sign_release.sign(package, Path("key.pem")) == key
    assert (package / signing_check.SIGNATURE).stat().st_size == 64
    assert states(package, key.upper()) == ["signed"]
    assert states(package, None) == ["unverifiable"]
    assert states(package, signing_key(tmp_path / "other.pem")[1]) == ["invalid-signature"]
    for name in ["grapt-migrate", "build-receipt.json", "QUICKSTART.md", "plugin-bridge/index.mjs"]:
        original = (package / name).read_bytes()
        (package / name).write_bytes(original + b" ")
        assert states(package, key) == ["differs-from-signed-manifest"], name
        (package / name).write_bytes(original)
    (package / "QUICKSTART.md").rename(package / "guide")
    (package / "QUICKSTART.md").symlink_to("guide")
    assert states(package, key) == ["differs-from-signed-manifest"]
    with (package / signing_check.MANIFEST).open("ab") as manifest:
        manifest.write(b" ")
    assert states(package, key) == ["invalid-signature"]


@pytest.mark.parametrize("changes, reason", [
    ({"target": signing_check.WINDOWS_TARGET}, "target"),
    ({"profile": "debug"}, "release-profile"),
    ({"assembly_provenance": {"clean": False}}, "clean checkout"),
    ({"release_version": "1.0"}, "dotted"),
    ({"guide_sha256": "0" * 64}, "QUICKSTART.md"),
    ({"stateengine": {"status": "included", "assets": {}}}, "stateengine"),
])
def test_an_unfit_package_never_reaches_the_private_key(tmp_path, monkeypatch, changes, reason) -> None:
    package = assembled(tmp_path, "00" * 32, **changes)
    monkeypatch.setattr(sign_release, "openssl", lambda *_: pytest.fail("the key was used"))
    with pytest.raises((sign_release.SigningError, signing_check.ReleaseTrustError), match=reason):
        sign_release.sign(package, tmp_path / "key.pem")
    assert not (package / signing_check.SIGNATURE).exists()


def test_a_refused_or_interrupted_signing_leaves_no_signature(tmp_path: Path, monkeypatch) -> None:
    private, key = signing_key(tmp_path / "key.pem")
    package = assembled(tmp_path, key)
    signature = package / signing_check.SIGNATURE
    before = sorted(package.iterdir())
    with monkeypatch.context() as patch:
        patch.setattr(sign_release, "public_key", lambda _private: "11" * 32)
        with pytest.raises(sign_release.SigningError, match="does not embed"):
            sign_release.sign(package, private)
    with monkeypatch.context() as patch:
        patch.setattr(signing_check, "linux_release", lambda *_: (_ for _ in ()).throw(KeyboardInterrupt))
        with pytest.raises(KeyboardInterrupt):
            sign_release.sign(package, private)
    assert sorted(package.iterdir()) == before
    signature.symlink_to(tmp_path / "elsewhere")
    with pytest.raises(sign_release.SigningError, match="already exists"):
        sign_release.sign(package, private)
    assert not (tmp_path / "elsewhere").exists()


@pytest.mark.parametrize("text", ["ab " * 32, "ab" * 31, "zz" * 32, "ab" * 32 + "\n", ""])
def test_a_release_key_has_one_spelling(tmp_path: Path, text: str) -> None:
    with pytest.raises(ValueError, match="64 hexadecimal"):
        signing_check.linux_release(tmp_path, text)


@pytest.mark.parametrize("answers, state, detail", [
    ([(0, ""), (3, "code failed to satisfy specified code requirement(s)")],
     "unsigned", "code failed to satisfy"),
    ([(0, ""), (1, "errSecInternalComponent")],
     "unverifiable", "exited 1 checking the publisher: errSecInternalComponent"),
    ([(0, ""), (2, "invalid requirement")], "unverifiable", "exited 2 checking"),
    ([(0, ""), (-9, "")], "unverifiable", "exited -9 checking"),
    ([(0, ""), (0, ""), (1, "No such file or directory")],
     "unverifiable", "exited 1 naming the publisher: No such file"),
    ([(0, ""), (0, ""), (0, "Authority=Developer ID Application: Example")],
     "signed", "Authority=Developer ID"),
])
def test_only_an_unmet_requirement_makes_an_intact_macos_file_unsigned(
        tmp_path: Path, monkeypatch, answers, state, detail) -> None:
    replies = iter(answers)
    monkeypatch.setattr(signing_check, "codesign", lambda *_: next(replies))
    observed = signing_check.macos_signature(tmp_path / "grapt")
    assert observed["state"] == state
    assert detail in observed["detail"]
    assert next(replies, None) is None


def test_rehearsals_allow_only_an_unsigned_package_to_be_unsigned(tmp_path: Path) -> None:
    assert "--allow-unsigned" in update_journey.update_command("grapt", tmp_path, "prefix")
    (tmp_path / signing_check.SIGNATURE).touch()
    assert "--allow-unsigned" not in update_journey.update_command("grapt", tmp_path, "prefix")
