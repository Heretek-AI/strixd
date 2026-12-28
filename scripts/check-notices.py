#!/usr/bin/env python3
"""Offline third-party notice and dependency-policy guard for strixd (MB-10).

Adapted from MBufo tools/ci/check-dependencies.py (dependency-inventory
consistency idea; Copyright (c) 2026 gufo contributors, MIT License;
pinned MBufo commit 235c2736e5a3eb2a1a9e14245f09733e7db81d3b). See
THIRD_PARTY_NOTICES.md for provenance and license terms.

This script deliberately does not duplicate ``cargo deny check``
(advisories, bans, licenses, sources) or parse the Cargo dependency
graph. It guards the repository-local documentation contract around
that gate:

1. ``THIRD_PARTY_NOTICES.md`` exists and contains the full MIT text for
   adapted MBufo code plus a Markdown inventory table with the required
   columns and non-empty license/source cells.
2. Required copied-code attribution (the pinned MBufo commit) is present.
3. Every file carrying an ``Adapted from MBufo`` header is listed in the
   notices table, and every listed path exists.
4. A root ``LICENSE`` exists with the Apache-2.0 license text (the
   workspace Cargo license is Apache-2.0 and the packages ship it).
5. ``deny.toml`` still declares the four cargo-deny policy sections
   (``advisories``, ``licenses``, ``bans``, ``sources``) that CI runs.

Usage:
    python3 scripts/check-notices.py [--root PATH]
"""

from __future__ import annotations

import argparse
import os
import re
import sys
from pathlib import Path

REQUIRED_COMPONENT = "MBufo"
PINNED_MBUFO_COMMIT = "235c2736e5a3eb2a1a9e14245f09733e7db81d3b"
REQUIRED_COLUMNS = ("Component", "License", "Source", "Adapted files")
NOTICE_PATH = "THIRD_PARTY_NOTICES.md"
LICENSE_PATH = "LICENSE"
DENY_PATH = "deny.toml"
DENY_SECTIONS = ("advisories", "licenses", "bans", "sources")
CODE_SUFFIXES = {".py", ".sh", ".rs", ".toml", ".json", ".yml", ".yaml"}
EXCLUDE_DIRS = {
    ".git",
    ".scratch",
    ".venv",
    "coverage",
    "dist",
    "node_modules",
    "result",
    "target",
}
ADAPTED_MARKER_RE = re.compile(r"Adapted from MBufo", re.IGNORECASE)
BACKTICK_PATH_RE = re.compile(r"`([^`]+)`")
MIT_LICENSE_TEXT = """MIT License

Copyright (c) 2026 gufo contributors

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE."""


def _normalize_whitespace(text: str) -> str:
    return " ".join(text.split())


def parse_notice_table(content: str) -> tuple[list[str], list[dict[str, str]]]:
    """Parse the first Markdown table into (headers, row dicts)."""
    lines = content.splitlines()
    start = None
    headers: list[str] = []
    rows: list[dict[str, str]] = []
    for index, line in enumerate(lines):
        stripped = line.strip()
        if stripped.startswith("|") and start is None:
            cells = [cell.strip() for cell in stripped.strip("|").split("|")]
            if "Component" in cells and "License" in cells:
                headers = cells
                start = index
            continue
        if start is not None:
            if not stripped.startswith("|"):
                break
            cells = [cell.strip() for cell in stripped.strip("|").split("|")]
            if all(set(cell) <= set("-: ") for cell in cells):
                continue
            if len(cells) != len(headers):
                raise ValueError(
                    f"notice table row has {len(cells)} cells, expected {len(headers)}"
                )
            rows.append(dict(zip(headers, cells)))
    if start is None:
        raise ValueError("no notices table with a Component column found")
    return headers, rows


def listed_paths(rows: list[dict[str, str]]) -> set[str]:
    paths: set[str] = set()
    for row in rows:
        cell = row.get("Adapted files", "")
        for match in BACKTICK_PATH_RE.finditer(cell):
            raw = match.group(1).strip()
            if raw and ("/" in raw or raw.endswith((".py", ".md", ".sh", ".rs"))):
                paths.add(raw)
    return paths


def scan_adapted_files(repo_root: Path) -> set[str]:
    found: set[str] = set()
    for root, dirs, files in os.walk(repo_root):
        dirs[:] = sorted(d for d in dirs if d not in EXCLUDE_DIRS)
        for name in sorted(files):
            path = Path(root) / name
            if path.suffix not in CODE_SUFFIXES:
                continue
            try:
                head = "\n".join(
                    path.read_text(encoding="utf-8", errors="replace").splitlines()[:40]
                )
            except OSError:
                continue
            if ADAPTED_MARKER_RE.search(head):
                found.add(path.relative_to(repo_root).as_posix())
    return found


def check_notices(repo_root: Path) -> tuple[int, list[str]]:
    errors: list[str] = []
    license_file = repo_root / LICENSE_PATH
    if not license_file.is_file():
        errors.append(f"missing required license file: {LICENSE_PATH}")
    else:
        license_text = license_file.read_text(encoding="utf-8")
        if (
            "Apache License" not in license_text
            or "Version 2.0, January 2004" not in license_text
            or "END OF TERMS AND CONDITIONS" not in license_text
        ):
            errors.append(
                f"{LICENSE_PATH}: missing canonical Apache License 2.0 text "
                "(workspace license is Apache-2.0)"
            )
    notice_file = repo_root / NOTICE_PATH
    if not notice_file.is_file():
        return 0, [f"missing required notice file: {NOTICE_PATH}"]
    content = notice_file.read_text(encoding="utf-8")
    if _normalize_whitespace(MIT_LICENSE_TEXT) not in _normalize_whitespace(content):
        errors.append(
            f"{NOTICE_PATH}: missing full MIT license text / MBufo copyright notice"
        )
    if PINNED_MBUFO_COMMIT not in content:
        errors.append(
            f"{NOTICE_PATH}: missing pinned MBufo commit {PINNED_MBUFO_COMMIT}"
        )
    try:
        headers, rows = parse_notice_table(content)
    except ValueError as error:
        return 0, errors + [f"{NOTICE_PATH}: {error}"]
    missing_columns = [
        column for column in REQUIRED_COLUMNS if column not in headers
    ]
    if missing_columns:
        errors.append(
            f"{NOTICE_PATH}: notice table missing column(s): "
            + ", ".join(missing_columns)
        )
    components = [row.get("Component", "") for row in rows]
    if not any(REQUIRED_COMPONENT in component for component in components):
        errors.append(f"{NOTICE_PATH}: missing {REQUIRED_COMPONENT} attribution row")
    for row in rows:
        component = row.get("Component", "?")
        license_value = row.get("License", "").strip()
        source_value = row.get("Source", "").strip()
        if not license_value or license_value.lower() in ("todo", "unknown"):
            errors.append(f"{NOTICE_PATH}: {component}: missing/invalid License")
        if not source_value or source_value.lower() in ("todo", "unknown"):
            errors.append(f"{NOTICE_PATH}: {component}: missing/invalid Source")
        if "MBufo" in component:
            if "MIT" not in license_value:
                errors.append(f"{NOTICE_PATH}: {component}: expected MIT license")
            if PINNED_MBUFO_COMMIT not in source_value:
                errors.append(
                    f"{NOTICE_PATH}: {component}: Source must pin commit "
                    f"{PINNED_MBUFO_COMMIT}"
                )

    paths = listed_paths(rows)
    for rel in sorted(paths):
        if not (repo_root / rel).is_file():
            errors.append(f"{NOTICE_PATH}: listed adapted file does not exist: {rel}")
    adapted = scan_adapted_files(repo_root)
    unlisted = sorted(adapted - paths)
    for rel in unlisted:
        errors.append(
            f"{rel}: contains 'Adapted from MBufo' but is not listed in {NOTICE_PATH}"
        )

    deny_file = repo_root / DENY_PATH
    if not deny_file.is_file():
        errors.append(f"missing {DENY_PATH} (cargo-deny policy gate)")
    else:
        deny_text = deny_file.read_text(encoding="utf-8")
        for section in DENY_SECTIONS:
            if not re.search(rf"^\s*\[{section}\]", deny_text, re.MULTILINE):
                errors.append(f"{DENY_PATH}: missing [{section}] policy section")
    return len(adapted), errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", default=".", help="repository root directory")
    args = parser.parse_args(argv)
    repo_root = Path(args.root).resolve()
    adapted_count, errors = check_notices(repo_root)
    if errors:
        print(f"[check-notices] FAILED: {len(errors)} error(s)")
        for error in errors:
            print(f"  - {error}")
        return 1
    print(
        f"[check-notices] OK: Apache-2.0 LICENSE present, "
        f"{adapted_count} adapted file(s) attributed, "
        f"cargo-deny policy sections present"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
