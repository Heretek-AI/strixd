#!/usr/bin/env python3
"""Unit tests for ``scripts/release-policy.py`` (S-15).

Runnable with ``python3 -m unittest discover -s scripts/tests`` from
the repository root. Covers the grammar table, the rc!=final rule,
older-line / already-current pointer rules, current-line validation,
and the CLI gate spellings.
"""

from __future__ import annotations

import importlib.util
import json
import subprocess
import sys
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "scripts" / "release-policy.py"

_spec = importlib.util.spec_from_file_location("release_policy", SCRIPT)
assert _spec is not None and _spec.loader is not None
release_policy = importlib.util.module_from_spec(_spec)
# Register before exec: dataclasses resolves the defining
# module via sys.modules, which importlib leaves unset for
# manually-loaded modules (fails on Python 3.12 in CI).
sys.modules[_spec.name] = release_policy
_spec.loader.exec_module(release_policy)
ReleasePolicy = release_policy.ReleasePolicy
InvalidTagError = release_policy.InvalidTagError


def run_cli(*args: str) -> subprocess.CompletedProcess:
    return subprocess.run(
        [sys.executable, str(SCRIPT), *args],
        capture_output=True,
        text=True,
        check=False,
    )


class GrammarValidTests(unittest.TestCase):
    def test_stable_minimal(self):
        policy = ReleasePolicy.from_tag("v1.2.3")
        self.assertEqual(policy.channel, "stable")
        self.assertTrue(policy.is_stable)
        self.assertFalse(policy.is_prerelease)
        self.assertEqual(policy.base_version, "1.2.3")
        self.assertEqual(policy.version, "1.2.3")
        self.assertIsNone(policy.prerelease_stage)
        self.assertIsNone(policy.prerelease_seq)

    def test_stable_zero_components(self):
        policy = ReleasePolicy.from_tag("v0.0.0")
        self.assertEqual(policy.base_version, "0.0.0")

    def test_stable_multi_digit_components_compare_numerically(self):
        policy = ReleasePolicy.from_tag("v10.20.30")
        self.assertEqual(policy.base_version, "10.20.30")

    def test_preview_stages(self):
        for tag, stage, seq in (
            ("v1.2.3-rc.1", "rc", 1),
            ("v1.2.3-alpha.0", "alpha", 0),
            ("v1.2.3-beta.12", "beta", 12),
        ):
            with self.subTest(tag=tag):
                policy = ReleasePolicy.from_tag(tag)
                self.assertEqual(policy.channel, "preview")
                self.assertFalse(policy.is_stable)
                self.assertTrue(policy.is_prerelease)
                self.assertEqual(policy.prerelease_stage, stage)
                self.assertEqual(policy.prerelease_seq, seq)
                self.assertEqual(policy.base_version, "1.2.3")
                self.assertEqual(policy.version, tag[1:])


class GrammarInvalidTests(unittest.TestCase):
    INVALID = [
        "v1.2",  # missing patch
        "1.2.3",  # no leading v
        "v01.2.3",  # leading zero in major (semver forbids)
        "v1.02.3",  # leading zero in minor
        "v1.2.03",  # leading zero in patch
        "v1.2.3-rc",  # prerelease without sequence number
        "v1.2.3-rc.01",  # leading zero in sequence number
        "v1.2.3+build",  # build metadata: rejected, never stripped
        "v1.2.3-rc.1+build",  # build metadata on a preview: rejected
        "v1.2.3-dev.1",  # suffix outside the accepted set
        "v1.2.3-nightly.20260101000000",  # nightly tags are not strixd tags
        "v1.2.3.4",  # four components
        "v1.2.x",  # non-numeric component
        "V1.2.3",  # capital V
        "v1.2.3-",  # dangling separator
        "v1.2.3-rc.",  # dangling sequence separator
        "v1.2.3-RC.1",  # stage names are lowercase only
        "",  # empty
        "release-1.2.3",  # prefixed
        "v1.2.3 ",  # trailing whitespace
        "v1٢.3.4",  # non-ASCII (Arabic-Indic) digit: semver is ASCII-only
        "v١.2.3",  # non-ASCII leading digit
        "v1.2.3-rc.١",  # non-ASCII digit in the sequence number
    ]

    def test_invalid_tags_rejected_naming_grammar(self):
        for tag in self.INVALID:
            with self.subTest(tag=tag):
                with self.assertRaises(InvalidTagError) as caught:
                    ReleasePolicy.from_tag(tag)
                message = str(caught.exception)
                self.assertIn("vX.Y.Z", message)
                self.assertIn("(alpha|beta|rc)", message)


class RcIsNotFinalTests(unittest.TestCase):
    def test_rc_does_not_satisfy_stable(self):
        # v1.3.0-rc.1 must never equal or move the stable pointer of
        # the v1.3.0 line, even when the current stable is v1.3.0
        # itself (a backported preview of the current line).
        policy = ReleasePolicy.from_tag("v1.3.0-rc.1", current_stable="v1.3.0")
        self.assertEqual(policy.channel, "preview")
        self.assertFalse(policy.is_stable)
        self.assertEqual(policy.pointer, "preview")
        self.assertFalse(policy.github_latest)


class PointerTests(unittest.TestCase):
    def test_stable_without_current_line_is_eligible(self):
        policy = ReleasePolicy.from_tag("v1.2.3")
        self.assertEqual(policy.pointer, "stable")
        self.assertEqual(policy.pointer_reason, "stable-current-unknown")
        self.assertTrue(policy.github_latest)

    def test_newer_stable_moves_stable_pointer(self):
        policy = ReleasePolicy.from_tag("v1.3.1", current_stable="1.3.0")
        self.assertEqual(policy.pointer, "stable")
        self.assertEqual(policy.pointer_reason, "stable-newer-than-current")
        self.assertTrue(policy.github_latest)
        self.assertEqual(policy.current_stable, "1.3.0")

    def test_older_line_stable_moves_no_pointer(self):
        policy = ReleasePolicy.from_tag("v1.2.4", current_stable="1.3.0")
        self.assertEqual(policy.channel, "stable")
        self.assertTrue(policy.is_stable)
        self.assertFalse(policy.is_prerelease)
        self.assertIsNone(policy.pointer)
        self.assertEqual(policy.pointer_reason, "older-line")
        self.assertFalse(policy.github_latest)

    def test_equal_version_moves_no_pointer_already_current(self):
        # Decision: tag == current line returns pointer=None with
        # reason "already-current" (not an error). The release.yml
        # collision preflight owns the publish/no-publish outcome.
        policy = ReleasePolicy.from_tag("v1.3.0", current_stable="v1.3.0")
        self.assertIsNone(policy.pointer)
        self.assertEqual(policy.pointer_reason, "already-current")
        self.assertFalse(policy.github_latest)

    def test_preview_of_newer_line_moves_preview_pointer_only(self):
        policy = ReleasePolicy.from_tag("v1.4.0-rc.1", current_stable="1.3.0")
        self.assertEqual(policy.pointer, "preview")
        self.assertEqual(policy.pointer_reason, "preview")
        self.assertTrue(policy.is_prerelease)
        self.assertFalse(policy.github_latest)

    def test_preview_pointer_regardless_of_current_line(self):
        policy = ReleasePolicy.from_tag("v1.2.4-rc.1", current_stable="1.3.0")
        self.assertEqual(policy.pointer, "preview")

    def test_version_comparison_is_numeric_not_lexical(self):
        # 1.10.0 > 1.9.9 numerically; lexical comparison would invert.
        policy = ReleasePolicy.from_tag("v1.10.0", current_stable="1.9.9")
        self.assertEqual(policy.pointer, "stable")
        policy = ReleasePolicy.from_tag("v1.9.9", current_stable="1.10.0")
        self.assertIsNone(policy.pointer)
        self.assertEqual(policy.pointer_reason, "older-line")

    def test_schema_floor_matches_store_source_of_truth(self):
        self.assertEqual(release_policy.SCHEMA_FLOOR, 12)
        store = (REPO_ROOT / "crates" / "strixd-store" / "src" / "lib.rs").read_text()
        self.assertIn("pub const fn schema_version() -> u32 {\n    12\n}", store)
        policy = ReleasePolicy.from_tag("v1.2.3")
        self.assertEqual(policy.to_dict()["schema_floor"], 12)


class CurrentStableValidationTests(unittest.TestCase):
    def test_prerelease_current_line_rejected(self):
        with self.assertRaises(InvalidTagError):
            ReleasePolicy.from_tag("v1.2.3", current_stable="v1.3.0-rc.1")

    def test_leading_zero_current_line_rejected(self):
        with self.assertRaises(InvalidTagError):
            ReleasePolicy.from_tag("v1.2.3", current_stable="01.3.0")

    def test_malformed_current_line_rejected(self):
        for bad in ("1.3", "v1.3.0+build", "", "latest"):
            with self.subTest(current_stable=bad):
                with self.assertRaises(InvalidTagError):
                    ReleasePolicy.from_tag("v1.2.3", current_stable=bad)


class CliTests(unittest.TestCase):
    def test_plain_mode_prints_policy_json(self):
        result = run_cli("v1.3.1", "--current-stable", "1.3.0")
        self.assertEqual(result.returncode, 0, result.stderr)
        policy = json.loads(result.stdout)
        self.assertEqual(policy["tag"], "v1.3.1")
        self.assertEqual(policy["channel"], "stable")
        self.assertEqual(policy["pointer"], "stable")
        self.assertEqual(policy["current_stable"], "1.3.0")

    def test_check_mode_accepts_valid_tag(self):
        result = run_cli("--check", "v1.2.3-rc.1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout)["channel"], "preview")

    def test_check_mode_rejects_invalid_tag_with_stderr_reason(self):
        result = run_cli("--check", "v1.2")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("vX.Y.Z", result.stderr)
        self.assertEqual(result.stdout, "")

    def test_huge_digit_tag_is_clean_grammar_error_not_traceback(self):
        # Regression (S-15 review, low): Python's int digit limit
        # raises ValueError on a 5000-digit component; the CLI must
        # surface the grammar reason on stderr (exit 1), never a
        # traceback.
        huge = "v" + "1" * 5000 + ".2.3"
        with self.assertRaises(InvalidTagError):
            ReleasePolicy.from_tag(huge)
        with self.assertRaises(InvalidTagError):
            ReleasePolicy.from_tag("v1.2.3-rc." + "9" * 5000)
        result = run_cli("--check", huge)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("vX.Y.Z", result.stderr)
        self.assertNotIn("Traceback", result.stderr)

    def test_plain_mode_invalid_tag_exits_nonzero_with_reason(self):
        result = run_cli("1.2.3")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("invalid release tag", result.stderr)


if __name__ == "__main__":
    unittest.main()
