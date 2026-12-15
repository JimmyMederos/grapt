import sys
from pathlib import Path
import unittest

import gate_plan


def package(name, dependencies=()):
    return {
        "id": name,
        "name": name,
        "manifest_path": f"/repo/crates/{name}/Cargo.toml",
        "dependencies": [{"name": dep} for dep in dependencies],
    }


class GatePlanTests(unittest.TestCase):
    def test_poison_inventory_check_runs_in_every_local_gate_mode(self):
        packages = [package("grapt-types"), package("grapt-product", ["grapt-types"])]
        expected = [sys.executable, "scripts/build/poison_inventory.py", "--check"]
        for mode, kwargs in (
            ("affected", {"base": "deadbeef"}),
            ("full", {"base": "deadbeef"}),
            ("affected", {"staging": True, "base": "deadbeef"}),
            ("full", {"nightly": True, "base": "deadbeef"}),
            ("affected", {}),
        ):
            with self.subTest(mode=mode, kwargs=kwargs):
                planned = gate_plan.commands(
                    mode, packages, {"crates/grapt-product/src/lib.rs"}, Path("/repo"), **kwargs
                )
                self.assertIn(expected, planned)

    def test_poison_inventory_check_uses_provided_python_and_skips_composition(self):
        packages = [package("grapt-types")]
        planned = gate_plan.commands(
            "affected", packages, {"docs/README.md"}, Path("/repo"), python="python-fixture"
        )
        self.assertIn(["python-fixture", "scripts/build/poison_inventory.py", "--check"], planned)
        composition = gate_plan.commands(
            "composition", packages, {"crates/grapt-types/src/lib.rs"}, Path("/repo")
        )
        self.assertFalse(any("poison_inventory.py" in cmd for cmd in composition))


if __name__ == "__main__":
    unittest.main()
