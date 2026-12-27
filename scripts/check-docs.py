#!/usr/bin/env python3
"""Offline documentation integrity guard for strixd (MB-10).

Adapted from MBufo tools/ci/check-docs.py (Copyright (c) 2026 gufo
contributors, MIT License; pinned MBufo commit
235c2736e5a3eb2a1a9e14245f09733e7db81d3b). See
THIRD_PARTY_NOTICES.md for provenance and license terms.

Checks without network access or extra dependencies:

1. Required living documents and agent skills exist.
2. Relative Markdown links resolve to existing repository files.
3. Same-file and cross-file section anchors match GitHub-style
   heading slugs (including duplicate-heading suffixes).
4. Fenced ``json`` code blocks parse as JSON unless they contain an
   explicit placeholder marker (``...``, ``//``, or ``/*``).
5. Required Markdown files are non-empty.

Usage:
    python3 scripts/check-docs.py [--root PATH]
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
from pathlib import Path

REQUIRED_DOC_FILES = [
    "README.md",
    "AGENTS.md",
    "GLOSSARY.md",
    "THIRD_PARTY_NOTICES.md",
    "docs/IMPLEMENTATION_PROMPT.md",
    "docs/NOTES.md",
    "docs/TESTING.md",
    "docs/BENCHMARKS.md",
    "docs/PROFILING.md",
    "docs/REFACTOR-LAYERING.md",
    "docs/STATUS.md",
    "docs/GOLDEN-FIXTURES.md",
    "docs/adr/README.md",
    "docs/benchmarks/README.md",
]

REQUIRED_SKILLS = [
    ".agents/skills/benchmark-and-profile/SKILL.md",
    ".agents/skills/verify-live/SKILL.md",
]

# Generated/dependency trees never scanned for documentation checks.
EXCLUDE_DIRS = {
    ".git",
    ".jj",
    ".direnv",
    ".scratch",
    ".venv",
    "build",
    "Build",
    "coverage",
    "dist",
    "node_modules",
    "playwright-report",
    "result",
    "target",
    "test-results",
}

MD_LINK_RE = re.compile(r"!?\[(?P<label>[^\]]+)\]\((?P<target>[^)\s]+)\)")
MD_HEADING_RE = re.compile(r"^(?P<level>#{1,6})\s+(?P<title>.+)$", re.MULTILINE)
FENCED_BLOCK_RE = re.compile(
    r"```(?P<lang>[A-Za-z0-9_+-]+)?[ \t]*\n(?P<code>.*?)```", re.DOTALL
)
FENCE_RE = re.compile(r" {0,3}(`{3,}|~{3,})")


def slugify_heading(title: str) -> str:
    """Convert a Markdown heading to its GitHub anchor slug."""
    # Drop closing ATX markers, link destinations, HTML tags, and
    # emphasis markers while preserving underscores inside code/words.
    text = re.sub(r"\s+#+\s*$", "", title)
    text = re.sub(r"\[([^\]]+)\]\([^)]+\)", r"\1", text)
    text = re.sub(r"<[^>]+>", "", text)
    pieces = re.split(r"`([^`]*)`", text)
    text = "".join(
        piece
        if index % 2
        else re.sub(r"(?<!\w)[*_]+|[*_]+(?!\w)", "", piece)
        for index, piece in enumerate(pieces)
    )
    slug = re.sub(r"[^\w\- ]", "", text.strip().lower())
    return slug.replace(" ", "-")


def strip_fenced_blocks(content: str) -> str:
    """Blank fenced code blocks while preserving line numbers."""
    lines = content.splitlines()
    fence: str | None = None
    for index, line in enumerate(lines):
        match = FENCE_RE.match(line)
        if fence is None:
            if match:
                marker = match.group(1)
                # Backtick info strings cannot contain backticks.
                if marker[0] == "`" and "`" in line[match.end() :]:
                    continue
                fence = marker
                lines[index] = ""
        else:
            lines[index] = ""
            if (
                match
                and match.group(1)[0] == fence[0]
                and len(match.group(1)) >= len(fence)
                and not line.strip().lstrip(fence[0])
            ):
                fence = None
    return "\n".join(lines)


def extract_anchors(content: str) -> set[str]:
    """Extract heading slug anchors, numbering duplicate headings like GitHub."""
    anchors: set[str] = set()
    seen: dict[str, int] = {}
    for match in MD_HEADING_RE.finditer(strip_fenced_blocks(content)):
        slug = slugify_heading(match.group("title").strip())
        if not slug:
            continue
        base_slug = slug
        count = seen.get(base_slug, 0)
        while slug in anchors:
            count += 1
            slug = f"{base_slug}-{count}"
        seen[base_slug] = count
        anchors.add(slug)
    return anchors


def find_markdown_files(repo_root: Path) -> list[Path]:
    """Find Markdown files under *repo_root* in deterministic order."""
    found: list[Path] = []
    for root, dirs, files in os.walk(repo_root):
        dirs[:] = sorted(
            d for d in dirs if d not in EXCLUDE_DIRS and not d.startswith("build-")
        )
        for name in sorted(files):
            if name.endswith(".md"):
                found.append(Path(root) / name)
    return found


def check_required_files(repo_root: Path, required: list[str]) -> list[str]:
    errors: list[str] = []
    for rel in required:
        target = repo_root / rel
        if not target.is_file():
            errors.append(f"Missing required file: {rel}")
        elif rel.endswith(".md") and not target.read_text(encoding="utf-8").strip():
            errors.append(f"Required documentation file is empty: {rel}")
    return errors


def check_json_blocks(md_file: Path, content: str) -> list[str]:
    """Validate fenced JSON blocks; placeholder blocks with ellipses/comments skip."""
    errors: list[str] = []
    for match in FENCED_BLOCK_RE.finditer(content):
        lang = (match.group("lang") or "").lower()
        if lang != "json":
            continue
        code = match.group("code").strip()
        if "..." in code or "/*" in code or "//" in code:
            continue
        try:
            json.loads(code)
        except json.JSONDecodeError as error:
            line_no = content[: match.start()].count("\n") + 1
            errors.append(
                f"{md_file}:{line_no}: invalid fenced JSON block: {error}"
            )
    return errors


def check_links_and_anchors(
    repo_root: Path, md_files: list[Path]
) -> tuple[int, list[str]]:
    errors: list[str] = []
    total_links = 0
    anchors_cache: dict[Path, set[str]] = {}

    for md_file in md_files:
        try:
            content = md_file.read_text(encoding="utf-8")
        except OSError as error:
            errors.append(f"{md_file}: failed to read: {error}")
            continue
        errors.extend(check_json_blocks(md_file, content))

        # Ignore link-like text inside fenced code blocks.
        lines = strip_fenced_blocks(content).splitlines()
        for line_idx, line in enumerate(lines, start=1):
            for match in MD_LINK_RE.finditer(line):
                target = match.group("target").strip()
                if target.startswith(
                    ("http://", "https://", "mailto:", "file://", "conversation://")
                ):
                    continue
                # Optional Markdown title syntax `(path "Title")`: the
                # regex stops at whitespace, so a bare `target` works.
                total_links += 1
                file_part, _, anchor_part = target.partition("#")
                if file_part:
                    base = repo_root if file_part.startswith("/") else md_file.parent
                    resolved = (base / file_part.lstrip("/")).resolve()
                    try:
                        resolved.relative_to(repo_root.resolve())
                    except ValueError:
                        errors.append(
                            f"{md_file}:{line_idx}: link escapes repository: {file_part!r}"
                        )
                        continue
                    if not resolved.exists():
                        errors.append(
                            f"{md_file}:{line_idx}: broken local link to "
                            f"non-existent file {file_part!r}"
                        )
                        continue
                    anchor_file = resolved
                else:
                    anchor_file = md_file

                if (
                    anchor_part
                    and anchor_file.suffix.lower() == ".md"
                    and anchor_file.exists()
                ):
                    if anchor_file not in anchors_cache:
                        try:
                            anchors_cache[anchor_file] = extract_anchors(
                                anchor_file.read_text(encoding="utf-8")
                            )
                        except OSError:
                            anchors_cache[anchor_file] = set()
                    normalized = anchor_part.lower().strip()
                    if normalized not in anchors_cache[anchor_file]:
                        errors.append(
                            f"{md_file}:{line_idx}: broken anchor "
                            f"#{anchor_part!r} in {anchor_file.name}"
                        )
    return total_links, errors


def check_repo(repo_root: Path) -> tuple[int, int, list[str]]:
    """Return (checked_links, checked_files, errors) for *repo_root*."""
    errors: list[str] = []
    errors.extend(check_required_files(repo_root, REQUIRED_DOC_FILES))
    errors.extend(check_required_files(repo_root, REQUIRED_SKILLS))
    md_files = find_markdown_files(repo_root)
    links, link_errors = check_links_and_anchors(repo_root, md_files)
    errors.extend(link_errors)
    return links, len(md_files), errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--root",
        default=".",
        help="repository root directory (default: current directory)",
    )
    args = parser.parse_args(argv)
    repo_root = Path(args.root).resolve()
    links, files, errors = check_repo(repo_root)
    if errors:
        print(f"[check-docs] FAILED: {len(errors)} error(s) across {files} files")
        for error in errors:
            print(f"  - {error}")
        return 1
    print(
        f"[check-docs] OK: {files} Markdown files, {links} local links/anchors, "
        f"{len(REQUIRED_DOC_FILES)} required documents and "
        f"{len(REQUIRED_SKILLS)} required skills present"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
