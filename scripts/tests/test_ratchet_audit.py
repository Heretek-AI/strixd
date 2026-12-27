#!/usr/bin/env python3
"""Tests for ``scripts/ratchet-audit.py`` (MB-10)."""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "scripts" / "ratchet-audit.py"
TODAY = "2026-12-27"


def write(root: Path, rel: str, content: str) -> None:
    path = root / rel
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")


class RatchetAuditTests(unittest.TestCase):
    def _root(self) -> Path:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        return Path(tmp.name)

    def _policy(self, root: Path, rules: dict) -> Path:
        path = root / "policy.json"
        path.write_text(
            json.dumps({"schema": "strixd.ratchet-policy.v1", "rules": rules}),
            encoding="utf-8",
        )
        return path

    def _run(self, root: Path, policy: Path, *extra):
        return subprocess.run(
            [
                sys.executable,
                str(SCRIPT),
                "--root",
                str(root),
                "--policy",
                str(policy),
                "--today",
                TODAY,
                "--format",
                "json",
                *extra,
            ],
            capture_output=True,
            text=True,
            check=False,
        )

    def test_real_repository_passes(self):
        result = subprocess.run(
            [
                sys.executable,
                str(SCRIPT),
                "--root",
                str(REPO_ROOT),
                "--today",
                TODAY,
                "--check",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("passed=True", result.stdout)

    def test_cap_exceeded_and_uncovered_violation_fail(self):
        root = self._root()
        write(root, "crates/a/src/ok.rs", "fn ok() {}\nfn ok2() {}\n")
        write(root, "crates/a/src/new.rs", "fn x() {}\nfn y() {}\n")
        policy = self._policy(
            root,
            {
                "large_source_files": {
                    "cap": 0,
                    "threshold_lines": 1,
                    "exemptions": [],
                }
            },
        )
        result = self._run(root, policy, "--check")
        self.assertEqual(result.returncode, 1)
        report = json.loads(result.stdout)
        errors = "\n".join(report["errors"])
        self.assertIn("exceeds cap 0", errors)
        self.assertIn("uncovered violation", errors)

    def test_allowlisted_rule_passes_and_expired_exemption_fails(self):
        root = self._root()
        write(root, "crates/a/src/new.rs", "fn x() {}\n")
        allowed_policy = self._policy(
            root,
            {
                "large_source_files": {
                    "cap": 1,
                    "threshold_lines": 1,
                    "exemptions": [
                        {
                            "path": "crates/a/src/new.rs",
                            "reason": "baseline",
                            "owner": "tests",
                            "expires": "2027-01-01",
                        }
                    ],
                }
            },
        )
        result = self._run(root, allowed_policy, "--check")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        report = json.loads(result.stdout)
        self.assertTrue(report["passed"])

        expired_policy = self._policy(
            root,
            {
                "large_source_files": {
                    "cap": 1,
                    "threshold_lines": 1,
                    "exemptions": [
                        {
                            "path": "crates/a/src/new.rs",
                            "reason": "baseline",
                            "owner": "tests",
                            "expires": "2026-01-01",
                        }
                    ],
                }
            },
        )
        expired = self._run(root, expired_policy, "--check")
        self.assertEqual(expired.returncode, 1)
        self.assertIn("expired exemption", json.loads(expired.stdout)["errors"][0])

    def test_env_names_spawn_site_exemption_and_cfg_test_skipped(self):
        root = self._root()
        write(
            root,
            "crates/a/src/lib.rs",
            'fn a() { let _ = std::env::var("STRIXD_ONE"); Command::new("x"); }\n'
            '#[cfg(test)]\nmod tests { fn t() { Command::new("kill"); } }\n',
        )
        write(
            root,
            "crates/b/src/lib.rs",
            'fn b() { let _ = std::env::var("STRIXD_TWO"); }\n',
        )
        policy = self._policy(
            root,
            {
                "strixd_env_names": {"cap": 1, "exemptions": []},
                "process_command_spawn_sites": {
                    "cap": 1,
                    "exemptions": [
                        {
                            "path": "crates/a/src/lib.rs",
                            "max": 1,
                            "reason": "supervisor",
                            "owner": "tests",
                            "expires": "2027-01-01",
                        }
                    ],
                },
            },
        )
        result = self._run(root, policy, "--check")
        self.assertEqual(result.returncode, 1)
        report = json.loads(result.stdout)
        self.assertTrue(
            any("exceeds cap 1" in error and "strixd_env_names" in error
                for error in report["errors"]),
            report["errors"],
        )
        spawn = report["rules"]["process_command_spawn_sites"]
        self.assertEqual(spawn["observed"], 1)
        self.assertEqual(spawn["errors"], [])
        self.assertEqual(spawn["allowed"][0]["id"], "crates/a/src/lib.rs")

    def test_cfg_test_scan_ignores_strings_comments_and_counts_each_site(self):
        root = self._root()
        write(
            root,
            "crates/a/src/lib.rs",
            (
                "fn prod() {\n"
                '    let _ = (Command::new("a").spawn(), Command::new("b").spawn());\n'
                "}\n"
                "#[cfg(test)]\n"
                "mod tests {\n"
                "    fn t() {\n"
                '        let _ = "}";\n'
                "        let _ = '}';\n"
                "        // }\n"
                "        /* { nested /* } */ */\n"
                '        Command::new("kill");\n'
                "    }\n"
                "}\n"
                'fn after() { Command::new("c"); }\n'
            ),
        )
        policy = self._policy(
            root,
            {
                "process_command_spawn_sites": {
                    "cap": 5,
                    "exemptions": [
                        {
                            "path": "crates/a/src/lib.rs",
                            "max": 3,
                            "reason": "test",
                            "owner": "tests",
                            "expires": "2027-01-01",
                        }
                    ],
                }
            },
        )
        result = self._run(root, policy, "--check")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        report = json.loads(result.stdout)
        self.assertEqual(
            report["rules"]["process_command_spawn_sites"]["observed"], 3
        )

    def test_bad_policy_schema_fails(self):
        root = self._root()
        policy = root / "bad.json"
        policy.write_text('{"schema": "nope"}', encoding="utf-8")
        result = self._run(root, policy)
        self.assertEqual(result.returncode, 1)
        self.assertIn("expected schema", result.stderr)

    def test_policy_path_cannot_escape_cwd(self):
        with tempfile.TemporaryDirectory() as outer:
            root = Path(outer)
            cwd = root / "work"
            cwd.mkdir()
            (root / "policy.json").write_text(
                json.dumps(
                    {
                        "schema": "strixd.ratchet-policy.v1",
                        "rules": {"strixd_env_names": {"cap": 0}},
                    }
                ),
                encoding="utf-8",
            )
            result = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT),
                    "--root",
                    str(cwd),
                    "--policy",
                    "../policy.json",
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


if __name__ == "__main__":
    unittest.main()
