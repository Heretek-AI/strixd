#!/usr/bin/env python3
"""Tests for MB-10 guard wiring in ``.github/workflows/ci.yml``."""

from __future__ import annotations

import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
CI = REPO_ROOT / ".github" / "workflows" / "ci.yml"


class CiGuardWiringTests(unittest.TestCase):
    def test_release_policy_job_runs_docs_ratchet_benchmark_guards(self):
        text = CI.read_text(encoding="utf-8")
        start = text.index("\n  release-policy:\n")
        end = text.index("\n  drift:\n", start)
        job = text[start:end]
        for command in (
            "python3 -m unittest discover -s scripts/tests",
            "python3 scripts/check-docs.py",
            "python3 scripts/check-notices.py",
            "python3 scripts/ratchet-audit.py --check",
            "python3 scripts/bench-report.py render --check",
            "python3 scripts/check-pr-title.py --title-env PR_TITLE",
        ):
            self.assertIn(command, job)
        # PR title is passed through env, never interpolated into a run block.
        title_lines = [
            line.strip()
            for line in job.splitlines()
            if "github.event.pull_request.title" in line
        ]
        self.assertEqual(
            title_lines, ["PR_TITLE: ${{ github.event.pull_request.title }}"]
        )
        self.assertIn("types: [opened, synchronize, reopened, edited]", text)
        self.assertIn("if: github.event_name == 'pull_request'", job)

    def test_release_policy_job_runs_modality_surface_gate(self):
        text = CI.read_text(encoding="utf-8")
        start = text.index("\n  release-policy:\n")
        end = text.index("\n  drift:\n", start)
        job = text[start:end]
        self.assertIn("python3 scripts/check-modality-surface.py", job)
        self.assertIn("Modality surface gate", job)
        # The gate must stay blocking (no continue-on-error / if: false).
        step_start = job.index("Modality surface gate")
        step = job[step_start : step_start + 300]
        self.assertNotIn("continue-on-error", step)
        self.assertNotIn("if: false", step)

    def test_guard_scripts_exist_and_have_provenance(self):
        for name in (
            "check-docs.py",
            "check-notices.py",
            "check-pr-title.py",
            "bench-report.py",
            "ratchet-audit.py",
        ):
            path = REPO_ROOT / "scripts" / name
            self.assertTrue(path.is_file(), name)
            head = "\n".join(path.read_text(encoding="utf-8").splitlines()[:20])
            self.assertIn("Adapted from MBufo", head, name)

    def test_modality_gate_script_is_standalone_without_false_attribution(self):
        path = REPO_ROOT / "scripts" / "check-modality-surface.py"
        self.assertTrue(path.is_file())
        head = "\n".join(path.read_text(encoding="utf-8").splitlines()[:30])
        # New strixd-owned code; must not claim MBufo provenance.
        self.assertNotIn("Adapted from MBufo", head)
        self.assertIn("seven-modality surface gate", head)

    def test_live_verify_workflow_wires_hardware_and_conformance_toolkit(self):
        live = REPO_ROOT / ".github" / "workflows" / "live-verify.yml"
        self.assertTrue(live.is_file())
        text = live.read_text(encoding="utf-8")
        for command in (
            "scripts/hw-smoke.py",
            "scripts/verify-conformance.py",
            "scripts/verify-openai-wire.py",
            "scripts/modality-probes.py",
            "scripts/check-modality-surface.py",
        ):
            self.assertIn(command, text)


if __name__ == "__main__":
    unittest.main()
