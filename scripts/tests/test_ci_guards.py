#!/usr/bin/env python3
"""Tests for MB-10 guard wiring in ``.github/workflows/ci.yml``."""

from __future__ import annotations

import json
import re
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
CI = REPO_ROOT / ".github" / "workflows" / "ci.yml"
WORKFLOWS = REPO_ROOT / ".github" / "workflows"
RUST_TOOLCHAIN = REPO_ROOT / "rust-toolchain.toml"
WEB_PACKAGE = REPO_ROOT / "web" / "package.json"
WEB_LOCK = REPO_ROOT / "web" / "bun.lock"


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

    def test_rust_toolchain_is_pinned_exactly_across_workflows(self):
        self.assertTrue(RUST_TOOLCHAIN.is_file(), "rust-toolchain.toml missing")
        toolchain = RUST_TOOLCHAIN.read_text(encoding="utf-8")
        self.assertRegex(toolchain, r'(?m)^channel = "1\.101\.0"$')
        for path in sorted(WORKFLOWS.glob("*.yml")):
            text = path.read_text(encoding="utf-8")
            self.assertNotIn("rustup update stable", text, path.name)
        for name in (
            "ci.yml",
            "release.yml",
            "nightly-coverage.yml",
            "live-verify.yml",
        ):
            text = (WORKFLOWS / name).read_text(encoding="utf-8")
            self.assertIn("rustup toolchain install 1.101.0", text, name)
            self.assertIn("rustup show", text, name)

    def test_bun_install_is_version_and_sha256_pinned(self):
        for path in sorted(WORKFLOWS.glob("*.yml")):
            text = path.read_text(encoding="utf-8")
            self.assertNotIn("bun-download-url", text, path.name)
        for name in ("ci.yml", "release.yml", "nightly-coverage.yml"):
            text = (WORKFLOWS / name).read_text(encoding="utf-8")
            self.assertNotIn("oven-sh/setup-bun", text, name)
            self.assertIn('BUN_VERSION: "1.4.4"', text, name)
            self.assertIn(
                "bf8ccbfb2b0b80159e0f9a6d15c55317add8077534dbc6130a3edb52fccb395c",
                text,
                name,
            )
            self.assertIn(
                "baa6bb36f51d6e58561e02bbea825038a9df454f673d6d776e8bbf86f8c7850e",
                text,
                name,
            )
            self.assertIn("sha256sum -c -", text, name)

    def test_bun_install_uses_frozen_lockfile_and_ignore_scripts(self):
        for path in sorted(WORKFLOWS.glob("*.yml")):
            text = path.read_text(encoding="utf-8")
            for line in text.splitlines():
                if "bun install" not in line:
                    continue
                self.assertIn("--frozen-lockfile", line, f"{path.name}: {line}")
                self.assertIn("--ignore-scripts", line, f"{path.name}: {line}")

    def test_no_unpinned_npx_bunx_tool_installs(self):
        for path in sorted(WORKFLOWS.glob("*.yml")):
            text = path.read_text(encoding="utf-8")
            self.assertNotIn("npx --yes", text, path.name)
            self.assertNotIn("bunx playwright", text, path.name)
        ci = CI.read_text(encoding="utf-8")
        self.assertIn("bun run dead-code", ci)
        self.assertIn("bun run e2e:install", ci)

    def test_web_package_pins_fallow_and_playwright_in_lockfile(self):
        package = json.loads(WEB_PACKAGE.read_text(encoding="utf-8"))
        self.assertEqual(package["devDependencies"].get("fallow"), "3.53.0")
        self.assertEqual(package["devDependencies"].get("@playwright/test"), "1.66.1")
        self.assertEqual(
            package["scripts"].get("dead-code"), "fallow dead-code --no-cache"
        )
        self.assertEqual(
            package["scripts"].get("e2e:install"),
            "playwright install --with-deps chromium",
        )
        lock = WEB_LOCK.read_text(encoding="utf-8")
        self.assertIn("fallow@3.53.0", lock)
        self.assertIn("playwright@1.66.1", lock)

    def test_drift_job_checks_siblings_and_pinned_contracts(self):
        text = CI.read_text(encoding="utf-8")
        start = text.index("\n  drift:\n")
        end = text.index("\n  shellcheck:\n", start)
        job = text[start:end]
        self.assertIn("python3 scripts/check-drift.py --all --ci", job)
        self.assertNotIn("--allow-absent-siblings", job)
        self.assertIn("repository: Heretek-AI/strixd-recipes", job)
        self.assertIn("repository: Heretek-AI/strixd-runners", job)
        drift = (REPO_ROOT / "scripts" / "check-drift.py").read_text(
            encoding="utf-8"
        )
        for pin in (
            "PINNED_GLOSSARY_SHA256",
            "PINNED_RECIPE_SCHEMA_SHA256",
            "PINNED_LINEUP_SCHEMA_SHA256",
            "PINNED_ENGINES",
            "PINNED_TASKS",
        ):
            self.assertIn(pin, drift)
        # Portable layout support for the self-contained sibling copy.
        self.assertIn('"schemas/recipe.schema.json"', drift)
        self.assertIn('"scripts/validate-recipes.py"', drift)

    def test_all_workflow_actions_are_pinned_to_full_sha(self):
        for path in sorted(WORKFLOWS.glob("*.yml")):
            for line in path.read_text(encoding="utf-8").splitlines():
                stripped = line.strip()
                if not stripped.startswith("- uses:") and not stripped.startswith("uses:"):
                    continue
                if "uses: ./" in stripped:
                    continue
                self.assertRegex(
                    stripped,
                    r"uses: [^@\s]+@[0-9a-f]{40}(?:\s+#.*)?$",
                    f"{path.name}: {stripped}",
                )


if __name__ == "__main__":
    unittest.main()
