#!/usr/bin/env python3
"""Tests for ``scripts/isa_mix.py`` (MB-10)."""

from __future__ import annotations

import importlib.util
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "scripts" / "isa_mix.py"
SAMPLE = REPO_ROOT / "scripts" / "tests" / "fixtures" / "sample_isa.s"

_spec = importlib.util.spec_from_file_location("strixd_isa_mix", SCRIPT)
assert _spec is not None and _spec.loader is not None
isa_mix = importlib.util.module_from_spec(_spec)
sys.modules[_spec.name] = isa_mix
_spec.loader.exec_module(isa_mix)


class IsaMixTests(unittest.TestCase):
    def test_parse_kernels_and_categories(self):
        text = SAMPLE.read_text(encoding="utf-8")
        found = isa_mix.kernels(text)
        self.assertEqual(set(found), {"_kernel_alpha", "_kernel_helper"})
        summary = isa_mix.summarize("_kernel_alpha", isa_mix.mix(found["_kernel_alpha"]))
        self.assertEqual(summary["total"], 10)
        labels = {row["label"]: row["count"] for row in summary["categories"]}
        self.assertEqual(labels["matrix (wmma)"], 1)
        self.assertEqual(labels["global load"], 1)
        self.assertEqual(labels["global store"], 1)
        self.assertEqual(labels["lds read"], 1)
        self.assertEqual(labels["lds write"], 1)
        self.assertEqual(labels["waitcnt"], 1)
        self.assertEqual(labels["barrier"], 1)
        self.assertEqual(labels["branch"], 1)
        self.assertIn("v_fma_f32", {row["opcode"] for row in summary["top_opcodes"]})

    def test_scalar_alu_right_shift_and_xor_are_classified(self):
        counts = isa_mix.mix(
            "s_lshr_b64 s0, s1, 32\ns_xor_b32 s2, s3, s4\n"
            "s_waitcnt vmcnt(0)\ns_endpgm\n"
        )
        summary = isa_mix.summarize("kernel", counts)
        labels = {row["label"]: row["count"] for row in summary["categories"]}
        self.assertEqual(labels["salu"], 2)
        self.assertEqual(labels["waitcnt"], 1)
        self.assertEqual(summary["total"], 4)

    def test_listing_path_cannot_escape_cwd(self):
        with tempfile.TemporaryDirectory() as outer:
            root = Path(outer)
            cwd = root / "work"
            cwd.mkdir()
            (root / "outside.s").write_text("", encoding="utf-8")
            result = subprocess.run(
                [sys.executable, str(SCRIPT), "../outside.s"],
                cwd=cwd,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(result.returncode, 2)
            self.assertIn("escapes current directory", result.stderr)

    def test_cli_listing_filter_and_json(self):
        listing = subprocess.run(
            [sys.executable, str(SCRIPT), str(SAMPLE)],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(listing.returncode, 0, listing.stderr)
        self.assertIn("_kernel_alpha", listing.stdout)
        report = subprocess.run(
            [sys.executable, str(SCRIPT), str(SAMPLE), "_kernel_alpha", "--json"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(report.returncode, 0, report.stderr)
        payload = json.loads(report.stdout)
        self.assertEqual(payload[0]["kernel"], "_kernel_alpha")
        missing = subprocess.run(
            [sys.executable, str(SCRIPT), str(SAMPLE), "nope"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(missing.returncode, 1)
        self.assertIn("no kernel matching", missing.stdout)
        no_kernels = subprocess.run(
            [sys.executable, str(SCRIPT), "/dev/null"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(no_kernels.returncode, 1)
        self.assertIn("no kernels found", no_kernels.stdout)


if __name__ == "__main__":
    unittest.main()
