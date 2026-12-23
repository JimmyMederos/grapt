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
import json
from pathlib import Path
import re
import subprocess
import sys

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


def sign(package: Path, private: Path) -> str:
    manifest_path = package / signing_check.MANIFEST
    manifest = json.loads(manifest_path.read_bytes())
    if manifest.get("target") != signing_check.LINUX_TARGET:
        raise SigningError(f"only a {signing_check.LINUX_TARGET} package takes this signature")
    if not RELEASE_VERSION.fullmatch(str(manifest.get("release_version"))):
        raise SigningError("release_version is not three dotted numbers")
    key = public_key(private)
    # An unpinned build could not check the update after this one.
    if key.encode() not in (package / "grapt").read_bytes():
        raise SigningError(
            f"the packaged grapt does not embed {key}; build it with GRAPT_LINUX_RELEASE_KEY={key}")
    guide = signing_check.digest(package / "QUICKSTART.md")[0]
    if manifest.get("guide_sha256") != guide:
        raise SigningError("the manifest does not attest the packaged QUICKSTART.md")
    destination = package / signing_check.SIGNATURE
    if destination.exists():
        raise SigningError(f"{destination} already exists; assemble a fresh package")
    openssl("pkeyutl", "-sign", "-rawin", "-inkey", private,
            "-in", manifest_path, "-out", destination)
    observed = signing_check.check_target(package, signing_check.LINUX_TARGET, release_key=key)
    if not observed["all_signed"]:
        destination.unlink()
        raise SigningError(f"the new signature did not verify: {observed['binaries']}")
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
        print(public_key(arguments.key))
    else:
        key = sign(arguments.package.resolve(strict=True), arguments.key)
        print(json.dumps({"signature": signing_check.SIGNATURE, "release_key": key}))
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (SigningError, OSError, ValueError) as error:
        print(f"release signing: {error}", file=sys.stderr)
        raise SystemExit(2) from error
