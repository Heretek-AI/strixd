#!/usr/bin/env python3
"""Tests for ``scripts/check-docs.py`` (MB-10).

Covers required-file checks, local links, GitHub-style anchors with
duplicate headings, fenced JSON validation/placeholders, and the real
repository passing the guard.
"""

from __future__ import annotations

import importlib.util
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "scripts" / "check-docs.py"

_spec = importlib.util.spec_from_file_location("check_docs", SCRIPT)
assert _spec is not None and _spec.loader is not None
check_docs = importlib.util.module_from_spec(_spec)
sys.modules[_spec.name] = check_docs
_spec.loader.exec_module(check_docs)


class RequiredFilesTests(unittest.TestCase):
    def test_missing_and_empty_required_docs_fail(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "README.md").write_text("", encoding="utf-8")
            errors = check_docs.check_required_files(
                root, ["README.md", "docs/TESTING.md"]
            )
            self.assertTrue(
                any("docs/TESTING.md" in error for error in errors), errors
            )
            self.assertTrue(any("empty" in error for error in errors), errors)

    def test_real_repo_has_required_docs_and_skills(self):
        errors = check_docs.check_required_files(
            REPO_ROOT, check_docs.REQUIRED_DOC_FILES
        )
        self.assertEqual(errors, [])
        errors = check_docs.check_required_files(
            REPO_ROOT, check_docs.REQUIRED_SKILLS
        )
        self.assertEqual(errors, [])


class LinkAndAnchorTests(unittest.TestCase):
    def _check(self, files: dict[str, str]) -> tuple[int, list[str]]:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            md_files = []
            for rel, content in files.items():
                path = root / rel
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(content, encoding="utf-8")
                md_files.append(path)
            return check_docs.check_links_and_anchors(root, sorted(md_files))

    def test_valid_relative_link_and_anchor_pass(self):
        links, errors = self._check(
            {
                "docs/one.md": "# One\n\nSee [Two](two.md#section-two).\n",
                "docs/two.md": "# Two\n\n## Section Two\n",
            }
        )
        self.assertEqual(errors, [])
        self.assertEqual(links, 1)

    def test_broken_file_link_fails(self):
        _links, errors = self._check(
            {"README.md": "See [missing](docs/nope.md).\n"}
        )
        self.assertTrue(any("docs/nope.md" in error for error in errors), errors)

    def test_titled_link_inline_code_and_fence_variants(self):
        links, errors = self._check(
            {
                "README.md": (
                    "# Doc\n\n"
                    "[titled](missing.md \"Title\")\n"
                    "`[code](ignored.md)` and [ok](other.md)\n"
                    "~~~json\n{\"bad\": }\n~~~\n"
                    "```json\n{\"value\": \"```\"}\n```\n"
                    "```json\n{\"url\": \"https://example.com\", \"bad\": }\n```\n"
                    "```json\n{\n  // placeholder\n  \"x\": ...\n}\n```\n"
                ),
                "other.md": "# Other\n",
            }
        )
        self.assertGreaterEqual(links, 2)
        joined = "\n".join(errors)
        self.assertIn("missing.md", joined)
        self.assertNotIn("ignored.md", joined)
        self.assertIn("invalid fenced JSON", joined)
        self.assertEqual(sum(1 for error in errors if "invalid fenced JSON" in error), 2)

    def test_broken_anchor_fails(self):
        _links, errors = self._check(
            {
                "README.md": "See [bad](docs/two.md#no-such-heading).\n",
                "docs/two.md": "# Two\n",
            }
        )
        self.assertTrue(any("no-such-heading" in error for error in errors), errors)

    def test_duplicate_headings_number_like_github(self):
        anchors = check_docs.extract_anchors("# Same\n\n## Same\n\n### Same\n")
        self.assertEqual(anchors, {"same", "same-1", "same-2"})
        links, errors = self._check(
            {
                "README.md": "# Top\n\n[a](#top) [same](#same-1) [code](#code-block)\n\n## Same\n\n## Same\n\n```sh\n## Not a heading\n```\n\n## `code` block\n"
            }
        )
        self.assertEqual(errors, [])
        self.assertGreaterEqual(links, 3)

    def test_links_inside_fenced_code_are_ignored(self):
        _links, errors = self._check(
            {"README.md": "# Doc\n\n```md\n[broken](missing.md)\n```\n"}
        )
        self.assertEqual(errors, [])

    def test_link_escaping_repo_fails(self):
        _links, errors = self._check(
            {"README.md": "See [outside](../outside.md).\n"}
        )
        self.assertTrue(any("escapes repository" in error for error in errors), errors)

    def test_invalid_fenced_json_fails_but_placeholder_skips(self):
        _links, errors = self._check(
            {
                "README.md": (
                    "# Doc\n\n```json\n{\"ok\": true}\n```\n\n"
                    "```json\n{\"bad\": }\n```\n\n"
                    "```json\n{\n  // placeholder\n  \"x\": ...\n}\n```\n"
                )
            }
        )
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("invalid fenced JSON", errors[0])
        json.loads('{"ok": true}')


class RealRepoCliTests(unittest.TestCase):
    def test_cli_passes_on_repository(self):
        result = subprocess.run(
            [sys.executable, str(SCRIPT), "--root", str(REPO_ROOT)],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("[check-docs] OK", result.stdout)


if __name__ == "__main__":
    unittest.main()
