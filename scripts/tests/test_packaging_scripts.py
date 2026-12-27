#!/usr/bin/env python3
"""Behavioural tests for packaging lifecycle scripts (PB-12 / F-E-09).

Runs ``packaging/scripts/postremove.sh`` against a temporary root via the
test-only STRIXD_ROOT prefix (production leaves it empty and disables the
host systemctl path), asserting the purge vs remove contract and the
signed-bootstrap APT repository residue cleanup.
"""

from __future__ import annotations

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
POSTREMOVE = REPO_ROOT / "packaging" / "scripts" / "postremove.sh"
FRESH_TEST = REPO_ROOT / "scripts" / "fresh-test.sh"


class PostremovePurgeContractTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        self.files = [
            self.root / "var/lib/strixd/strixd.db",
            self.root / "etc/strixd/config.toml",
            self.root / "etc/apt/sources.list.d/strixd-nightly.list",
            self.root / "etc/apt/keyrings/strixd-nightly.gpg",
        ]
        for path in self.files:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("fixture\n", encoding="utf-8")

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def run_postremove(self, action: str) -> None:
        env = dict(os.environ, STRIXD_ROOT=str(self.root))
        subprocess.run(
            ["sh", str(POSTREMOVE), action],
            check=True,
            env=env,
            capture_output=True,
            text=True,
        )

    def test_purge_removes_state_config_and_bootstrap_apt_repo_files(self) -> None:
        self.run_postremove("purge")
        for path in self.files:
            self.assertFalse(path.exists(), f"purge left residue: {path}")

    def test_remove_keeps_operator_data_and_apt_repo_files(self) -> None:
        self.run_postremove("remove")
        for path in self.files:
            self.assertTrue(path.exists(), f"remove must preserve: {path}")

    def test_fresh_test_watches_bootstrap_apt_repo_files(self) -> None:
        script = FRESH_TEST.read_text(encoding="utf-8")
        for watched in (
            "/etc/apt/sources.list.d/strixd-nightly.list",
            "/etc/apt/keyrings/strixd-nightly.gpg",
        ):
            self.assertIn(watched, script, f"fresh-test residue guard missing {watched}")


if __name__ == "__main__":
    unittest.main()
