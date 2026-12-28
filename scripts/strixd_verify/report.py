"""Report-building and atomic-write helpers shared by the verify scripts."""

from __future__ import annotations

import datetime
import json
import os
import tempfile
from pathlib import Path
from typing import Any

from . import safe_paths


def utc_now_rfc3339() -> str:
    return datetime.datetime.now(datetime.timezone.utc).isoformat()


def summarize_rows(rows: list[dict[str, Any]]) -> dict[str, int]:
    counts = {"pass": 0, "fail": 0, "skip": 0, "deferred": 0, "running": 0}
    for row in rows:
        status = row["status"]
        counts[status] += 1
    return {"total": len(rows), **counts}


def build_wrapper(
    rows: list[dict[str, Any]],
    *,
    schema: str,
    evaluated_at: str | None = None,
    extra: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Build a check-gate-report-compatible wrapper document."""
    document: dict[str, Any] = {
        "schema": schema,
        "evaluated_at": evaluated_at or utc_now_rfc3339(),
        # A report is passed only with at least one explicit pass and no
        # fail/running rows; an all-SKIP run is never a reported pass.
        "passed": bool(rows)
        and any(row["status"] == "pass" for row in rows)
        and all(row["status"] not in ("fail", "running") for row in rows),
        "summary": summarize_rows(rows),
        "rows": rows,
    }
    if extra:
        document.update(extra)
    return document


def atomic_write_text(path: Path | str, text: str) -> None:
    """Write UTF-8 text atomically through a scanned parent directory."""
    parent, leaf = safe_paths.output_target(path)
    descriptor, temporary = tempfile.mkstemp(
        prefix=".strixd-verify-", suffix=".tmp", dir=parent
    )
    try:
        with os.fdopen(descriptor, "w", encoding="utf-8") as output:
            output.write(text)
        safe_paths.commit_output(temporary, parent, leaf)
    except BaseException:
        try:
            os.unlink(temporary)
        except FileNotFoundError:
            pass
        raise


def atomic_write_json(path: Path | str, value: Any) -> None:
    """Write JSON atomically (same-directory temp file + os.replace)."""
    atomic_write_text(path, json.dumps(value, indent=2, sort_keys=True) + "\n")
