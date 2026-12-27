#!/usr/bin/env python3
"""Tests for ``scripts/bench-report.py`` (MB-10).

Covers artifact-backed table rendering, TODO/N/A semantics, deterministic
output, and ``render --check`` drift detection.
"""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "scripts" / "bench-report.py"

MANIFEST = {
    "schema": "strixd.bench-report/1",
    "tables": {
        "single-stream": {
            "description": "Single-stream prefill/decode measurements.",
            "row_header": "Context tokens",
            "row_labels": ["2048", "8192", "32768"],
            "columns": [
                {
                    "key": "prefill_tok_s",
                    "header": "Prefill tok/s",
                    "format": "number",
                    "digits": 1,
                    "better": "higher",
                },
                {
                    "key": "decode_tok_s",
                    "header": "Decode tok/s",
                    "format": "number",
                    "digits": 1,
                    "better": "higher",
                },
                {
                    "key": "gain",
                    "header": "Gain vs prefill",
                    "format": "gain",
                    "source": "decode_tok_s",
                    "against": "prefill_tok_s",
                    "better": "higher",
                },
            ],
        }
    },
}


def artifact(rows, *, table="single-stream"):
    return {
        "artifactType": "strixd-bench-table",
        "schemaVersion": 1,
        "table": table,
        "measuredOn": "2026-12-27",
        "source": {"engine": "llama-cpp", "revision": "test"},
        "server": {"command": ["strixd", "serve"]},
        "notes": [],
        "rows": rows,
    }


class BenchReportTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.manifest_path = self.root / "bench.json"
        self.doc_path = self.root / "BENCHMARKS.md"
        self.artifacts = self.root / "artifacts"
        self.artifacts.mkdir()
        self.manifest_path.write_text(json.dumps(MANIFEST, indent=2), encoding="utf-8")
        self.doc_path.write_text(
            "# Benchmarks\n\n<!-- bench:single-stream -->\nstale\n<!-- /bench -->\n",
            encoding="utf-8",
        )

    def run_script(self, *args, cwd=None):
        return subprocess.run(
            [sys.executable, str(SCRIPT), *args],
            capture_output=True,
            text=True,
            check=False,
            cwd=cwd,
        )

    def render(self, *extra):
        return self.run_script(
            "render",
            "--manifest",
            str(self.manifest_path),
            "--doc",
            str(self.doc_path),
            "--artifacts-dir",
            str(self.artifacts),
            *extra,
        )

    def test_missing_artifact_renders_todo(self):
        result = self.render()
        self.assertEqual(result.returncode, 0, result.stderr)
        text = self.doc_path.read_text(encoding="utf-8")
        self.assertIn("| 2048 | TODO | TODO | TODO |", text)
        self.assertIn("no artifact", result.stdout)

    def test_artifact_values_sd_gain_and_unavailable(self):
        (self.artifacts / "single-stream.json").write_text(
            json.dumps(
                artifact(
                    {
                        "2048": {
                            "prefill_tok_s": 1200.0,
                            "prefill_tok_s_sd": 12.5,
                            "decode_tok_s": 600.0,
                        },
                        "8192": {"unavailable": ["decode_tok_s"], "prefill_tok_s": 900.0},
                        "32768": {"unavailable": True},
                    }
                )
            ),
            encoding="utf-8",
        )
        result = self.render()
        self.assertEqual(result.returncode, 0, result.stderr)
        text = self.doc_path.read_text(encoding="utf-8")
        self.assertIn("| 2048 | 1200.0 ± 12.5 | 600.0 | -50.0% |", text)
        self.assertIn("| 8192 | 900.0 | N/A | N/A |", text)
        self.assertIn("| 32768 | N/A | N/A | N/A |", text)
        self.assertIn("artifact present", result.stdout)

    def test_render_is_deterministic_and_check_gates_drift(self):
        (self.artifacts / "single-stream.json").write_text(
            json.dumps(artifact({"2048": {"prefill_tok_s": 10.0, "decode_tok_s": 5.0}})),
            encoding="utf-8",
        )
        self.assertEqual(self.render().returncode, 0)
        first = self.doc_path.read_bytes()
        self.assertEqual(self.render().returncode, 0)
        self.assertEqual(self.doc_path.read_bytes(), first)
        check = self.render("--check")
        self.assertEqual(check.returncode, 0, check.stdout + check.stderr)
        self.assertIn("up to date", check.stdout)

        # Hand-edited cell must fail --check and stay untouched.
        edited = first.decode("utf-8").replace("| 10.0 |", "| 99.0 |")
        self.doc_path.write_text(edited, encoding="utf-8")
        check = self.render("--check")
        self.assertEqual(check.returncode, 1)
        self.assertIn("out of date", check.stdout)
        self.assertEqual(self.doc_path.read_text(encoding="utf-8"), edited)

    def test_invalid_artifact_and_unknown_table_fail(self):
        (self.artifacts / "single-stream.json").write_text(
            json.dumps(artifact({"9999": {"prefill_tok_s": 1.0}})), encoding="utf-8"
        )
        result = self.render()
        self.assertEqual(result.returncode, 1)
        self.assertIn("not declared", result.stderr)
        (self.artifacts / "single-stream.json").unlink()
        unknown = self.render("--table", "nope")
        self.assertEqual(unknown.returncode, 1)
        self.assertIn("unknown table", unknown.stderr)

    def test_unbalanced_markers_fail(self):
        self.doc_path.write_text(
            "# Benchmarks\n\n<!-- bench:single-stream -->\nstale\n", encoding="utf-8"
        )
        result = self.render()
        self.assertEqual(result.returncode, 1)
        self.assertIn("unbalanced", result.stderr)

    def test_negative_sd_is_rejected_and_degenerate_gain_is_todo(self):
        (self.artifacts / "single-stream.json").write_text(
            json.dumps(
                artifact(
                    {
                        "2048": {
                            "prefill_tok_s": 10.0,
                            "prefill_tok_s_sd": -1.0,
                            "decode_tok_s": 5.0,
                        }
                    }
                )
            ),
            encoding="utf-8",
        )
        negative = self.render()
        self.assertEqual(negative.returncode, 1)
        self.assertIn("non-negative finite number", negative.stderr)
        (self.artifacts / "single-stream.json").write_text(
            json.dumps(
                artifact(
                    {
                        "2048": {
                            "prefill_tok_s": 100.0,
                            "decode_tok_s": 0.0,
                        }
                    }
                )
            ),
            encoding="utf-8",
        )
        result = self.render()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("| 2048 | 100.0 | 0.0 | -100.0% |", self.doc_path.read_text(encoding="utf-8"))

    def test_check_fails_when_table_marker_is_missing(self):
        self.doc_path.write_text("# Benchmarks\n\nNo table markers here.\n", encoding="utf-8")
        result = self.render("--check")
        self.assertEqual(result.returncode, 1)
        self.assertIn("missing marker", result.stdout)

    def test_relative_paths_cannot_escape_cwd(self):
        with tempfile.TemporaryDirectory() as outer:
            root = Path(outer)
            cwd = root / "work"
            cwd.mkdir()
            (root / "outside.json").write_text(
                json.dumps(MANIFEST), encoding="utf-8"
            )
            result = self.run_script(
                "render", "--manifest", "../outside.json", cwd=cwd
            )
            self.assertEqual(result.returncode, 1)
            self.assertIn("escapes current directory", result.stderr)

    def test_tables_cli_and_real_repo_check(self):
        listing = self.run_script(
            "tables",
            "--manifest",
            str(REPO_ROOT / "docs" / "benchmarks" / "bench.json"),
            "--json",
        )
        self.assertEqual(listing.returncode, 0, listing.stderr)
        self.assertIn("single-stream", json.loads(listing.stdout))
        real = self.run_script(
            "render",
            "--manifest",
            str(REPO_ROOT / "docs" / "benchmarks" / "bench.json"),
            "--doc",
            str(REPO_ROOT / "docs" / "BENCHMARKS.md"),
            "--check",
        )
        self.assertEqual(real.returncode, 0, real.stdout + real.stderr)


if __name__ == "__main__":
    unittest.main()
