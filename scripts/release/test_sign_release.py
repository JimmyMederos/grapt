"""A signed Linux package verifies with OpenSSL; every altered one does not."""
import hashlib
import json
from pathlib import Path
import shutil
import subprocess

import pytest

import sign_release
import signing_check
from test_package_refusals import build_fixture, run_packager

pytestmark = pytest.mark.skipif(shutil.which("openssl") is None, reason="signing needs OpenSSL")


def signing_key(path: Path) -> tuple[Path, str]:
    subprocess.run(["openssl", "genpkey", "-algorithm", "ed25519", "-out", path], check=True)
    return path, sign_release.public_key(path)


def assembled(tmp_path: Path, embedded: str) -> Path:
    artifacts, receipt = build_fixture(tmp_path)
    binary = f"embeds {embedded}".encode()
    (artifacts / "grapt").write_bytes(binary)
    document = json.loads(receipt.read_text(encoding="utf-8"))
    document["outputs"]["grapt"].update(
        sha256=hashlib.sha256(binary).hexdigest(), bytes=len(binary))
    receipt.write_text(json.dumps(document), encoding="utf-8")
    assert run_packager(tmp_path, artifacts, receipt) == 0
    return tmp_path / "package"


def states(package: Path, key: str | None) -> list[str]:
    return signing_check.check_target(
        package, signing_check.LINUX_TARGET, release_key=key)["states_observed"]


def test_a_signed_package_verifies_and_alterations_do_not(tmp_path: Path) -> None:
    private, key = signing_key(tmp_path / "key.pem")
    package = assembled(tmp_path, key)
    assert states(package, key) == ["unsigned"]
    assert sign_release.sign(package, private) == key
    assert (package / signing_check.SIGNATURE).stat().st_size == 64
    assert states(package, key) == ["signed"]
    assert states(package, None) == ["unverifiable"]
    assert states(package, signing_key(tmp_path / "other.pem")[1]) == ["invalid-signature"]

    (package / "grapt-migrate").write_bytes(b"replaced")
    assert states(package, key) == ["differs-from-signed-manifest", "signed"]
    with (package / signing_check.MANIFEST).open("ab") as manifest:
        manifest.write(b" ")
    assert states(package, key) == ["invalid-signature"]


def test_a_build_that_does_not_embed_the_key_is_not_signed(tmp_path: Path) -> None:
    private, _key = signing_key(tmp_path / "key.pem")
    package = assembled(tmp_path, "00" * 32)
    with pytest.raises(sign_release.SigningError, match="does not embed"):
        sign_release.sign(package, private)
    assert not (package / signing_check.SIGNATURE).exists()
