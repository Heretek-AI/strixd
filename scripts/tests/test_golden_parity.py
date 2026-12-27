#!/usr/bin/env python3
"""Tests for ``scripts/golden-parity.py`` (MB-10)."""

from __future__ import annotations

import copy
import importlib.util
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "scripts" / "golden-parity.py"
EXAMPLE = REPO_ROOT / "scripts" / "tests" / "fixtures" / "golden_parity_example.json"
TODAY = "2026-12-27"

_spec = importlib.util.spec_from_file_location("golden_parity", SCRIPT)
assert _spec is not None and _spec.loader is not None
golden_parity = importlib.util.module_from_spec(_spec)
sys.modules[_spec.name] = golden_parity
_spec.loader.exec_module(golden_parity)


class GoldenParityTests(unittest.TestCase):
    def setUp(self):
        self.data = json.loads(EXAMPLE.read_text(encoding="utf-8"))
        self.today = golden_parity.dt.date.fromisoformat(TODAY)

    def test_example_fixture_passes(self):
        errors, summary = golden_parity.validate_fixture(self.data, self.today)
        self.assertEqual(errors, [])
        self.assertTrue(summary["passed"])
        self.assertEqual(summary["cases"], 2)
        self.assertEqual(summary["divergences"], 1)

    def test_unreviewed_divergence_fails(self):
        broken = copy.deepcopy(self.data)
        broken["reviewed_reasons"] = {}
        errors, _summary = golden_parity.validate_fixture(broken, self.today)
        self.assertTrue(
            any("unreviewed divergence" in error for error in errors), errors
        )

    def test_stale_and_unknown_reason_fail(self):
        broken = copy.deepcopy(self.data)
        broken["reviewed_reasons"]["weather/valid-json"] = {
            "owner": "x",
            "rationale": "stale",
        }
        broken["reviewed_reasons"]["unknown"] = {
            "owner": "x",
            "rationale": "unknown",
        }
        errors, _summary = golden_parity.validate_fixture(broken, self.today)
        joined = "\n".join(errors)
        self.assertIn("stale reason", joined)
        self.assertIn("unknown case id", joined)

    def test_missing_owner_rationale_expired_and_bad_schema_fail(self):
        broken = copy.deepcopy(self.data)
        broken["reviewed_reasons"]["weather/missing-unit"] = {
            "owner": "",
            "rationale": "x",
            "expires": "2026-01-01",
        }
        errors, _summary = golden_parity.validate_fixture(broken, self.today)
        joined = "\n".join(errors)
        self.assertIn("owner must be a non-empty string", joined)
        self.assertIn("expired", joined)
        broken = copy.deepcopy(self.data)
        broken["schema"] = "other"
        errors, _summary = golden_parity.validate_fixture(broken, self.today)
        self.assertTrue(any("schema must be" in error for error in errors), errors)

    def test_non_finite_verdicts_and_non_object_fixture_fail(self):
        data = copy.deepcopy(self.data)
        data["cases"].append(
            {"id": "nonfinite", "reference": 1e400, "candidate": 1e400}
        )
        errors, summary = golden_parity.validate_fixture(data, self.today)
        self.assertTrue(
            any("non-finite JSON value" in error for error in errors), errors
        )
        self.assertFalse(summary["passed"])
        errors, summary = golden_parity.validate_fixture([], self.today)
        self.assertEqual(errors, ["fixture must be a JSON object"])
        self.assertFalse(summary["passed"])
        self.assertEqual(summary["errors"], errors)
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "list.json"
            path.write_text("[]", encoding="utf-8")
            result = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT),
                    "validate",
                    str(path),
                    "--today",
                    TODAY,
                    "--format",
                    "json",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(result.returncode, 1)
            self.assertEqual(
                json.loads(result.stdout)["errors"], ["fixture must be a JSON object"]
            )

    def test_fixture_path_cannot_escape_cwd(self):
        with tempfile.TemporaryDirectory() as outer:
            root = Path(outer)
            cwd = root / "work"
            cwd.mkdir()
            (root / "fixture.json").write_text(
                EXAMPLE.read_text(encoding="utf-8"), encoding="utf-8"
            )
            result = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT),
                    "validate",
                    "../fixture.json",
                    "--today",
                    TODAY,
                ],
                cwd=cwd,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(result.returncode, 1)
            self.assertIn("escapes current directory", result.stderr)

    def test_cli_summary_and_json(self):
        ok = subprocess.run(
            [
                sys.executable,
                str(SCRIPT),
                "validate",
                str(EXAMPLE),
                "--today",
                TODAY,
                "--format",
                "json",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(ok.returncode, 0, ok.stderr)
        self.assertTrue(json.loads(ok.stdout)["passed"])
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "broken.json"
            broken = copy.deepcopy(self.data)
            broken["cases"].append(
                {"id": "new/diverges", "reference": 1, "candidate": 2}
            )
            path.write_text(json.dumps(broken), encoding="utf-8")
            failed = subprocess.run(
                [sys.executable, str(SCRIPT), "validate", str(path), "--today", TODAY],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(failed.returncode, 1)
            self.assertIn("unreviewed divergence", failed.stdout)


if __name__ == "__main__":
    unittest.main()
