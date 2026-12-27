#!/usr/bin/env python3
"""Tests for ``scripts/test-impact.py`` (MB-10, #91 delta)."""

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
SCRIPT = REPO_ROOT / "scripts" / "test-impact.py"
MANIFEST = REPO_ROOT / "scripts" / "tests" / "impact.json"

_spec = importlib.util.spec_from_file_location("strixd_test_impact", SCRIPT)
assert _spec is not None and _spec.loader is not None
impact = importlib.util.module_from_spec(_spec)
sys.modules[_spec.name] = impact
_spec.loader.exec_module(impact)


class ImpactPlannerTests(unittest.TestCase):
    def setUp(self):
        self.manifest = json.loads(MANIFEST.read_text(encoding="utf-8"))

    def test_real_manifest_validates_against_suite_registry(self):
        impact.validate(self.manifest, impact.suite_names())
        with self.assertRaises(impact.ManifestError):
            impact.validate(self.manifest, [*impact.SUITES, "new-suite"])

    def test_docs_only_change_selects_python_guards(self):
        result = impact.plan(self.manifest, ["docs/NOTES.md", "README.md"])
        self.assertEqual(
            [row["suite"] for row in result["selected"]], ["python-scripts"]
        )
        self.assertEqual(result["release_only"], [])
        self.assertTrue(result["obligations"])
        self.assertTrue(result["advisory"])
        self.assertEqual(result["paths"][0]["rules"], ["documentation"])
        glossary = impact.plan(self.manifest, ["GLOSSARY.md"])
        self.assertEqual(glossary["paths"][0]["rules"], ["glossary"])
        self.assertTrue(
            any("check-drift.py --all --ci" in row["check"] for row in glossary["obligations"])
        )

    def test_gateway_change_selects_gateway_and_dependents(self):
        result = impact.plan(
            self.manifest, ["crates/strixd-gateway/src/api.rs"], "pr"
        )
        suites = {row["suite"] for row in result["selected"]}
        self.assertIn("cargo-gateway", suites)
        self.assertIn("cargo-cli", suites)
        self.assertNotIn("web-e2e", suites)  # release suite deferred at pr tier
        self.assertIn("web-e2e", {row["suite"] for row in result["release_only"]})
        gateway = next(row for row in result["selected"] if row["suite"] == "cargo-gateway")
        self.assertEqual(gateway["command"], "cargo test -p strixd-gateway")
        self.assertEqual(gateway["reasons"][0]["rule"], "gateway")

    def test_pr_tier_defers_release_suites_unless_escalated(self):
        full = impact.plan(
            self.manifest, ["crates/strixd-core/src/lib.rs"], "full"
        )
        self.assertIn("cargo-workspace", {row["suite"] for row in full["selected"]})
        pr = impact.plan(self.manifest, ["crates/strixd-core/src/lib.rs"], "pr")
        workspace = next(
            row for row in pr["selected"] if row["suite"] == "cargo-workspace"
        )
        self.assertEqual(workspace["escalated_by"], ["crates/strixd-core/src/lib.rs"])
        pr_other = impact.plan(self.manifest, ["docs/NOTES.md"], "pr")
        self.assertEqual(
            [row["suite"] for row in pr_other["selected"]], ["python-scripts"]
        )
        # A non-escalating path for a release suite defers it.
        self.manifest["suites"]["cargo-workspace"]["escalate"] = []
        # empty escalate is invalid; use a glob that cannot match.
        self.manifest["suites"]["cargo-workspace"]["escalate"] = ["unmatched/**"]
        pr = impact.plan(self.manifest, ["crates/strixd-core/src/lib.rs"], "pr")
        # cargo-workspace was selected via core behavior but deferred by pr tier.
        self.assertIn(
            "cargo-workspace", {row["suite"] for row in pr["release_only"]}
        )
        with self.assertRaises(impact.ManifestError):
            impact.plan(self.manifest, [], "nightly")

    def test_baseline_suites_selected_without_path_rules(self):
        baseline = copy.deepcopy(self.manifest)
        baseline["baseline_suites"] = ["python-scripts"]
        for paths in ([], ["docs/NOTES.md"]):
            result = impact.plan(baseline, paths, "pr")
            self.assertIn(
                "python-scripts", {row["suite"] for row in result["selected"]}
            )
            reason = result["selected"][0]["reasons"][0]
            self.assertEqual(reason["rule"], "baseline")
            self.assertTrue(reason["baseline"])
        release = copy.deepcopy(self.manifest)
        release["baseline_suites"] = ["web-e2e"]
        result = impact.plan(release, [], "pr")
        self.assertEqual(
            [row["suite"] for row in result["release_only"]], ["web-e2e"]
        )

    def test_unknown_path_falls_back_conservatively(self):
        result = impact.plan(self.manifest, ["new/unowned.txt"], "pr")
        self.assertEqual(result["paths"][0]["rules"], ["fallback"])
        self.assertTrue(result["obligations"])
        self.assertTrue(result["selected"])

    def test_multiple_changes_keep_independent_reasons(self):
        result = impact.plan(
            self.manifest,
            ["crates/strixd-runtime/src/scheduler.rs", "crates/strixd-gateway/src/lib.rs"],
        )
        workspace = next(
            row for row in result["selected"] if row["suite"] == "cargo-workspace"
        )
        paths = {reason["path"] for reason in workspace["reasons"]}
        self.assertGreaterEqual(len(paths), 2)

    def test_validation_errors(self):
        bad = copy.deepcopy(self.manifest)
        bad["rules"][0]["affects"] = ["typo"]
        with self.assertRaises(impact.ManifestError):
            impact.validate(bad, impact.suite_names())
        duplicate = copy.deepcopy(self.manifest)
        duplicate["rules"].append(copy.deepcopy(duplicate["rules"][0]))
        with self.assertRaises(impact.ManifestError):
            impact.validate(duplicate, impact.suite_names())
        escalation = copy.deepcopy(self.manifest)
        escalation["suites"]["cargo-gateway"]["escalate"] = ["crates/**"]
        with self.assertRaises(impact.ManifestError):
            impact.validate(escalation, impact.suite_names())
        bad_status = copy.deepcopy(self.manifest)
        bad_status["suites"]["cargo-gateway"]["status"] = "sometimes"
        with self.assertRaises(impact.ManifestError):
            impact.validate(bad_status, impact.suite_names())
        with self.assertRaises(impact.ManifestError):
            impact.plan(self.manifest, ["/absolute/path"])
        with self.assertRaises(impact.ManifestError):
            impact.plan(self.manifest, ["../escape"])

    def test_changed_paths_retains_renames_and_deletes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            def git(*args):
                return subprocess.check_output(
                    ["git", "-C", tmp, *args], stderr=subprocess.DEVNULL
                )

            git("init", "-q")
            git("config", "user.email", "test@example.invalid")
            git("config", "user.name", "Test")
            (root / "old.rs").write_text("old\n", encoding="utf-8")
            (root / "deleted.rs").write_text("deleted\n", encoding="utf-8")
            git("add", "old.rs", "deleted.rs")
            git("commit", "-q", "-m", "initial")
            base = git("rev-parse", "HEAD").decode().strip()
            (root / "old.rs").rename(root / "new.rs")
            (root / "deleted.rs").unlink()
            git("add", "old.rs", "new.rs", "deleted.rs")
            git("commit", "-q", "-m", "rename and delete")
            self.assertEqual(
                set(impact.changed_paths(root, base, "HEAD")),
                {"old.rs", "new.rs", "deleted.rs"},
            )

    def test_cli_json_and_git_diff_mode(self):
        result = subprocess.run(
            [
                sys.executable,
                str(SCRIPT),
                "--manifest",
                str(MANIFEST),
                "crates/strixd-store/src/lib.rs",
                "--tier",
                "pr",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        document = json.loads(result.stdout)
        self.assertEqual(document["schema"], "strixd.impact-plan.v1")
        self.assertTrue(document["advisory"])
        self.assertIn("cargo-store", {row["suite"] for row in document["selected"]})

    def test_cli_rejects_manifest_and_output_path_escape(self):
        with tempfile.TemporaryDirectory() as outer:
            root = Path(outer)
            cwd = root / "work"
            cwd.mkdir()
            (root / "outside.json").write_text(
                json.dumps(self.manifest), encoding="utf-8"
            )
            escaped = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT),
                    "--manifest",
                    "../outside.json",
                    "docs/NOTES.md",
                ],
                cwd=cwd,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(escaped.returncode, 2)
            self.assertIn("escapes current directory", escaped.stderr)
            output = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT),
                    "--manifest",
                    str(MANIFEST),
                    "docs/NOTES.md",
                    "--output",
                    "../out.json",
                ],
                cwd=cwd,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(output.returncode, 2)
            self.assertIn("escapes current directory", output.stderr)
            self.assertFalse((root / "out.json").exists())

    def test_git_revisions_are_resolved_and_option_like_refs_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            with self.assertRaises(impact.ManifestError) as caught:
                impact.changed_paths(root, "--output=evil", "HEAD")
            self.assertIn("invalid git revision", str(caught.exception))
            with self.assertRaises(impact.ManifestError) as caught:
                impact._resolve_commit(root, "bad ref", "head")
            self.assertIn("invalid git revision", str(caught.exception))


if __name__ == "__main__":
    unittest.main()
