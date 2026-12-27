#!/usr/bin/env python3
"""Render artifact-backed benchmark tables into Markdown docs (MB-10).

Adapted from MBufo tools/mbufo/model_bench/{config,artifacts,render,cli}.py
(marker/TODO/N/A and ``render --check`` design; Copyright (c) 2026 gufo
contributors, MIT License; pinned MBufo commit
235c2736e5a3eb2a1a9e14245f09733e7db81d3b). See THIRD_PARTY_NOTICES.md
for provenance and license terms.

Why: benchmark numbers in docs must not rot or be hand-edited out of
sync with the artifacts they came from. Each table in
``docs/benchmarks/bench.json`` has a marker pair in the target doc::

    <!-- bench:single-stream -->
    | Context tokens | Prefill tok/s | Decode tok/s |
    ...
    <!-- /bench -->

and an optional per-table artifact at
``docs/benchmarks/artifacts/<table-id>.json``::

    {
      "artifactType": "strixd-bench-table",
      "schemaVersion": 1,
      "table": "single-stream",
      "measuredOn": "2026-12-27",
      "source": {"engine": "llama-cpp", "revision": "..."},
      "server": {"command": ["strixd", "serve"]},
      "notes": [],
      "rows": {
        "2048": {"prefill_tok_s": 1200.5, "decode_tok_s": 42.1}
      }
    }

A missing artifact or missing cell renders ``TODO``; an artifact row
marked ``"unavailable": true`` (or listing column keys) renders ``N/A``.
Existing doc cells are never preserved: hand-edited numbers are drift
and ``render --check`` fails on them, leaving the file untouched.

Usage:
    python3 scripts/bench-report.py tables [--json]
    python3 scripts/bench-report.py render [--check] [--table ID ...]
"""

from __future__ import annotations

import argparse
import json
import math
import re
import sys
from pathlib import Path
from typing import Any

MANIFEST_SCHEMA = "strixd.bench-report/1"
ARTIFACT_TYPE = "strixd-bench-table"
ARTIFACT_SCHEMA_VERSION = 1
TODO = "TODO"
NA = "N/A"

DEFAULT_MANIFEST = Path("docs/benchmarks/bench.json")
DEFAULT_DOC = Path("docs/BENCHMARKS.md")
ARTIFACTS_REL = Path("artifacts")

MARKER_RE = re.compile(
    r"<!-- bench:(?P<id>[\w-]+) -->\n(?P<body>.*?)<!-- /bench -->",
    re.DOTALL,
)
TABLE_SPEC_KEYS = {
    "description",
    "row_header",
    "row_labels",
    "columns",
}
COLUMN_KEYS = {
    "key",
    "header",
    "format",
    "digits",
    "align",
    "better",
    "against",
    "source",
}
COLUMN_FORMATS = {"number", "text", "gain"}


class ReportError(ValueError):
    """Raised for manifest/artifact/doc validation failures."""


def _resolve_cli_path(raw: str | Path, what: str) -> Path:
    """Resolve a CLI path and keep relative arguments inside the cwd."""
    candidate = Path(raw).expanduser()
    if not candidate.is_absolute():
        cwd = Path.cwd().resolve()
        resolved = (cwd / candidate).resolve()
        if not resolved.is_relative_to(cwd):
            raise ReportError(f"{what}: path escapes current directory: {raw!r}")
    else:
        resolved = candidate.resolve()
    return resolved


def _require_mapping(value: Any, what: str) -> dict[str, Any]:
    if not isinstance(value, dict):
        raise ReportError(f"{what}: expected JSON object")
    return value


def _require_string(value: Any, what: str) -> str:
    if not isinstance(value, str) or not value.strip():
        raise ReportError(f"{what}: expected non-empty string")
    return value


def load_manifest(path: Path) -> dict[str, Any]:
    path = _resolve_cli_path(path, "manifest")
    if not path.is_file():
        raise ReportError(f"manifest not found: {path}")
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as error:
        raise ReportError(f"{path}: invalid JSON: {error}") from error
    data = _require_mapping(data, str(path))
    if data.get("schema") != MANIFEST_SCHEMA:
        raise ReportError(
            f"{path}: expected schema {MANIFEST_SCHEMA!r}, got {data.get('schema')!r}"
        )
    tables = _require_mapping(data.get("tables"), f"{path}: tables")
    if not tables:
        raise ReportError(f"{path}: tables must not be empty")
    for table_id, spec in tables.items():
        validate_table_spec(table_id, spec)
    return data


def validate_table_spec(table_id: str, exported: Any) -> dict[str, Any]:
    if not isinstance(table_id, str) or not re.fullmatch(r"[\w-]+", table_id):
        raise ReportError(f"invalid table id: {table_id!r}")
    spec = _require_mapping(exported, f"table {table_id!r}")
    unknown = sorted(set(spec) - TABLE_SPEC_KEYS)
    if unknown:
        raise ReportError(f"table {table_id!r}: unknown keys {unknown}")
    if "description" in spec and not isinstance(spec["description"], str):
        raise ReportError(f"table {table_id!r}: description must be a string")
    if "row_header" in spec:
        _require_string(spec["row_header"], f"table {table_id!r}: row_header")
    labels = spec.get("row_labels")
    if (
        not isinstance(labels, list)
        or not labels
        or not all(isinstance(label, str) and label.strip() for label in labels)
        or len(set(labels)) != len(labels)
    ):
        raise ReportError(
            f"table {table_id!r}: row_labels must be unique non-empty strings"
        )
    columns = spec.get("columns")
    if not isinstance(columns, list) or not columns:
        raise ReportError(f"table {table_id!r}: columns must be a non-empty list")
    seen_keys: set[str] = set()
    gain_columns: list[dict[str, Any]] = []
    for index, column in enumerate(columns):
        column = _require_mapping(column, f"table {table_id!r}: column {index}")
        unknown = sorted(set(column) - COLUMN_KEYS)
        if unknown:
            raise ReportError(
                f"table {table_id!r}: column {index}: unknown keys {unknown}"
            )
        key = _require_string(column.get("key"), f"table {table_id!r}: column key")
        if key in seen_keys:
            raise ReportError(f"table {table_id!r}: duplicate column key {key!r}")
        seen_keys.add(key)
        _require_string(column.get("header"), f"table {table_id!r}: column {key} header")
        fmt = column.get("format", "number")
        if fmt not in COLUMN_FORMATS:
            raise ReportError(
                f"table {table_id!r}: column {key}: format must be one of "
                f"{sorted(COLUMN_FORMATS)}"
            )
        if "digits" in column:
            digits = column["digits"]
            if (
                isinstance(digits, bool)
                or not isinstance(digits, int)
                or not 0 <= digits <= 9
            ):
                raise ReportError(
                    f"table {table_id!r}: column {key}: digits must be an int 0..9"
                )
        if "align" in column and column["align"] not in ("---", ":---", "---:", ":---:"):
            raise ReportError(f"table {table_id!r}: column {key}: invalid align")
        if "better" in column and column["better"] not in ("higher", "lower"):
            raise ReportError(
                f"table {table_id!r}: column {key}: better must be higher|lower"
            )
        if fmt == "gain":
            gain_columns.append(column)
    for column in gain_columns:
        for field_name in ("against", "source"):
            reference = column.get(field_name)
            if not isinstance(reference, str) or reference not in seen_keys:
                raise ReportError(
                    f"table {table_id!r}: gain column {column['key']!r} needs "
                    f"{field_name} pointing at an existing column key"
                )
            if reference == column["key"]:
                raise ReportError(
                    f"table {table_id!r}: gain column {column['key']!r} cannot "
                    f"reference itself via {field_name}"
                )
            target = next(c for c in columns if c["key"] == reference)
            if target.get("format", "number") == "gain":
                raise ReportError(
                    f"table {table_id!r}: gain column {column['key']!r} cannot "
                    f"compare gains via {field_name}"
                )
        if column["against"] == column["source"]:
            raise ReportError(
                f"table {table_id!r}: gain column {column['key']!r} needs "
                "distinct source and against columns"
            )
    return spec


def _is_finite_number(value: Any) -> bool:
    return (
        isinstance(value, (int, float))
        and not isinstance(value, bool)
        and math.isfinite(value)
    )


def load_artifact(
    path: Path, table_id: str, spec: dict[str, Any]
) -> dict[str, Any] | None:
    path = _resolve_cli_path(path, "artifact")
    if not path.exists():
        return None
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as error:
        raise ReportError(f"{path}: invalid JSON: {error}") from error
    data = _require_mapping(data, str(path))
    if data.get("artifactType") != ARTIFACT_TYPE:
        raise ReportError(
            f"{path}: expected artifactType {ARTIFACT_TYPE!r}, got "
            f"{data.get('artifactType')!r}"
        )
    if data.get("schemaVersion") != ARTIFACT_SCHEMA_VERSION:
        raise ReportError(
            f"{path}: expected schemaVersion {ARTIFACT_SCHEMA_VERSION}, got "
            f"{data.get('schemaVersion')!r}"
        )
    if data.get("table") != table_id:
        raise ReportError(
            f"{path}: table is {data.get('table')!r}, expected {table_id!r}"
        )
    _require_string(data.get("measuredOn"), f"{path}: measuredOn")
    source = _require_mapping(data.get("source"), f"{path}: source")
    if not source:
        raise ReportError(f"{path}: source must not be empty")
    if "notes" in data and not (
        isinstance(data["notes"], list)
        and all(isinstance(note, str) for note in data["notes"])
    ):
        raise ReportError(f"{path}: notes must be a list of strings")
    rows = _require_mapping(data.get("rows"), f"{path}: rows")
    by_key = {column["key"]: column for column in spec["columns"]}
    labels = set(spec["row_labels"])
    for row_label, row in rows.items():
        if row_label not in labels:
            raise ReportError(
                f"{path}: row {row_label!r} is not declared in table {table_id!r}"
            )
        row = _require_mapping(row, f"{path}: row {row_label!r}")
        unavailable = row.get("unavailable", False)
        if isinstance(unavailable, bool):
            pass
        elif isinstance(unavailable, list) and all(
            isinstance(key, str) for key in unavailable
        ):
            unknown = sorted(set(unavailable) - set(by_key))
            if unknown:
                raise ReportError(
                    f"{path}: row {row_label!r}: unavailable has unknown keys {unknown}"
                )
        else:
            raise ReportError(
                f"{path}: row {row_label!r}: unavailable must be bool or list of keys"
            )
        for key, value in row.items():
            if key == "unavailable":
                continue
            if key.endswith("_sd"):
                base_key = key[:-3]
                if base_key not in by_key:
                    raise ReportError(
                        f"{path}: row {row_label!r}: SD key {key!r} has no base column"
                    )
                if by_key[base_key].get("format", "number") != "number":
                    raise ReportError(
                        f"{path}: row {row_label!r}: SD only applies to numeric columns"
                    )
                if value is not None and (
                    not _is_finite_number(value) or value < 0
                ):
                    raise ReportError(
                        f"{path}: row {row_label!r}: {key!r} must be a "
                        "non-negative finite number"
                    )
                continue
            if key not in by_key:
                raise ReportError(
                    f"{path}: row {row_label!r}: unknown column key {key!r}"
                )
            column = by_key[key]
            if column.get("format", "number") == "gain":
                raise ReportError(
                    f"{path}: row {row_label!r}: derived gain column {key!r} "
                    "must not appear in artifacts"
                )
            if isinstance(unavailable, bool) and unavailable:
                continue
            if isinstance(unavailable, list) and key in unavailable:
                continue
            if column.get("format", "number") == "number":
                if value is not None and not _is_finite_number(value):
                    raise ReportError(
                        f"{path}: row {row_label!r}: column {key!r} must be a "
                        "finite number or null"
                    )
            elif value is not None and not isinstance(value, str):
                raise ReportError(
                    f"{path}: row {row_label!r}: column {key!r} must be a string or null"
                )
    data["rows"] = rows
    return data


def _unavailable_keys(row: dict[str, Any]) -> set[str] | None:
    unavailable = row.get("unavailable", False)
    if unavailable is True:
        return None  # None marks all columns unavailable.
    if isinstance(unavailable, list):
        return set(unavailable)
    return set()


def _format_number(
    row: dict[str, Any], key: str, column: dict[str, Any], unavailable: set[str] | None
) -> str:
    if unavailable is None or (unavailable is not None and key in unavailable):
        return NA
    value = row.get(key)
    if value is None:
        return TODO
    if not _is_finite_number(value):
        raise ReportError(f"column {key!r}: non-finite value {value!r}")
    digits = int(column.get("digits", 1))
    text = f"{value:.{digits}f}"
    sd = row.get(f"{key}_sd")
    if sd is not None:
        if not _is_finite_number(sd) or sd < 0:
            raise ReportError(f"column {key!r}: invalid SD {sd!r}")
        text += f" ± {sd:.{digits}f}"
    return text


def _render_cell(
    spec: dict[str, Any],
    column: dict[str, Any],
    row: dict[str, Any],
    unavailable: set[str] | None,
) -> str:
    fmt = column.get("format", "number")
    key = column["key"]
    if fmt == "number":
        return _format_number(row, key, column, unavailable)
    if fmt == "text":
        if unavailable is None or (unavailable is not None and key in unavailable):
            return NA
        value = row.get(key)
        if value is None:
            return TODO
        return str(value).replace("|", "\\|")
    # Derived gain column: compare `source` against baseline `against`.
    against = column["against"]
    source = column["source"]
    if unavailable is None or (
        unavailable is not None
        and (key in unavailable or source in unavailable or against in unavailable)
    ):
        return NA
    value = row.get(source)
    baseline = row.get(against)
    if value is None or baseline is None:
        return TODO
    if not _is_finite_number(value) or not _is_finite_number(baseline):
        raise ReportError(f"gain column {key!r}: non-numeric operand")
    better = column.get("better", "higher")
    if better == "higher":
        if baseline <= 0:
            return TODO
        ratio = value / baseline
    else:
        if value <= 0:
            return TODO
        ratio = baseline / value
    return f"{(ratio - 1.0) * 100:+.1f}%"


def render_table(
    table_id: str, spec: dict[str, Any], artifact: dict[str, Any] | None
) -> str:
    rows_by_label = (artifact or {}).get("rows", {})
    columns = spec["columns"]
    row_header = spec.get("row_header", "Row")
    header_cells = [row_header, *(column["header"] for column in columns)]
    align_cells = ["---", *(
        column.get("align", "---:" if column.get("format", "number") != "text" else "---")
        for column in columns
    )]
    lines = [
        "| " + " | ".join(header_cells) + " |",
        "| " + " | ".join(align_cells) + " |",
    ]
    for label in spec["row_labels"]:
        row = rows_by_label.get(label, {})
        unavailable = _unavailable_keys(row)
        cells = [
            label.replace("|", "\\|"),
            *(
                _render_cell(spec, column, row, unavailable)
                for column in columns
            ),
        ]
        lines.append("| " + " | ".join(cells) + " |")
    return "\n".join(lines) + "\n"


def render_document(
    document: str,
    manifest: dict[str, Any],
    artifacts_dir: Path,
    only: set[str] | None = None,
) -> tuple[str, list[str], list[str], dict[str, str]]:
    tables = manifest["tables"]
    if only is not None:
        unknown = sorted(only - set(tables))
        if unknown:
            raise ReportError(f"unknown table(s): {', '.join(unknown)}")
    # Detect unbalanced markers early so a half-deleted marker cannot
    # silently leave stale numbers in place.
    marker_starts = document.count("<!-- bench:")
    marker_ends = document.count("<!-- /bench -->")
    matches = list(MARKER_RE.finditer(document))
    if marker_starts != len(matches) or marker_ends != len(matches):
        raise ReportError("document has unbalanced <!-- bench:ID --> / <!-- /bench --> markers")
    seen_ids: list[str] = []
    rendered: list[str] = []
    error_messages: list[str] = []

    def replace(match: re.Match[str]) -> str:
        table_id = match.group("id")
        if table_id not in tables:
            error_messages.append(f"document marker references unknown table {table_id!r}")
            return match.group(0)
        if only is not None and table_id not in only:
            return match.group(0)
        if table_id in seen_ids:
            error_messages.append(f"document has duplicate marker for table {table_id!r}")
            return match.group(0)
        seen_ids.append(table_id)
        rendered.append(table_id)
        spec = tables[table_id]
        artifact_path = artifacts_dir / f"{table_id}.json"
        artifact = load_artifact(artifact_path, table_id, spec)
        body = render_table(table_id, spec, artifact)
        return f"<!-- bench:{table_id} -->\n{body}<!-- /bench -->"

    updated = MARKER_RE.sub(replace, document)
    if error_messages:
        raise ReportError("; ".join(error_messages))
    missing = [
        table_id
        for table_id in tables
        if (only is None or table_id in only) and table_id not in seen_ids
    ]
    notes = {
        table_id: (
            "artifact present"
            if (artifacts_dir / f"{table_id}.json").exists()
            else "no artifact (TODO cells)"
        )
        for table_id in rendered
    }
    return updated, rendered, missing, notes


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "command",
        choices=("render", "tables"),
        help="render marked tables or list declared tables",
    )
    parser.add_argument(
        "--manifest",
        type=Path,
        default=None,
        help=f"bench manifest path (default: {DEFAULT_MANIFEST})",
    )
    parser.add_argument(
        "--doc",
        type=Path,
        default=None,
        help=f"target Markdown document (default: {DEFAULT_DOC})",
    )
    parser.add_argument(
        "--artifacts-dir",
        type=Path,
        default=None,
        help="artifact directory (default: <manifest dir>/artifacts)",
    )
    parser.add_argument(
        "--table",
        action="append",
        default=[],
        help="limit rendering to table id(s); repeatable or comma-separated",
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="render mode: exit 1 when the document would change",
    )
    parser.add_argument("--json", action="store_true", help="tables mode: JSON output")
    args = parser.parse_args(argv)

    manifest_path = args.manifest or DEFAULT_MANIFEST
    try:
        manifest_path = _resolve_cli_path(manifest_path, "manifest")
        manifest = load_manifest(manifest_path)
        tables = manifest["tables"]
        artifacts_dir = _resolve_cli_path(
            args.artifacts_dir or (manifest_path.parent / ARTIFACTS_REL),
            "artifacts directory",
        )
        if args.command == "tables":
            listing = {}
            for table_id, spec in tables.items():
                artifact = artifacts_dir / f"{table_id}.json"
                listing[table_id] = {
                    "artifact": artifact.as_posix() if artifact.exists() else None,
                    "rows": len(spec["row_labels"]),
                    "columns": [column["key"] for column in spec["columns"]],
                }
            if args.json:
                print(json.dumps(listing, indent=2, sort_keys=True))
            else:
                for table_id, row in listing.items():
                    state = row["artifact"] or "-"
                    print(f"{table_id:28} {row['rows']:>3} rows  {state}")
            return 0

        doc_path = _resolve_cli_path(args.doc or DEFAULT_DOC, "document")
        if not doc_path.is_file():
            raise ReportError(f"document not found: {doc_path}")
        document = doc_path.read_text(encoding="utf-8")
        only = {
            item.strip()
            for value in args.table
            for item in value.split(",")
            if item.strip()
        } or None
        updated, rendered, missing, notes = render_document(
            document, manifest, artifacts_dir, only
        )
        if args.check:
            if missing:
                print(
                    f"{doc_path}: missing marker(s) for table(s): "
                    + ", ".join(missing)
                )
                return 1
            if updated != document:
                print(f"{doc_path}: benchmark tables are out of date")
                return 1
            print(
                f"{doc_path}: up to date ({len(rendered)} table(s): "
                + ", ".join(rendered)
                + ")"
            )
            return 0
        if updated != document:
            doc_path.write_text(updated, encoding="utf-8")
        for table_id in rendered:
            print(f"{table_id}: {notes[table_id]}")
        for table_id in missing:
            print(f"warning: table {table_id!r} has no marker in {doc_path}")
        print(f"rendered {len(rendered)} table(s) in {doc_path}")
        return 0
    except (ReportError, OSError) as error:
        print(f"ERROR: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
