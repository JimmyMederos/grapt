"""The shipped-set check refuses one bin name built by two packages."""
from pathlib import Path
import sys

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_shipped_set


def package(name: str, *bins: str) -> dict:
    targets = [{"name": bin_name, "kind": ["bin"]} for bin_name in bins]
    targets.append({"name": name.replace("-", "_"), "kind": ["lib"]})
    return {"name": name, "targets": targets}


def test_distinct_bins_map_to_their_packages():
    found = verify_shipped_set.binaries_of(
        [package("app", "grapt"), package("cli", "grapt-cli")]
    )
    assert found == {"grapt": "app", "grapt-cli": "cli"}


def test_one_bin_name_in_two_packages_is_refused_naming_both():
    with pytest.raises(ValueError) as refused:
        verify_shipped_set.binaries_of([package("app", "grapt"), package("cli", "grapt")])
    message = str(refused.value)
    assert "'grapt'" in message
    assert "'app'" in message and "'cli'" in message


def test_main_reports_the_duplicate_and_exits_two(monkeypatch, capsys):
    packages = [package("app", "grapt"), package("cli", "grapt")]
    monkeypatch.setattr(
        verify_shipped_set,
        "workspace_binaries",
        lambda: verify_shipped_set.binaries_of(packages),
    )
    assert verify_shipped_set.main() == 2
    assert "built by both 'app' and 'cli'" in capsys.readouterr().err
