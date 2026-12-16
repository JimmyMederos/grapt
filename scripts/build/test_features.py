"""Explicit acceptance features; production builds keep their ordinary defaults."""

FEATURES = {
    "grapt-cli": ("loopback-testkit",),
    "grapt-client": ("loopback-testkit",),
    "grapt-connections": ("loopback-testkit",),
    "grapt-engine": ("testkit",),
    "grapt-extensions": ("loopback-provider-testkit", "testkit"),
    "grapt-login": ("loopback-testkit",),
    "grapt-mcp": ("loopback-testkit", "testkit"),
    "grapt-plugin": ("loopback-testkit",),
    "grapt-product": ("checkpoint-fixture", "frozen-fixture", "handover-crash-fixture",
                       "loopback-provider-testkit"),
    "grapt-provider": ("deterministic-testkit", "frozen-fixture", "loopback-testkit"),
    "grapt-release": ("frozen-fixture",),
    "grapt-runtime": ("loopback-testkit",),
    "grapt-service": ("frozen-fixture",),
    "grapt-session": ("frozen-fixture", "subagent"),
    "grapt-store": ("forms",),
    "grapt-tools": ("codemode", "toolchain", "web"),
}


def arguments(packages=None):
    selected = FEATURES if packages is None else set(packages)
    features = [f"{package}/{feature}" for package in sorted(selected)
                for feature in FEATURES.get(package, ())]
    return ["--features", ",".join(features)] if features else []


def ordinary_commands(packages=None):
    """Keep the two handover tests excluded by the crash-fixture feature."""
    if packages is not None and "grapt-product" not in packages:
        return []
    return [["cargo", "test", "--locked", "-p", "grapt-product",
             "--test", "handover_journey", "ordinary_binary_ignores_the_fixture",
             "--no-fail-fast", "--", "--test-threads=4"]]
