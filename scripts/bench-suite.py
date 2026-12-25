#!/usr/bin/env python3
"""Bench planner + regression guard over S-37 benchmark records (W2-03, #80).

Stdlib-only external driver -- no daemon code, no writes. Adapted from
Hal0's bench planner / regress guard (``bench/planner.py``,
``bench/regress.py`` at Hal0 ``0657c12``), shrunk to strixd's record
shape (``GET /api/v1/benchmarks`` rows, S-37):

* **Planner** (``plan``): a suite cell is stale iff (1) no ``ok``
  record matches its identity, or (2) the newest matching ``ok``
  record is older than the suite ``max_age_days``. Identity is
  ``engine | engine_digest | lane | workload-identity`` -- workload
  identity is the subset ``{kind, prompt_tokens, depth, sampler,
  concurrency, reps}`` of the stored workload JSON. The subset
  matters: strixd's stored ``cell_key`` (gateway ``bench_cell_key``,
  S-37) hashes the *whole* workload JSON including per-rep
  measurements (``rep_ttft_ms``, medians, the measured-estimate
  ``gen_tokens``), so CLI-benched records get a fresh ``cell_key``
  per run and exact-key matching alone would re-plan everything.
  A suite cell may instead pin an exact stored ``cell_key`` to match
  records byte-for-byte. Host provenance is deliberately *not*
  identity: it never makes a cell stale (planner annotates via the
  guard, never re-runs on archive/host drift).

* **Regression guard** (``regress``): group ``ok`` records by the
  same workload identity (falling back to the stored ``cell_key``
  when no workload was recorded). Flag a cell when its newest
  ``ok`` record's ``decode_tok_s`` drops more than the threshold
  (default 10%) below the trailing median of the prior ``ok``
  records (default last 5, minimum history 3 records including the
  newest) **and** the host provenance (kernel, ROCm version, engine
  build) equals the previous record's. A provenance change --
  including known-vs-unknown -- annotates the step as explained and
  never flags it. Heuristic (chars/4) token figures are carried
  through on the flag, never hidden.

Hal0 hole deliberately not copied: Hal0 ships an empty engine
digest at plan time, so its clause (1) cannot see digest rotation.
Here ``engine_digest`` is part of identity when the suite sets it;
when it is omitted an omitted-vs-omitted match is still possible
(the gateway hashes digest-or-empty the same way), so suites that
care about rotation must pin digests.

Input contracts:

* Records: a bare JSON array (what ``GET /api/v1/benchmarks``
  returns), or ``{"benchmarks": [...]}`` / ``{"records": [...]}``.
  Each record needs ``engine``, ``outcome``, ``created_at``
  (epoch ms), and for the guard ``decode_tok_s``. ``workload_json``
  / ``host_json`` may be JSON strings (API shape) or objects.
* Suite (planner only)::

      {
        "schema": "strixd.bench-suite.v1",          # optional
        "max_age_days": 30,                          # optional, > 0
        "cells": [
          {"id": "qwen32-chat",                      # optional label
           "engine": "llama-cpp",                    # required
           "engine_digest": "sha256:...",            # optional
           "lane": "rocm-gfx1151",                   # optional
           "cell_key": "<exact stored cell_key>",    # optional pin
           "workload": {"kind": "chat-stream", ...}} # identity subset
        ]
      }

  Unknown workload keys are rejected (the identity set is closed,
  like Hal0's tune-flag whitelist).

Exit codes: 0 = plan/report produced (``--fail-on-stale`` /
``--fail-on-regression`` turn a non-empty result into 1); 1 =
validation or input error (one ``ERROR:`` line per problem on
stderr). Output is one JSON document on stdout, deterministic for
a given ``--now-ms`` (planner).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import statistics
import sys
import urllib.request
from pathlib import Path

IDENTITY_WORKLOAD_KEYS = (
    "kind",
    "prompt_tokens",
    "depth",
    "sampler",
    "concurrency",
    "reps",
)
SUITE_SCHEMA = "strixd.bench-suite.v1"
PLAN_SCHEMA = "strixd.bench-plan.v1"
REGRESS_SCHEMA = "strixd.bench-regress.v1"
DAY_MS = 86_400_000


def canonical_json(value) -> str:
    """Rust serde_json ``Value::to_string`` shape for our objects:
    sorted keys (BTreeMap default, no preserve_order), no spaces."""
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False)


def sha256_hex(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def exact_cell_key(engine, engine_digest, lane, workload_json_str) -> str:
    """Byte-identical replica of gateway ``bench_cell_key`` (S-37):
    sha256 over ``engine|digest-or-empty|lane-or-empty|workload``."""
    joined = "|".join(
        [
            engine or "",
            engine_digest or "",
            lane or "",
            workload_json_str or "",
        ]
    )
    return sha256_hex(joined)


def parse_json_maybe(value):
    """API rows carry workload/host as JSON *strings*; accept objects too."""
    if isinstance(value, str):
        try:
            parsed = json.loads(value)
        except json.JSONDecodeError:
            return {}
        return parsed if isinstance(parsed, dict) else {}
    return value if isinstance(value, dict) else {}


def workload_identity(workload: dict) -> dict:
    return {k: workload[k] for k in IDENTITY_WORKLOAD_KEYS if k in workload}


def identity_key(engine, engine_digest, lane, workload: dict) -> str:
    joined = "|".join(
        [
            engine or "",
            engine_digest or "",
            lane or "",
            canonical_json(workload_identity(workload)),
        ]
    )
    return sha256_hex(joined)


def provenance(record: dict) -> dict:
    host = record["host"]
    return {
        "kernel": host.get("kernel"),
        "rocm_version": host.get("rocm_version"),
        "engine_build": record.get("engine_build"),
    }


def normalize_record(raw: dict) -> dict:
    created = raw.get("created_at")
    decode = raw.get("decode_tok_s")
    return {
        "id": raw.get("id"),
        "engine": raw.get("engine") or "",
        "outcome": raw.get("outcome") or "",
        "recipe_id": raw.get("recipe_id"),
        "route": raw.get("route"),
        "created_at": created
        if isinstance(created, (int, float)) and not isinstance(created, bool)
        else 0,
        "decode_tok_s": decode
        if isinstance(decode, (int, float))
        and not isinstance(decode, bool)
        and math.isfinite(decode)
        else None,
        "heuristic": bool(raw.get("heuristic")),
        "cell_key": raw.get("cell_key"),
        "engine_digest": raw.get("engine_digest"),
        "engine_build": raw.get("engine_build"),
        "lane": raw.get("lane"),
        "workload": parse_json_maybe(raw.get("workload_json")),
        "host": parse_json_maybe(raw.get("host_json")),
    }


def extract_records(document, errors: list[str]) -> list[dict]:
    if isinstance(document, list):
        rows = document
    elif isinstance(document, dict):
        rows = None
        for key in ("benchmarks", "records"):
            if isinstance(document.get(key), list):
                rows = document[key]
                break
        if rows is None:
            errors.append(
                "records document must be a JSON array or an object with a 'benchmarks'/'records' list"
            )
            return []
    else:
        errors.append("records document must be a JSON array or object")
        return []
    records = []
    for row in rows:
        if not isinstance(row, dict):
            errors.append(f"record is not a JSON object: {row!r}")
            continue
        records.append(normalize_record(row))
    return records


def load_records(args, errors: list[str]) -> list[dict]:
    if args.records:
        try:
            document = json.loads(Path(args.records).read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as exc:
            errors.append(f"cannot read records file {args.records}: {exc}")
            return []
        return extract_records(document, errors)
    if args.api_url:
        url = args.api_url.rstrip("/") + "/api/v1/benchmarks"
        request = urllib.request.Request(url, headers={"Accept": "application/json"})
        token = None
        if args.token_env:
            raw = os.environ.get(args.token_env, "")
            parts = [p for p in raw.replace(",", " ").split() if p]
            token = parts[0] if parts else None
        if token:
            request.add_header("Authorization", f"Bearer {token}")
        try:
            with urllib.request.urlopen(
                request, timeout=30
            ) as response:  # operator-supplied daemon URL
                document = json.loads(response.read().decode("utf-8"))
        except (OSError, json.JSONDecodeError) as exc:
            errors.append(f"cannot fetch benchmarks from {url}: {exc}")
            return []
        return extract_records(document, errors)
    errors.append("one of --records or --api-url is required")
    return []


def group_identity(record: dict) -> str:
    """Planner/guard grouping: workload identity when recorded, else
    the stored cell_key (never collapse unknown workloads together)."""
    if record["workload"]:
        return identity_key(
            record["engine"],
            record["engine_digest"],
            record["lane"],
            record["workload"],
        )
    if record["cell_key"]:
        return f"cell:{record['cell_key']}"
    return ""


def load_suite(path: str, errors: list[str]) -> dict:
    try:
        suite = json.loads(Path(path).read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        errors.append(f"cannot read suite file {path}: {exc}")
        return {"cells": []}
    if not isinstance(suite, dict):
        errors.append("suite document must be a JSON object")
        return {"cells": []}
    schema = suite.get("schema")
    if schema is not None and schema != SUITE_SCHEMA:
        errors.append(
            f"suite schema must be {SUITE_SCHEMA!r} when present, got {schema!r}"
        )
    max_age = suite.get("max_age_days", 30)
    if (
        not isinstance(max_age, (int, float))
        or isinstance(max_age, bool)
        or not math.isfinite(max_age)
        or max_age <= 0
    ):
        errors.append(f"max_age_days must be a positive finite number, got {max_age!r}")
        max_age = 30
    cells = suite.get("cells")
    if not isinstance(cells, list) or not cells:
        errors.append("suite must contain a non-empty 'cells' list")
        return {"cells": [], "max_age_days": max_age}
    for index, cell in enumerate(cells):
        where = f"cells[{index}]"
        if not isinstance(cell, dict):
            errors.append(f"{where} is not a JSON object")
            continue
        if not isinstance(cell.get("engine"), str) or not cell["engine"].strip():
            errors.append(f"{where}.engine is required and must be a non-empty string")
        workload = cell.get("workload")
        if workload is not None:
            if not isinstance(workload, dict):
                errors.append(f"{where}.workload must be an object")
            else:
                unknown = sorted(set(workload) - set(IDENTITY_WORKLOAD_KEYS))
                if unknown:
                    allowed = ", ".join(IDENTITY_WORKLOAD_KEYS)
                    errors.append(
                        f"{where}.workload keys {unknown} are not identity keys (allowed: {allowed})"
                    )
        if (
            cell.get("cell_key") is not None
            and cell.get("workload") is None
            and not cell.get("cell_key")
        ):
            errors.append(f"{where}.cell_key must be a non-empty string when present")
    return {"max_age_days": max_age, "cells": cells}


def newest_ok(records: list[dict]) -> dict | None:
    ok = [r for r in records if r["outcome"] == "ok"]
    if not ok:
        return None
    return max(ok, key=lambda r: (r["created_at"], r["id"] or ""))


def run_plan(args) -> int:
    errors: list[str] = []
    records = load_records(args, errors)
    suite = load_suite(args.suite, errors)
    if errors:
        for error in errors:
            print(f"ERROR: {error}", file=sys.stderr)
        return 1
    now_ms = args.now_ms
    max_age_days = suite["max_age_days"]
    stale_after_ms = max_age_days * DAY_MS

    by_identity: dict[str, list[dict]] = {}
    by_cell_key: dict[str, list[dict]] = {}
    for record in records:
        group = group_identity(record)
        if group:
            by_identity.setdefault(group, []).append(record)
        if record["cell_key"]:
            by_cell_key.setdefault(record["cell_key"], []).append(record)

    planned = []
    stale_count = 0
    for index, cell in enumerate(suite["cells"]):
        cell_id = cell.get("id") or f"cell-{index}"
        cell_identity = identity_key(
            cell.get("engine", ""),
            cell.get("engine_digest"),
            cell.get("lane"),
            cell.get("workload") or {},
        )
        matched: list[dict] = []
        match_kind = "identity"
        if cell.get("cell_key"):
            pinned = by_cell_key.get(cell["cell_key"], [])
            declared = {
                k: cell[k]
                for k in ("engine", "engine_digest", "lane")
                if cell.get(k) is not None
            }
            matched = [
                r for r in pinned if all(r.get(k) == v for k, v in declared.items())
            ]
            match_kind = "cell_key"
        else:
            matched = by_identity.get(cell_identity, [])
        newest = newest_ok(matched)
        entry = {
            "id": cell_id,
            "engine": cell.get("engine"),
            "engine_digest": cell.get("engine_digest"),
            "lane": cell.get("lane"),
            "recipe_id": cell.get("recipe_id"),
            "route": cell.get("route"),
            "identity_key": cell_identity,
            "cell_key": cell.get("cell_key"),
            "matched_records": len(matched),
            "matched_ok_records": sum(1 for r in matched if r["outcome"] == "ok"),
            "match": match_kind,
        }
        if newest is None:
            entry["stale"] = True
            entry["reason"] = "missing-ok-record"
            entry["newest_ok_at_ms"] = None
            entry["newest_ok_record_id"] = None
            entry["age_days"] = None
        else:
            age_ms = now_ms - newest["created_at"]
            entry["newest_ok_at_ms"] = newest["created_at"]
            entry["newest_ok_record_id"] = newest["id"]
            entry["age_days"] = round(age_ms / DAY_MS, 4)
            if age_ms > stale_after_ms:
                entry["stale"] = True
                entry["reason"] = "stale-ok-record"
            else:
                entry["stale"] = False
                entry["reason"] = "fresh"
        if entry["stale"]:
            stale_count += 1
        planned.append(entry)

    planned.sort(key=lambda e: (e["id"], e["identity_key"]))
    document = {
        "schema": PLAN_SCHEMA,
        "now_ms": now_ms,
        "max_age_days": max_age_days,
        "cells_total": len(planned),
        "stale_count": stale_count,
        "cells": planned,
    }
    print(json.dumps(document, indent=2, sort_keys=True))
    if args.fail_on_stale and stale_count:
        return 1
    return 0


def run_regress(args) -> int:
    errors: list[str] = []
    records = load_records(args, errors)
    if errors:
        for error in errors:
            print(f"ERROR: {error}", file=sys.stderr)
        return 1
    if not math.isfinite(args.threshold_pct) or args.threshold_pct < 0:
        print("ERROR: --threshold-pct must be a finite number >= 0", file=sys.stderr)
        return 1
    if args.trailing_n < 1:
        print("ERROR: --trailing-n must be >= 1", file=sys.stderr)
        return 1
    if args.min_history < 2:
        print(
            "ERROR: --min-history must be >= 2 (newest plus at least one prior)",
            file=sys.stderr,
        )
        return 1

    groups: dict[str, list[dict]] = {}
    skipped_no_identity = 0
    for record in records:
        if record["outcome"] != "ok":
            continue
        group = group_identity(record)
        if not group:
            skipped_no_identity += 1
            continue
        groups.setdefault(group, []).append(record)
    for rows in groups.values():
        rows.sort(key=lambda r: (r["created_at"], r["id"] or ""))

    flags = []
    annotated = []
    evaluated = 0
    insufficient = 0
    for group in sorted(groups):
        history = groups[group]
        if len(history) < args.min_history:
            insufficient += 1
            continue
        newest = history[-1]
        previous = history[-2]
        new_value = newest["decode_tok_s"]
        if new_value is None or new_value <= 0:
            insufficient += 1
            continue
        prior_values = [
            r["decode_tok_s"]
            for r in history[-(args.trailing_n + 1) : -1]
            if r["decode_tok_s"] is not None and r["decode_tok_s"] > 0
        ]
        baseline = statistics.median(prior_values) if prior_values else None
        if baseline is None or baseline <= 0:
            insufficient += 1
            continue
        evaluated += 1
        delta_pct = 100.0 * (new_value - baseline) / baseline
        prior_records = history[-(args.trailing_n + 1) : -1]
        baseline_heuristic = any(
            r["heuristic"]
            for r in prior_records
            if r["decode_tok_s"] is not None and r["decode_tok_s"] > 0
        )
        base = {
            "group": group,
            "engine": newest["engine"],
            "recipe_id": newest["recipe_id"],
            "route": newest["route"],
            "delta_pct": round(delta_pct, 2),
            "newest_decode_tok_s": new_value,
            "trailing_median_decode_tok_s": baseline,
            "newest_record_id": newest["id"],
            "previous_record_id": previous["id"],
            "newest_at_ms": newest["created_at"],
            "heuristic": newest["heuristic"],
            "baseline_heuristic": baseline_heuristic,
            "heuristic_comparison": newest["heuristic"] or baseline_heuristic,
            "history_records": len(history),
        }
        provenance_changed = provenance(newest) != provenance(previous)
        if provenance_changed:
            annotated.append(
                {
                    **base,
                    "reason": "provenance-changed",
                    "newest_provenance": provenance(newest),
                    "previous_provenance": provenance(previous),
                }
            )
        elif delta_pct < -args.threshold_pct:
            flags.append(base)

    document = {
        "schema": REGRESS_SCHEMA,
        "threshold_pct": args.threshold_pct,
        "trailing_n": args.trailing_n,
        "min_history": args.min_history,
        "groups_total": len(groups),
        "groups_evaluated": evaluated,
        "groups_insufficient_history": insufficient,
        "records_skipped_no_identity": skipped_no_identity,
        "flags": flags,
        "annotated": annotated,
    }
    print(json.dumps(document, indent=2, sort_keys=True))
    if args.fail_on_regression and flags:
        return 1
    return 0


def add_record_args(parser: argparse.ArgumentParser) -> None:
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument(
        "--records",
        help="path to a benchmark records JSON file (API array or wrapper object)",
    )
    source.add_argument(
        "--api-url", help="gateway base URL; fetches GET /api/v1/benchmarks"
    )
    parser.add_argument(
        "--token-env",
        default="STRIXD_API_KEYS",
        help="name of the env var holding the gateway bearer token (first entry used; never printed). Default: STRIXD_API_KEYS",
    )


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Bench planner + regression guard over S-37 benchmark records (external driver, no daemon writes)."
    )
    subparsers = parser.add_subparsers(dest="command", required=True)

    plan = subparsers.add_parser(
        "plan", help="print stale suite cells (missing or age-expired ok records)"
    )
    plan.add_argument(
        "--suite", required=True, help="path to suite JSON (strixd.bench-suite.v1)"
    )
    plan.add_argument(
        "--now-ms",
        type=int,
        required=True,
        help="evaluation time, epoch milliseconds (injected for determinism)",
    )
    plan.add_argument(
        "--fail-on-stale", action="store_true", help="exit 1 when any cell is stale"
    )
    add_record_args(plan)
    plan.set_defaults(func=run_plan)

    regress = subparsers.add_parser(
        "regress",
        help="flag decode regressions vs trailing median (provenance-guarded)",
    )
    regress.add_argument(
        "--threshold-pct",
        type=float,
        default=10.0,
        help="drop percent that flags (default: 10.0)",
    )
    regress.add_argument(
        "--trailing-n",
        type=int,
        default=5,
        help="prior ok records in the trailing median (default: 5)",
    )
    regress.add_argument(
        "--min-history",
        type=int,
        default=3,
        help="minimum ok records including newest (default: 3)",
    )
    regress.add_argument(
        "--fail-on-regression", action="store_true", help="exit 1 when any cell flags"
    )
    add_record_args(regress)
    regress.set_defaults(func=run_regress)
    return parser


def main(argv=None) -> int:
    args = build_parser().parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())
