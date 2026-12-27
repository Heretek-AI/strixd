"""Report-building and atomic-write helpers shared by the verify scripts."""

from __future__ import annotations

import datetime
import json
import os
import tempfile
from pathlib import Path
from typing import Any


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
        "passed": all(row["status"] != "fail" for row in rows),
        "summary": summarize_rows(rows),
        "rows": rows,
    }
    if extra:
        document.update(extra)
    return document


def atomic_write_json(path: Path | str, value: Any) -> None:
    """Write JSON atomically (same-directory temp file + os.replace)."""
    target = Path(path)
    target.parent.mkdir(parents=True, exist_ok=True)
    descriptor, temporary = tempfile.mkstemp(
        prefix=f".{target.name}.", suffix=".tmp", dir=target.parent
    )
    try:
        with os.fdopen(descriptor, "w", encoding="utf-8") as output:
            json.dump(value, output, indent=2, sort_keys=True)
            output.write("\n")
        os.replace(temporary, target)
    except BaseException:
        try:
            os.unlink(temporary)
        except FileNotFoundError:
            pass
        raise
