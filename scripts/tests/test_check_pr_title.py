#!/usr/bin/env python3
"""Tests for ``scripts/check-pr-title.py`` (MB-10)."""

from __future__ import annotations

import importlib.util
import json
import os
import subprocess
import sys
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "scripts" / "check-pr-title.py"

_spec = importlib.util.spec_from_file_location("check_pr_title", SCRIPT)
assert _spec is not None and _spec.loader is not None
check_pr_title = importlib.util.module_from_spec(_spec)
sys.modules[_spec.name] = check_pr_title
_spec.loader.exec_module(check_pr_title)


class ParseTitleTests(unittest.TestCase):
    def test_valid_types_scopes_breaking(self):
        parsed = check_pr_title.parse_title("feat(gateway): add usage export")
        self.assertEqual(parsed.type, "feat")
        self.assertEqual(parsed.scope, "gateway")
        self.assertFalse(parsed.breaking)
        self.assertEqual(parsed.release_effect, "minor")
        parsed = check_pr_title.parse_title("fix(store): avoid WAL races")
        self.assertEqual(parsed.release_effect, "patch")
        parsed = check_pr_title.parse_title("refactor!: split scheduler")
        self.assertTrue(parsed.breaking)
        self.assertEqual(parsed.release_effect, "major")
        parsed = check_pr_title.parse_title("docs: explain guards")
        self.assertEqual(parsed.release_effect, "none")

    def test_invalid_titles_rejected(self):
        for title in (
            "",
            "Feat(gateway): uppercase type",
            "feature: unknown type",
            "feat(gateway):missing space",
            "feat(Gateway): uppercase scope",
            "feat: multi\nline",
            "feat: ",
            "fix(gateway)! : space before colon",
        ):
            with self.subTest(title=title):
                with self.assertRaises(check_pr_title.InvalidTitleError):
                    check_pr_title.parse_title(title)
                self.assertIsNotNone(check_pr_title.validate(title))

    def test_all_registered_types_parse(self):
        for kind in check_pr_title.TYPES:
            parsed = check_pr_title.parse_title(f"{kind}: description")
            self.assertEqual(parsed.type, kind)
            self.assertEqual(parsed.release_effect, check_pr_title.RELEASE_EFFECTS[kind])


class CliTests(unittest.TestCase):
    def test_cli_pass_json_and_failure(self):
        ok = subprocess.run(
            [sys.executable, str(SCRIPT), "--json", "feat(ci): wire guards"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(ok.returncode, 0, ok.stderr)
        self.assertEqual(json.loads(ok.stdout)["scope"], "ci")
        bad = subprocess.run(
            [sys.executable, str(SCRIPT), "bad title"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(bad.returncode, 1)
        self.assertIn("FAIL", bad.stdout)

    def test_title_from_env_avoids_shell_interpolation(self):
        env = dict(os.environ, PR_TITLE="fix(cli): quote $HOME safely")
        result = subprocess.run(
            [sys.executable, str(SCRIPT), "--title-env", "PR_TITLE"],
            capture_output=True,
            text=True,
            check=False,
            env=env,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        missing = subprocess.run(
            [sys.executable, str(SCRIPT), "--title-env", "MISSING_PR_TITLE"],
            capture_output=True,
            text=True,
            check=False,
            env={k: v for k, v in os.environ.items() if k != "MISSING_PR_TITLE"},
        )
        self.assertEqual(missing.returncode, 1)


if __name__ == "__main__":
    unittest.main()
