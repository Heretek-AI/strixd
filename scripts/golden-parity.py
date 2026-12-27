#!/usr/bin/env python3
"""Validate reviewed-reason golden parity fixtures (MB-10).

Adapted from MBufo tools/llama_parity/golden.py (golden-verdict join
policy; Copyright (c) 2026 gufo contributors, MIT License; pinned MBufo
commit 235c2736e5a3eb2a1a9e14245f09733e7db81d3b). See
THIRD_PARTY_NOTICES.md for provenance and license terms.

MBufo joins reference and candidate probe verdicts and refuses to emit a
fixture unless every disagreement matches a reviewed reason. This
portable scaffold applies the same policy to a single JSON fixture:

* every case has a unique id and JSON values for ``reference`` and
  ``candidate`` verdicts;
* every disagreement (canonical JSON inequality) must have an entry in
  ``reviewed_reasons`` with non-empty ``owner`` and ``rationale``;
* every reviewed reason must name an existing case, and the case must
  actually disagree (stale allowances fail closed);
* an optional ``expires`` date on a reviewed reason must not be before
  ``--today`` (default UTC today).

Usage:
    python3 scripts/golden-parity.py validate FIXTURE [--today YYYY-MM-DD]
                                                      [--format summary|json]
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import re
import sys
from pathlib import Path
from typing import Any

FIXTURE_SCHEMA = "strixd.golden-parity.v1"
DAY_RE = re.compile(r"^\d{4}-\d{2}-\d{2}$")


class FixtureError(ValueError):
    """Raised for malformed fixture JSON."""


def resolve_fixture_path(raw: str | Path) -> Path:
    """Resolve a fixture path and keep relative arguments inside the cwd."""
    candidate = Path(raw).expanduser()
    if not candidate.is_absolute():
        cwd = Path.cwd().resolve()
        resolved = (cwd / candidate).resolve()
        if not resolved.is_relative_to(cwd):
            raise FixtureError(f"fixture path escapes current directory: {raw!r}")
    else:
        resolved = candidate.resolve()
    if not resolved.is_file():
        raise FixtureError(f"fixture not found: {raw!r}")
    return resolved


def canonical(value: Any) -> str:
    return json.dumps(
        value,
        sort_keys=True,
        separators=(",", ":"),
        ensure_ascii=False,
        allow_nan=False,
    )


def _parse_day(value: Any, what: str, today_errors: list[str]) -> dt.date | None:
    if not isinstance(value, str) or not DAY_RE.fullmatch(value):
        today_errors.append(f"{what}: expires must be YYYY-MM-DD, got {value!r}")
        return None
    try:
        return dt.date.fromisoformat(value)
    except ValueError as error:
        today_errors.append(f"{what}: invalid expires {value!r}: {error}")
        return None


def validate_fixture(
    data: Any, today: dt.date | None = None
) -> tuple[list[str], dict[str, Any]]:
    """Validate *data* and return (errors, summary)."""
    today = today or dt.datetime.now(dt.timezone.utc).date()
    errors: list[str] = []
    if not isinstance(data, dict):
        error = "fixture must be a JSON object"
        return [error], {
            "schema": FIXTURE_SCHEMA,
            "today": today.isoformat(),
            "cases": 0,
            "divergences": 0,
            "reviewed_reasons": 0,
            "passed": False,
            "errors": [error],
        }
    if data.get("schema") != FIXTURE_SCHEMA:
        errors.append(
            f"schema must be {FIXTURE_SCHEMA!r}, got {data.get('schema')!r}"
        )
    generator = data.get("generator")
    if not isinstance(generator, dict) or not generator:
        errors.append("generator must be a non-empty object with provenance")
    else:
        for field in ("name", "revision"):
            value = generator.get(field)
            if not isinstance(value, str) or not value.strip():
                errors.append(f"generator.{field} must be a non-empty string")
    cases = data.get("cases")
    if not isinstance(cases, list) or not cases:
        errors.append("cases must be a non-empty list")
        cases = []
    case_map: dict[str, dict[str, Any]] = {}
    disagreements: set[str] = set()
    for index, case in enumerate(cases):
        where = f"cases[{index}]"
        if not isinstance(case, dict):
            errors.append(f"{where}: expected object")
            continue
        case_id = case.get("id")
        if not isinstance(case_id, str) or not case_id.strip():
            errors.append(f"{where}: id must be a non-empty string")
            continue
        if case_id in case_map:
            errors.append(f"duplicate case id: {case_id!r}")
            continue
        if "reference" not in case or "candidate" not in case:
            errors.append(f"{where} ({case_id}): requires reference and candidate")
            continue
        case_map[case_id] = case
        try:
            reference = canonical(case["reference"])
            candidate = canonical(case["candidate"])
        except ValueError as error:
            errors.append(f"{where} ({case_id}): non-finite JSON value: {error}")
            continue
        if reference != candidate:
            disagreements.add(case_id)

    reasons = data.get("reviewed_reasons", {})
    if not isinstance(reasons, dict):
        errors.append("reviewed_reasons must be an object keyed by case id")
        reasons = {}
    for case_id, reason in sorted(reasons.items()):
        where = f"reviewed_reasons[{case_id!r}]"
        if case_id not in case_map:
            errors.append(f"{where}: names an unknown case id")
            continue
        if case_id not in disagreements:
            errors.append(
                f"{where}: stale reason for a case where reference and candidate agree"
            )
        if not isinstance(reason, dict):
            errors.append(f"{where}: expected object with owner and rationale")
            continue
        for field in ("owner", "rationale"):
            value = reason.get(field)
            if not isinstance(value, str) or not value.strip():
                errors.append(f"{where}: {field} must be a non-empty string")
        if "expires" in reason:
            expires = _parse_day(reason["expires"], where, errors)
            if expires is not None and expires < today:
                errors.append(
                    f"{where}: reviewed reason expired {expires.isoformat()} "
                    f"(today {today.isoformat()})"
                )

    unreviewed = sorted(disagreements - set(reasons))
    for case_id in unreviewed:
        errors.append(f"unreviewed divergence for case {case_id!r}")
    summary = {
        "schema": FIXTURE_SCHEMA,
        "today": today.isoformat(),
        "cases": len(case_map),
        "divergences": len(disagreements),
        "reviewed_reasons": len(reasons),
        "passed": not errors,
        "errors": errors,
    }
    return errors, summary


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=("validate",))
    parser.add_argument("fixture", type=Path, help="golden parity fixture JSON")
    parser.add_argument(
        "--today", default=None, help="date for expiry checks (YYYY-MM-DD; default UTC today)"
    )
    parser.add_argument(
        "--format", choices=("summary", "json"), default="summary"
    )
    args = parser.parse_args(argv)
    try:
        if args.today is not None:
            if not DAY_RE.fullmatch(args.today):
                raise FixtureError("--today must be YYYY-MM-DD")
            today = dt.date.fromisoformat(args.today)
        else:
            today = dt.datetime.now(dt.timezone.utc).date()
        fixture_path = resolve_fixture_path(args.fixture)
        try:
            data = json.loads(fixture_path.read_text(encoding="utf-8"))
        except json.JSONDecodeError as error:
            raise FixtureError(f"{fixture_path}: invalid JSON: {error}") from error
        errors, summary = validate_fixture(data, today)
    except (FixtureError, OSError, ValueError) as error:
        print(f"ERROR: {error}", file=sys.stderr)
        return 1
    if args.format == "json":
        print(json.dumps(summary, indent=2, sort_keys=True))
    else:
        if errors:
            print(f"[golden-parity] FAILED: {len(errors)} error(s)")
            for error in errors:
                print(f"  - {error}")
        else:
            print(
                f"[golden-parity] OK: {summary['cases']} case(s), "
                f"{summary['divergences']} reviewed divergence(s)"
            )
    return 0 if not errors else 1


if __name__ == "__main__":
    raise SystemExit(main())
