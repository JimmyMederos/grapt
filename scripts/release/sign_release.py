#!/usr/bin/env python3
"""Sign an assembled Linux release package, or refuse.

Writes `release-manifest.sig`: the raw 64-byte Ed25519 signature of the exact
`release-manifest.json` bytes. The manifest carries the digest of every
installed file, so this one signature covers the package, and `grapt update`
checks it against the public key compiled into the running build from
`GRAPT_LINUX_RELEASE_KEY`.

The private key stays in the PEM file it is read from; OpenSSL prompts for a
passphrase when it has one. Create a key and print its public half with:

    openssl genpkey -algorithm ed25519 -aes256 -out release-key.pem
    python3 scripts/release/sign_release.py --key release-key.pem --print-public-key
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

import signing_check

RELEASE_VERSION = re.compile(r"[0-9]+\.[0-9]+\.[0-9]+")


class SigningError(RuntimeError):
    """A refusal to sign with one named cause."""


def openssl(*arguments: object) -> bytes:
    done = subprocess.run(["openssl", *map(str, arguments)], stdout=subprocess.PIPE, check=False)
    if done.returncode != 0:
        raise SigningError(f"openssl {arguments[0]} exited {done.returncode}")
    return done.stdout


def public_key(private: Path) -> str:
    der = openssl("pkey", "-in", private, "-pubout", "-outform", "DER")
    prefix = signing_check.ED25519_DER_PREFIX
    if not der.startswith(prefix) or len(der) != len(prefix) + 32:
        raise SigningError(f"{private} is not an Ed25519 private key")
    return der[len(prefix):].hex()


def check(package: Path, raw: bytes) -> dict:
    """Refuse a manifest nobody should sign, before the private key is opened."""
    manifest = signing_check.verify_release(package, raw)
    if manifest.get("profile") != "release":
        raise SigningError("only a release-profile package is signed")
    provenance = manifest.get("assembly_provenance")
    if not isinstance(provenance, dict) or provenance.get("clean") is not True:
        raise SigningError("the package was not assembled from a clean checkout")
    if not RELEASE_VERSION.fullmatch(str(manifest.get("release_version"))):
        raise SigningError("release_version is not three dotted numbers")
    return manifest


def embeds(package: Path, manifest: dict, key: str) -> bool:
    """Whether the attested grapt carries `key`, in either hexadecimal case."""
    binary = signing_check.read_regular(package, "grapt", signing_check.MAX_FILE_BYTES)
    if hashlib.sha256(binary).hexdigest() != manifest["binaries"]["grapt"]["sha256"]:
        raise SigningError("grapt changed while it was being checked")
    return re.search(key.encode(), binary, re.IGNORECASE) is not None


def publish(package: Path, signature: bytes, key: str) -> None:
    """Place a verified signature whole, never over an existing name."""
    destination = package / signing_check.SIGNATURE
    with tempfile.NamedTemporaryFile(dir=package, prefix=".release-manifest.") as pending:
        pending.write(signature)
        pending.flush()
        os.fsync(pending.fileno())
        os.chmod(pending.name, 0o644)
        os.link(pending.name, destination)
    try:
        observed = signing_check.linux_release(package, key)
        if observed["state"] != "signed":
            raise SigningError(f"the package changed while it was signed: {observed['detail']}")
    except BaseException:
        destination.unlink(missing_ok=True)
        raise


def sign(package: Path, private: Path) -> str:
    destination = package / signing_check.SIGNATURE
    if destination.exists() or destination.is_symlink():
        raise SigningError(f"{destination} already exists; assemble a fresh package")
    # One read: the bytes checked here are the bytes signed.
    raw = signing_check.read_regular(
        package, signing_check.MANIFEST, signing_check.MAX_MANIFEST_BYTES)
    manifest = check(package, raw)
    private = private.resolve(strict=True)
    key = public_key(private)
    # An unpinned build could not check the update after this one.
    if not embeds(package, manifest, key):
        raise SigningError(
            f"the packaged grapt does not embed {key}; build it with GRAPT_LINUX_RELEASE_KEY={key}")
    with tempfile.TemporaryDirectory(prefix="grapt-release-sign-") as scratch:
        snapshot = Path(scratch) / signing_check.MANIFEST
        signed = Path(scratch) / signing_check.SIGNATURE
        snapshot.write_bytes(raw)
        openssl("pkeyutl", "-sign", "-rawin", "-inkey", private, "-in", snapshot, "-out", signed)
        valid, detail = signing_check.openssl_verify(snapshot, signed, key)
        if not valid:
            raise SigningError(f"the new signature did not verify: {detail}")
        signature = signed.read_bytes()
    publish(package, signature, key)
    return key


def main() -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--key", required=True, type=Path, help="Ed25519 private key, PEM")
    action = parser.add_mutually_exclusive_group(required=True)
    action.add_argument("--package", type=Path, help="assembled Linux package directory")
    action.add_argument("--print-public-key", action="store_true")
    arguments = parser.parse_args()
    if arguments.print_public_key:
        print(public_key(arguments.key.resolve(strict=True)))
    else:
        key = sign(arguments.package.resolve(strict=True), arguments.key)
        print(json.dumps({"signature": signing_check.SIGNATURE, "release_key": key}))
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (SigningError, signing_check.ReleaseTrustError, OSError, ValueError) as error:
        print(f"release signing: {error}", file=sys.stderr)
        raise SystemExit(2) from error
