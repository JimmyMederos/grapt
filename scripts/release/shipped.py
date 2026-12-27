"""The SHIPPED SET: which binaries a release package contains, and what each is.

## Why this is one file instead of two lists

The builder decides what to compile and the packager decides what to accept. If
those two answers live in two places they can disagree, and the way they
disagree is silent: a builder that stops producing a binary simply produces
four, and a packager that only checks "is every packaged binary accounted for by
a build command" packages four and says nothing. Every field it emits is true.
The package is just missing something, which is the one defect a provenance
record built entirely out of true statements cannot catch.

So the set is declared ONCE, here, and both sides read it. The builder compiles
exactly this; the packager requires exactly this, refusing a missing entry and
an unexpected extra with equal force.

## Where the membership came from

Enumerated from `cargo metadata --no-deps`, not from a grep for `[[bin]]`. A
grep finds only explicit declarations and silently misses every auto-bin.

Development tools are deliberately EXCLUDED
and named here rather than omitted, so that "not shipped" is a recorded decision and not
an oversight that looks identical to one.

## Why roles are here and not only in prose

An operator recovering a failed activation reads the manifest, not this file's
docstring. Carrying each binary's role and disclosure beside its name makes
that distinction travel with the artifact.
"""

from __future__ import annotations

#: Produced binary -> its declaration. `package` and `bin` are the cargo
#: coordinates; `role` and `disclosure` are what the manifest and the operator
#: recipe must say about it.
SHIPPED: dict[str, dict[str, str]] = {
    "grapt": {
        "package": "grapt-app",
        "bin": "grapt",
        "role": "cli",
        "disclosure": (
            "the command line, ACP client, terminal interface and service in one "
            "executable; installed copies named grapt-server and secode-server "
            "run it as the product server"
        ),
    },
    "grapt-migrate": {
        "package": "grapt-release",
        "bin": "grapt-migrate",
        "role": "migration-operator",
        "disclosure": (
            "the migration and rollback operator. REQUIRED as a delivered "
            "artifact: the situation it exists for is a failed activation on an "
            "operator's machine, where there is a broken install and a backup "
            "but no Rust toolchain, no workspace and no target directory. A "
            "rollback reachable only through `cargo run` inside a checkout is a "
            "developer convenience spelled like a recovery path"
        ),
    },
}

#: Binaries that exist in the workspace and are deliberately NOT shipped, with
#: the reason. Named rather than omitted: an excluded artifact and a forgotten
#: one look identical in a list that only carries what is included.
EXCLUDED: dict[str, str] = {
    "cache-usage-benchmark": "a measurement tool, not a product artifact",
    "grapt-cli": "the standalone command line, a development and test binary; grapt replaces it",
    "grapt-server": (
        "the standalone product server, a development and test binary; installed "
        "versions provide the name as a copy of grapt"
    ),
    "grapt-tui": "the standalone terminal frontend, a development and test binary; grapt embeds it",
    "grapt-tui-driver": "a PTY acceptance driver, not a product artifact",
}


def cargo_coordinates() -> dict[str, tuple[str, str]]:
    """`{binary: (package, bin)}` — what the builder compiles."""
    return {name: (entry["package"], entry["bin"]) for name, entry in SHIPPED.items()}


#: Executable suffix per target. A Windows cross-build produces `.exe` names,
#: and the shipped set is the same set either way -- so the suffix is applied
#: HERE, at the one place that knows the membership, rather than being stripped
#: and re-added by every consumer that compares two lists.
SUFFIX: dict[str, str] = {
    "aarch64-apple-darwin": "",
    "x86_64-unknown-linux-gnu": "",
    "x86_64-pc-windows-msvc": ".exe",
}


def suffix_for(target: str) -> str:
    """The executable suffix for `target`, refusing an unknown one.

    Defaulting an unknown target to "" would silently produce a Linux-shaped
    expectation for a target nobody declared, and the failure would surface as a
    missing binary rather than as the unknown target it is.
    """
    if target not in SUFFIX:
        raise KeyError(
            f"no executable suffix is declared for target {target!r}; "
            f"declared targets are {sorted(SUFFIX)}"
        )
    return SUFFIX[target]


def names(suffix: str = "") -> list[str]:
    return sorted(f"{name}{suffix}" for name in SHIPPED)


def roles(suffix: str = "") -> dict[str, dict[str, str]]:
    """`{binary: {role, disclosure}}` — what the manifest must say."""
    return {
        f"{name}{suffix}": {"role": entry["role"], "disclosure": entry["disclosure"]}
        for name, entry in SHIPPED.items()
    }
