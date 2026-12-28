#!/usr/bin/env python3
"""Tests for ``scripts/check-notices.py`` (MB-10)."""

from __future__ import annotations

import importlib.util
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "scripts" / "check-notices.py"

_spec = importlib.util.spec_from_file_location("check_notices", SCRIPT)
assert _spec is not None and _spec.loader is not None
check_notices = importlib.util.module_from_spec(_spec)
sys.modules[_spec.name] = check_notices
_spec.loader.exec_module(check_notices)

COMMIT = check_notices.PINNED_MBUFO_COMMIT
DENY = """[advisories]\nversion = 2\n[licenses]\nversion = 2\n[bans]\nversion = 2\n[sources]\nversion = 2\n"""


def notice_content(files: list[str], *, license_cell: str = "MIT") -> str:
    file_cell = ", ".join(f"`{path}`" for path in files)
    return (
        "# Third-Party Notices\n\n"
        "## MBufo (Gufo fork)\n\n"
        "MIT License\n\n"
        "Copyright (c) 2026 gufo contributors\n\n"
        "Permission is hereby granted, free of charge, to any person obtaining a copy\n"
        'of this software and associated documentation files (the "Software"), to deal\n'
        "in the Software without restriction, including without limitation the rights\n"
        "to use, copy, modify, merge, publish, distribute, sublicense, and/or sell\n"
        "copies of the Software, and to permit persons to whom the Software is\n"
        "furnished to do so, subject to the following conditions:\n\n"
        "The above copyright notice and this permission notice shall be included in all\n"
        "copies or substantial portions of the Software.\n\n"
        'THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR\n'
        "IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,\n"
        "FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE\n"
        "AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER\n"
        "LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,\n"
        "OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE\n"
        "SOFTWARE.\n\n"
        "| Component | License | Source | Adapted files |\n"
        "| --- | --- | --- | --- |\n"
        f"| MBufo (Gufo fork) | {license_cell} | "
        f"https://github.com/dardeaw/MBufo commit `{COMMIT}` | {file_cell} |\n"
    )


class NoticeGuardTests(unittest.TestCase):
    def _fixture(self, files: dict[str, str]) -> Path:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        for rel, content in files.items():
            path = root / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content, encoding="utf-8")
        return root

    def test_valid_fixture_passes(self):
        root = self._fixture(
            {
                "LICENSE": (
                    "Apache License\nVersion 2.0, January 2004\n"
                    "TERMS AND CONDITIONS FOR USE, REPRODUCTION, AND DISTRIBUTION\n"
                    "END OF TERMS AND CONDITIONS\n"
                ),
                "THIRD_PARTY_NOTICES.md": notice_content(["scripts/adapted.py"]),
                "scripts/adapted.py": '#!/usr/bin/env python3\n"""Adapted from MBufo tools/x.py."""\n',
                "deny.toml": DENY,
            }
        )
        count, errors = check_notices.check_notices(root)
        self.assertEqual(errors, [])
        self.assertEqual(count, 1)

    def test_unlisted_adapted_file_fails(self):
        root = self._fixture(
            {
                "THIRD_PARTY_NOTICES.md": notice_content([]),
                "scripts/adapted.py": "# Adapted from MBufo\n",
                "deny.toml": DENY,
            }
        )
        _count, errors = check_notices.check_notices(root)
        self.assertTrue(
            any("not listed" in error and "scripts/adapted.py" in error for error in errors),
            errors,
        )

    def test_missing_license_or_commit_fails(self):
        content = notice_content(["scripts/adapted.py"]).replace("MIT License", "Other")
        root = self._fixture(
            {
                "THIRD_PARTY_NOTICES.md": content,
                "scripts/adapted.py": "# Adapted from MBufo\n",
                "deny.toml": DENY,
            }
        )
        _count, errors = check_notices.check_notices(root)
        self.assertTrue(any("MIT" in error for error in errors), errors)

    def test_table_starting_on_first_line_keeps_rows(self):
        content = (
            "| Component | License | Source | Adapted files |\n"
            "| --- | --- | --- | --- |\n"
            f"| MBufo (Gufo fork) | MIT | commit `{COMMIT}` | `scripts/adapted.py` |\n"
        )
        headers, rows = check_notices.parse_notice_table(content)
        self.assertIn("Component", headers)
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0]["Component"], "MBufo (Gufo fork)")

    def test_truncated_mit_body_fails(self):
        content = notice_content(["scripts/adapted.py"]).replace(
            "OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE\n"
            "SOFTWARE.\n",
            "",
        )
        root = self._fixture(
            {
                "THIRD_PARTY_NOTICES.md": content,
                "scripts/adapted.py": "# Adapted from MBufo\n",
                "deny.toml": DENY,
            }
        )
        _count, errors = check_notices.check_notices(root)
        self.assertTrue(
            any("missing full MIT license text" in error for error in errors), errors
        )

    def test_missing_deny_section_and_listed_missing_file_fail(self):
        root = self._fixture(
            {
                "THIRD_PARTY_NOTICES.md": notice_content(["scripts/gone.py"]),
                "deny.toml": "[advisories]\nversion = 2\n",
            }
        )
        _count, errors = check_notices.check_notices(root)
        self.assertTrue(any("does not exist" in error for error in errors), errors)
        self.assertTrue(any("[licenses]" in error for error in errors), errors)

    def test_missing_root_license_fails(self):
        root = self._fixture(
            {
                "THIRD_PARTY_NOTICES.md": notice_content(["scripts/adapted.py"]),
                "scripts/adapted.py": "# Adapted from MBufo\n",
                "deny.toml": DENY,
            }
        )
        _count, errors = check_notices.check_notices(root)
        self.assertTrue(any("LICENSE" in error for error in errors), errors)

    def test_real_repository_passes_cli(self):
        result = subprocess.run(
            [sys.executable, str(SCRIPT), "--root", str(REPO_ROOT)],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("[check-notices] OK", result.stdout)


if __name__ == "__main__":
    unittest.main()
