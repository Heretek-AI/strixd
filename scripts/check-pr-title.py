#!/usr/bin/env python3
"""Validate Conventional Commit pull request titles for strixd (MB-10).

Adapted from MBufo tools/ci/check-pr-title.py (Copyright (c) 2026 gufo
contributors, MIT License; pinned MBufo commit
235c2736e5a3eb2a1a9e14245f09733e7db81d3b). See
THIRD_PARTY_NOTICES.md for provenance and license terms.

The repository uses squash merges; the pull request title becomes the
retained commit subject and is checked against the Conventional Commit
shape:

    <type>[(optional-scope)][!]: <description>

Release tags remain governed exclusively by ``scripts/release-policy.py``
(``vX.Y.Z`` stable / ``vX.Y.Z-(alpha|beta|rc).N`` preview). The
``release_effect`` field here is an advisory classification of the title
for release notes, not a tag or pointer decision.

Usage:
    python3 scripts/check-pr-title.py 'feat(gateway): add usage export'
    python3 scripts/check-pr-title.py --title-env PR_TITLE
    python3 scripts/check-pr-title.py --json 'fix(store): avoid WAL races'
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
from dataclasses import asdict, dataclass

TYPES = (
    "build",
    "chore",
    "ci",
    "docs",
    "feat",
    "fix",
    "perf",
    "refactor",
    "revert",
    "style",
    "test",
)

RELEASE_EFFECTS = {
    "build": "none",
    "chore": "none",
    "ci": "none",
    "docs": "none",
    "feat": "minor",
    "fix": "patch",
    "perf": "patch",
    "refactor": "none",
    "revert": "determined-by-reverted-change",
    "style": "none",
    "test": "none",
}

TITLE_PATTERN = re.compile(
    r"^(?P<type>"
    + "|".join(TYPES)
    + r")(?:\((?P<scope>[a-z0-9][a-z0-9._/-]*)\))?(?P<breaking>!)?: (?P<description>\S.*)$"
)
EXAMPLE = "feat(gateway): add usage export endpoint"


@dataclass(frozen=True)
class ParsedTitle:
    title: str
    type: str
    scope: str | None
    breaking: bool
    description: str
    release_effect: str


class InvalidTitleError(ValueError):
    """Raised when a pull request title violates the accepted grammar."""


def parse_title(title: str) -> ParsedTitle:
    """Parse *title* or raise :class:`InvalidTitleError` with guidance."""
    if not isinstance(title, str) or not title:
        raise InvalidTitleError("the title must not be empty")
    if "\n" in title or "\r" in title:
        raise InvalidTitleError("the title must be a single line")
    match = TITLE_PATTERN.fullmatch(title)
    if match is None:
        raise InvalidTitleError(
            "expected '<type>(optional-scope)[!]: description' with one of: "
            + ", ".join(TYPES)
        )
    kind = match.group("type")
    scope = match.group("scope")
    breaking = bool(match.group("breaking"))
    description = match.group("description").strip()
    effect = "major" if breaking else RELEASE_EFFECTS[kind]
    return ParsedTitle(
        title=title,
        type=kind,
        scope=scope,
        breaking=breaking,
        description=description,
        release_effect=effect,
    )


def validate(title: str) -> str | None:
    """Return an error message for an invalid title, else None (legacy API)."""
    try:
        parse_title(title)
    except InvalidTitleError as error:
        return str(error)
    return None


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("title", nargs="?", help="pull request title to validate")
    parser.add_argument(
        "--title-env",
        metavar="VAR",
        help="read the title from environment variable VAR instead of argv",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="emit the parsed title classification as JSON",
    )
    args = parser.parse_args(argv)

    if args.title_env is not None:
        if args.title is not None:
            parser.error("pass either a positional title or --title-env, not both")
        title = os.environ.get(args.title_env)
        if title is None:
            print(f"FAIL: environment variable {args.title_env} is not set")
            return 1
    elif args.title is not None:
        title = args.title
    else:
        parser.error("missing pull request title (or --title-env VAR)")

    try:
        parsed = parse_title(title)
    except InvalidTitleError as error:
        print(f"FAIL: invalid pull request title: {error}")
        print(f"Title: {title!r}")
        print(f"Example: {EXAMPLE}")
        return 1

    if args.json:
        print(json.dumps(asdict(parsed), indent=2, sort_keys=True))
    else:
        scope = f"({parsed.scope})" if parsed.scope else ""
        marker = "!" if parsed.breaking else ""
        print(
            f"PASS: valid pull request title: {parsed.type}{scope}{marker}: "
            f"{parsed.description} [release effect: {parsed.release_effect}]"
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
