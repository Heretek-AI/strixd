#!/usr/bin/env python3
"""Freshness/coherence checker for release gate reports (S-15).

Stdlib only. Exit 0 when the report is fresh and coherent, exit 1
with one ``ERROR:`` line per problem on stderr otherwise. This is
the checker core Hal0 embeds in ``scripts/release-check.sh``
(counts==rows, <=24h freshness, <=5m future skew, fail==0) plus the
named-row rule that closes Hal0's unlimited-skip hole: every
required check name must have its own PASSING row -- a report whose
present rows all pass but which silently omits a required check (or
marks it skipped) fails.

Input contracts (three shapes; see ``docs/NOTES.md`` S-15 for the
mapping rationale):

1. Wrapper shape (primary; what ``release-check.sh --gate-report``
   consumes). Hal0-compatible field names::

       {
         "schema": "strixd.release-gate-report.v1",   # optional;
                                                       # if present must match
         "evaluated_at": "2026-12-21T00:00:00+00:00", # or Hal0-style
                                                       # "generated": <epoch s>
         "summary": {"total": N, "pass": P, "fail": F,
                     "skip": S, "deferred": D, "running": R},
         "rows": [{"name": "cargo-test", "status": "pass"}, ...],
         "required": ["cargo-test", ...]              # optional
       }

   ``summary`` keys ``skip``/``skipped`` are aliases (same bucket);
   omitted status keys count as 0. Allowed row statuses:
   ``pass``, ``fail``, ``running``, ``skip``, ``skipped``,
   ``deferred`` (``skipped`` normalizes to ``skip``).

2. Sibling shape (``strixd.verified-gate.v1``, as defined by
   ``strixd-runners/scripts/validate-gate-report.py`` and emitted by
   ``strixd``'s ``POST /api/v1/benchmarks/gate-report``): required
   fields ``schema``, ``runner_id``, ``result`` (``pass``|``fail``),
   ``sha256`` (64 lowercase hex), ``version`` (non-empty, no
   whitespace), and ``evaluated_at``; optional non-null evidence
   fields ``url`` (https URL), ``hardware``/``metrics`` (non-empty
   objects), plus additive evidence fields (``outcome``, ``lane``,
   ``device``, ``workload``, ``correctness``, ``runner_image_digest``)
   validated for shape when present. That schema has NO
   rows/summary/named-checks concept, so this checker maps it to a
   single synthesized row ``{name: runner_id, status: result}`` --
   plus any named checks found under ``metrics.checks`` or
   ``hardware.checks`` (lists of ``{name, status}``) when present.
   Consequence, deliberately: a sibling-shaped report can only
   satisfy a required-row name equal to its ``runner_id`` (or a name
   present in those ``checks`` lists); it cannot prove other named
   checks. Use the wrapper shape when named rows matter.

3. Hw-smoke shape (``strixd.hw-smoke.v1``, emitted by
   ``scripts/hw-smoke.py``): the wrapper rows/summary shape under
   its own schema name, plus smoke-specific top-level evidence
   fields (``install_ok``/``smoke_ok``/``unload_ok``/``alias``). The
   checker accepts it as a wrapper report: rows/summary are held
   to the same coherence and named-row rules, and the smoke
   booleans must agree with their rows (``install`` row <->
   ``install_ok``, ``load-chat`` row <-> ``smoke_ok``, ``unload``
   row <-> ``unload_ok``) when both are present. Extra top-level
   fields beyond the wrapper contract are ignored.
3b. Wrapper-shaped verification reports: ``strixd.live-gate.v1``
   (``scripts/verify-live.py`` and ``scripts/golden-loop.py``),
   ``strixd.openai-wire.v1`` (``scripts/verify-openai-wire.py``),
   and ``strixd.conformance.v1`` (``scripts/verify-conformance.py``)
   carry the same rows/summary/evaluated_at wrapper contract and are
   accepted without smoke-specific boolean cross-checks.

Rules enforced in both shapes:

* valid JSON object (malformed JSON exits 1);
* ``evaluated_at`` present, RFC 3339 with a UTC offset (or Hal0
  ``generated`` epoch seconds), within 24h before ``--now`` and at
  most 5 minutes after it (clock skew allowance);
* when a ``summary`` is present it must cohere with the rows:
  ``total == len(rows)``, each status count equal, ``total`` equal
  to the sum of the status buckets, no unknown summary keys, and
  counts must be real non-negative integers (JSON booleans rejected);
* fail rows: any ``fail`` row fails the report (fail==0 counted
  from the rows themselves, never trusted from the summary);
* running rows: any ``running`` row fails the report (the gate has
  not finished; a still-running report is not evidence);
* wrapper reports must declare required named checks: a non-empty
  embedded ``required`` list and/or at least one ``--require`` flag;
  an unnamed self-asserted row set (e.g. one arbitrary passed row)
  is rejected;
* named-row pass required: every required name (embedded
  ``required`` list and/or ``--require`` CLI flags, unioned) must
  have at least one row with that name and status ``pass`` -- a
  missing required row fails even when every present row passes,
  and a required row that is skipped/deferred/running/fail fails;
* at least one ``pass`` row overall.

Usage:
    python3 scripts/check-gate-report.py <path> [--require NAME ...]
    python3 scripts/check-gate-report.py -        (read stdin)
    python3 scripts/check-gate-report.py <path> --now 2026-12-21T12:00:00+00:00

``--now`` accepts RFC 3339 or bare epoch seconds (test injection).
``--require`` may be repeated or comma-separated.
"""

from __future__ import annotations

import argparse
import datetime
import json
import re
import sys
from collections import Counter

WRAPPER_SCHEMA = "strixd.release-gate-report.v1"
LIVE_GATE_SCHEMA = "strixd.live-gate.v1"
WIRE_SCHEMA = "strixd.openai-wire.v1"
CONFORMANCE_SCHEMA = "strixd.conformance.v1"
SIBLING_SCHEMA = "strixd.verified-gate.v1"
HW_SMOKE_SCHEMA = "strixd.hw-smoke.v1"
WRAPPER_SHAPED_SCHEMAS = (
    WRAPPER_SCHEMA,
    LIVE_GATE_SCHEMA,
    WIRE_SCHEMA,
    CONFORMANCE_SCHEMA,
)

# Hw-smoke top-level booleans that must agree with their named rows
# (schema 3 above): field name -> row name.
_HW_SMOKE_ROW_FIELDS = {
    "install_ok": "install",
    "smoke_ok": "load-chat",
    "unload_ok": "unload",
}

MAX_AGE = datetime.timedelta(hours=24)
MAX_SKEW = datetime.timedelta(minutes=5)

_SHA256_RE = re.compile(r"[0-9a-f]{64}\Z")
_STATUS_ALIASES = {"skipped": "skip"}
_ROW_STATUSES = {"pass", "fail", "running", "skip", "deferred"}
_SUMMARY_KEYS = {"total", "pass", "fail", "skip", "skipped", "deferred", "running"}
# Bare epoch-seconds spelling (CLI --now values arrive as strings;
# int/float values take the numeric branch in _parse_timestamp).
_EPOCH_RE = re.compile(r"[+-]?[0-9]+(?:\.[0-9]+)?")


def _normalize_status(value: object) -> str | None:
    if not isinstance(value, str):
        return None
    normalized = _STATUS_ALIASES.get(value, value)
    return normalized if normalized in _ROW_STATUSES else None


def _parse_timestamp(value: object) -> datetime.datetime | None:
    """Parse an RFC 3339 timestamp (offset required) or epoch seconds."""
    if isinstance(value, bool):
        return None
    if isinstance(value, (int, float)):
        try:
            return datetime.datetime.fromtimestamp(value, tz=datetime.timezone.utc)
        except (OverflowError, OSError, ValueError):
            return None
    if not isinstance(value, str):
        return None
    candidate = value.strip()
    if _EPOCH_RE.fullmatch(candidate):
        try:
            epoch = float(candidate) if "." in candidate else int(candidate)
            return datetime.datetime.fromtimestamp(epoch, tz=datetime.timezone.utc)
        except (OverflowError, OSError, ValueError):
            return None
    if candidate.endswith(("Z", "z")):
        candidate = candidate[:-1] + "+00:00"
    try:
        parsed = datetime.datetime.fromisoformat(candidate)
    except ValueError:
        return None
    if parsed.tzinfo is None:
        return None
    return parsed


def _evaluated_at(document: dict) -> datetime.datetime | None:
    if "evaluated_at" in document and document["evaluated_at"] is not None:
        return _parse_timestamp(document["evaluated_at"])
    if "generated" in document:
        return _parse_timestamp(document["generated"])
    return None


def _is_count(value: object) -> bool:
    return isinstance(value, int) and not isinstance(value, bool) and value >= 0


def _named_checks(document: dict, errors: list[str]) -> list[dict]:
    """Extract ``metrics.checks``/``hardware.checks`` rows (sibling shape)."""
    rows: list[dict] = []
    for parent_name in ("metrics", "hardware"):
        parent = document.get(parent_name)
        if not isinstance(parent, dict):
            continue
        if "checks" not in parent:
            continue
        checks = parent.get("checks")
        if not isinstance(checks, list):
            errors.append(f"{parent_name}.checks must be a non-null list when present")
            continue
        rows.extend(checks)
    return rows


def _collect_rows(document: dict, errors: list[str]) -> list[dict] | None:
    """Return normalized rows, or None when the shape is unrecognized/invalid.

    Every ``None`` path appends at least one error: ``check_report``
    returns ``errors`` verbatim on ``None``, so an error-free ``None``
    would pass on freshness alone and bypass every row/required check.
    """
    # Dispatch on the explicit sibling schema FIRST. A sibling
    # document carrying wrapper fields (rows/summary) is ambiguous:
    # taking the wrapper path would silently drop the sibling's
    # explicit result (a "fail" could pass on wrapper rows alone),
    # so reject the mixture instead. Ordinary wrapper reports
    # (wrapper schema, or no schema) are unaffected.
    if document.get("schema") == SIBLING_SCHEMA:
        if "rows" in document or "summary" in document:
            errors.append(
                "verified-gate report must not contain wrapper fields "
                "(rows/summary); refusing ambiguous report shape"
            )
            return None
        runner_id = document.get("runner_id")
        result = document.get("result")
        if not isinstance(runner_id, str) or not runner_id:
            errors.append("verified-gate report: runner_id must be a non-empty string")
        if result not in ("pass", "fail"):
            errors.append('verified-gate report: result must be "pass" or "fail"')
        sha256 = document.get("sha256")
        if not isinstance(sha256, str) or _SHA256_RE.fullmatch(sha256) is None:
            errors.append(
                "verified-gate report: sha256 must be 64 lowercase hex characters"
            )
        version = document.get("version")
        if (
            not isinstance(version, str)
            or not version
            or any(ch.isspace() for ch in version)
        ):
            errors.append(
                "verified-gate report: version must be a non-empty string without whitespace"
            )
        # Evidence fields documented for the sibling schema must be
        # non-null and well-shaped when present (a null placeholder is
        # not evidence).
        if "url" in document:
            url = document.get("url")
            if (
                not isinstance(url, str)
                or not url.startswith("https://")
                or len(url) <= len("https://")
                or any(ch.isspace() for ch in url)
            ):
                errors.append(
                    "verified-gate report: url must be a non-null https URL string"
                )
        for field_name in ("hardware", "metrics"):
            if field_name not in document:
                continue
            value = document.get(field_name)
            if not isinstance(value, dict) or not value:
                errors.append(
                    f"verified-gate report: {field_name} must be a non-null non-empty object when present"
                )
        for field_name in ("outcome", "lane", "device"):
            if field_name not in document:
                continue
            value = document.get(field_name)
            if not isinstance(value, str) or not value.strip():
                errors.append(
                    f"verified-gate report: {field_name} must be a non-empty string when present"
                )
        for field_name in ("workload", "correctness"):
            if field_name not in document:
                continue
            value = document.get(field_name)
            if not isinstance(value, dict) or not value:
                errors.append(
                    f"verified-gate report: {field_name} must be a non-null non-empty object when present"
                )
        if "runner_image_digest" in document:
            digest = document.get("runner_image_digest")
            if not isinstance(digest, str) or _SHA256_RE.fullmatch(digest) is None:
                errors.append(
                    "verified-gate report: runner_image_digest must be 64 lowercase hex characters when present"
                )
        named = _named_checks(document, errors)
        synthesized = (
            [{"name": runner_id, "status": result}]
            if isinstance(runner_id, str) and runner_id and result in ("pass", "fail")
            else []
        )
        return synthesized + named

    if "rows" in document or "summary" in document:
        rows = document.get("rows")
        if not isinstance(rows, list):
            errors.append("wrapper gate report: rows must be present and an array")
            return None
        return rows

    errors.append(
        "gate report shape unrecognized: expected wrapper rows/summary "
        f"or schema {SIBLING_SCHEMA!r}"
    )
    return None


def check_report(
    document: object,
    *,
    now: datetime.datetime,
    required_cli: list[str],
) -> list[str]:
    """Return the list of coherence problems (empty == report accepted)."""
    errors: list[str] = []
    if not isinstance(document, dict):
        return ["gate report top level must be a JSON object"]

    schema = document.get("schema")
    if schema is not None and schema not in (
        *WRAPPER_SHAPED_SCHEMAS,
        SIBLING_SCHEMA,
        HW_SMOKE_SCHEMA,
    ):
        errors.append(
            f"gate report schema must be one of "
            f"{', '.join(repr(name) for name in (*WRAPPER_SHAPED_SCHEMAS, SIBLING_SCHEMA, HW_SMOKE_SCHEMA))}: "
            f"{schema!r}"
        )

    # Freshness (evaluated_at is OPTIONAL in the sibling schema; this
    # checker requires it -- freshness cannot be proven without it).
    evaluated_at = _evaluated_at(document)
    if evaluated_at is None:
        errors.append(
            "gate report evaluated_at must be an RFC 3339 timestamp with UTC offset "
            "(or a Hal0-style integer 'generated' epoch)"
        )
    else:
        age = now - evaluated_at
        if age < -MAX_SKEW:
            errors.append(
                f"gate report evaluated_at is more than 5m in the future (skew {-age})"
            )
        if age > MAX_AGE:
            errors.append(f"gate report is stale (age {age} exceeds 24h)")

    raw_rows = _collect_rows(document, errors)
    if raw_rows is None:
        return errors

    rows: list[tuple[str, str]] = []
    for index, row in enumerate(raw_rows):
        if not isinstance(row, dict):
            errors.append(f"gate report row {index} must be an object")
            continue
        name = row.get("name", row.get("check"))
        status = _normalize_status(row.get("status"))
        if not isinstance(name, str) or not name:
            errors.append(f"gate report row {index} must have a non-empty string name")
            continue
        if status is None:
            errors.append(
                f"gate report row {index} ({name!r}) has an invalid status: {row.get('status')!r}"
            )
            continue
        rows.append((name, status))

    if not rows and not errors:
        errors.append("gate report has no rows")

    # Summary coherence (only when a summary is present; the wrapper
    # shape requires one -- see below).
    row_counts: Counter[str] = Counter(status for _, status in rows)
    if "summary" in document:
        summary = document.get("summary")
        if not isinstance(summary, dict):
            errors.append("gate report summary must be an object")
        else:
            unknown = sorted(set(summary) - _SUMMARY_KEYS)
            if unknown:
                errors.append(f"gate report summary has unknown keys: {unknown}")
            counts: dict[str, int] = {}
            summary_ok = True
            for key in (
                "total",
                "pass",
                "fail",
                "skip",
                "skipped",
                "deferred",
                "running",
            ):
                if key not in summary:
                    counts[key] = 0
                    continue
                if not _is_count(summary[key]):
                    errors.append(
                        f"gate report summary {key!r} must be a non-negative integer"
                    )
                    summary_ok = False
                else:
                    counts[key] = summary[key]
            if summary_ok:
                counts["skip"] += counts.pop("skipped")
                bucket_total = sum(
                    counts[key]
                    for key in ("pass", "fail", "skip", "deferred", "running")
                )
                if counts["total"] != bucket_total:
                    errors.append(
                        "gate report summary total does not equal the sum of status counts"
                    )
                if counts["total"] != len(raw_rows):
                    errors.append(
                        f"gate report summary total ({counts['total']}) does not equal "
                        f"the number of rows ({len(raw_rows)})"
                    )
                for key in ("pass", "fail", "skip", "deferred", "running"):
                    if counts[key] != row_counts.get(key, 0):
                        errors.append(
                            f"gate report summary {key}={counts[key]} does not match "
                            f"the {row_counts.get(key, 0)} row(s) with that status"
                        )
    elif "rows" in document:
        errors.append(
            "wrapper gate report: summary is required (counts must be checkable against rows)"
        )

    # Hw-smoke cross-check (schema 3): the top-level booleans are
    # evidence the row statuses must agree with -- a boolean that
    # contradicts its row (or a non-boolean value) fails even when
    # the rows themselves are coherent.
    if schema == HW_SMOKE_SCHEMA:
        row_status: dict[str, list[str]] = {}
        for row_name, status in rows:
            row_status.setdefault(row_name, []).append(status)
        for field, row_name in _HW_SMOKE_ROW_FIELDS.items():
            if field not in document:
                continue
            flag = document[field]
            if not isinstance(flag, bool):
                errors.append(f"hw-smoke report {field} must be a boolean")
                continue
            statuses = row_status.get(row_name)
            if statuses is None:
                errors.append(
                    f"hw-smoke report {field}={flag} has no matching row {row_name!r}"
                )
            elif flag != ("pass" in statuses):
                errors.append(
                    f"hw-smoke report {field}={flag} disagrees with "
                    f"row {row_name!r} statuses {statuses}"
                )

    # Fail / running counted from the rows, never from the summary.
    if row_counts.get("fail", 0):
        errors.append(f"gate report has {row_counts['fail']} failed row(s)")
    if row_counts.get("running", 0):
        errors.append(
            f"gate report has {row_counts['running']} running row(s); "
            "an unfinished gate is not evidence"
        )
    if row_counts.get("pass", 0) == 0:
        errors.append("gate report has no passed rows")

    # Named-row pass required.
    required: list[str] = []
    embedded = document.get("required")
    if embedded is not None:
        if not isinstance(embedded, list) or not all(
            isinstance(item, str) and item for item in embedded
        ):
            errors.append("gate report required must be a list of non-empty strings")
        else:
            required.extend(embedded)
    required.extend(required_cli)
    if schema != SIBLING_SCHEMA and not required:
        errors.append(
            "wrapper gate report must declare required named checks "
            "(non-empty embedded 'required' list or --require NAME); "
            "unnamed self-asserted rows are not accepted"
        )
    seen: set[str] = set()
    for name in required:
        if name in seen:
            continue
        seen.add(name)
        statuses = [status for row_name, status in rows if row_name == name]
        if not statuses:
            errors.append(
                f"required gate check {name!r} has no row (missing named row)"
            )
        elif "pass" not in statuses:
            errors.append(
                f"required gate check {name!r} has no passing row (statuses: {statuses})"
            )
    return errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Check a release gate report for freshness and coherence."
    )
    parser.add_argument(
        "path",
        nargs="?",
        default="-",
        help="Gate report JSON path, or '-' (default) to read stdin",
    )
    parser.add_argument(
        "--now",
        default=None,
        help="Evaluation instant: RFC 3339 or epoch seconds (default: current UTC time)",
    )
    parser.add_argument(
        "--require",
        action="append",
        default=[],
        metavar="NAME",
        help="Required check name that must have a passing row (repeatable, comma-separated allowed)",
    )
    args = parser.parse_args(argv)

    if args.now is not None:
        now = _parse_timestamp(args.now)
        if now is None:
            print(
                f"ERROR: --now is not RFC 3339 or epoch seconds: {args.now!r}",
                file=sys.stderr,
            )
            return 1
    else:
        now = datetime.datetime.now(tz=datetime.timezone.utc)

    required_cli: list[str] = []
    for item in args.require:
        required_cli.extend(part for part in item.split(",") if part)

    try:
        text = (
            sys.stdin.read()
            if args.path == "-"
            else open(args.path, encoding="utf-8").read()
        )
    except OSError as exc:
        print(f"ERROR: cannot read gate report {args.path!r}: {exc}", file=sys.stderr)
        return 1
    try:
        document = json.loads(text)
    except json.JSONDecodeError as exc:
        print(f"ERROR: gate report is not valid JSON: {exc}", file=sys.stderr)
        return 1

    errors = check_report(document, now=now, required_cli=required_cli)
    if errors:
        for message in errors:
            print(f"ERROR: {message}", file=sys.stderr)
        return 1
    print(
        f"gate report OK (evaluated_at within 24h, counts coherent, no failures): {args.path}"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
