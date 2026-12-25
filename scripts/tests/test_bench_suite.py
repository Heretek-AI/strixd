#!/usr/bin/env python3
"""Black-box tests for ``scripts/bench-suite.py`` (W2-03, #80).

Planner: missing-ok and age-expired cells are stale; fresh ok cells
are not; engine-digest rotation re-plans exactly the affected cell;
host/provenance-only change never makes a cell stale; a newer
failed record does not invalidate a fresh ok record; suite
validation rejects unknown workload identity keys. Regression
guard: decode drops past the threshold flag only under unchanged
provenance (kernel / ROCm / engine build vs the previous record);
provenance changes annotate; insufficient history and small drops
never flag. One test pins the exact gateway ``bench_cell_key``
format (engine|digest|lane|workload_json) against the planner's
exact-match path.
"""

from __future__ import annotations

import hashlib
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "scripts" / "bench-suite.py"
DAY_MS = 86_400_000
NOW_MS = 1_800_000_000_000


def run_tool(*args: str) -> subprocess.CompletedProcess:
    return subprocess.run(
        [sys.executable, str(SCRIPT), *args],
        capture_output=True,
        text=True,
        check=False,
    )


def temp_json(document) -> str:
    with tempfile.NamedTemporaryFile(
        "w", suffix=".json", delete=False, encoding="utf-8"
    ) as handle:
        handle.write(document if isinstance(document, str) else json.dumps(document))
        return handle.name


def record(
    rid,
    *,
    engine="llama-cpp",
    outcome="ok",
    decode=100.0,
    created_at=NOW_MS,
    digest=None,
    build=None,
    lane=None,
    cell_key=None,
    heuristic=False,
    workload=None,
    host=None,
    recipe_id=None,
    route=None,
):
    return {
        "id": rid,
        "engine": engine,
        "outcome": outcome,
        "recipe_id": recipe_id,
        "route": route,
        "decode_tok_s": decode,
        "created_at": created_at,
        "engine_digest": digest,
        "engine_build": build,
        "lane": lane,
        "cell_key": cell_key,
        "heuristic": heuristic,
        "workload_json": json.dumps(workload) if workload is not None else None,
        "host_json": json.dumps(host) if host is not None else None,
    }


WORKLOAD = {
    "kind": "chat-stream",
    "prompt_tokens": 128,
    "gen_tokens": 63.5,
    "depth": 1,
    "sampler": "default",
    "concurrency": 1,
    "reps": 3,
    "rep_ttft_ms": [10.0, 11.0, 12.0],
    "median_decode_tok_s": 100.0,
}
HOST_A = {"kernel": "6.12.0", "rocm_version": "7.0", "total_memory_bytes": 137438953472}
HOST_B = {"kernel": "6.13.0", "rocm_version": "7.0", "total_memory_bytes": 137438953472}


def suite_cell(**overrides):
    cell = {
        "id": "qwen-chat",
        "engine": "llama-cpp",
        "workload": {
            "kind": "chat-stream",
            "prompt_tokens": 128,
            "depth": 1,
            "sampler": "default",
            "concurrency": 1,
            "reps": 3,
        },
    }
    cell.update(overrides)
    return {"schema": "strixd.bench-suite.v1", "max_age_days": 30, "cells": [cell]}


class PlannerTests(unittest.TestCase):
    def plan(self, records, suite, *extra):
        rec_path, suite_path = temp_json(records), temp_json(suite)
        try:
            result = run_tool(
                "plan",
                "--suite",
                suite_path,
                "--records",
                rec_path,
                "--now-ms",
                str(NOW_MS),
                *extra,
            )
        finally:
            Path(rec_path).unlink(missing_ok=True)
            Path(suite_path).unlink(missing_ok=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout)

    def test_missing_ok_record_is_stale(self):
        doc = self.plan([], suite_cell())
        self.assertEqual(doc["stale_count"], 1)
        self.assertEqual(doc["cells"][0]["reason"], "missing-ok-record")

    def test_fresh_ok_record_is_not_stale(self):
        records = [
            record("r1", created_at=NOW_MS - DAY_MS, workload=WORKLOAD, host=HOST_A)
        ]
        doc = self.plan(records, suite_cell())
        self.assertEqual(doc["stale_count"], 0)
        self.assertEqual(doc["cells"][0]["reason"], "fresh")
        self.assertEqual(doc["cells"][0]["newest_ok_record_id"], "r1")

    def test_expired_ok_record_is_stale(self):
        records = [
            record(
                "r1", created_at=NOW_MS - 31 * DAY_MS, workload=WORKLOAD, host=HOST_A
            )
        ]
        doc = self.plan(records, suite_cell())
        self.assertEqual(doc["cells"][0]["reason"], "stale-ok-record")

    def test_digest_rotation_replans_only_affected_cell(self):
        records = [
            record(
                "r-old",
                created_at=NOW_MS - DAY_MS,
                digest="sha256:aaa",
                workload=WORKLOAD,
            ),
            record(
                "r-new",
                created_at=NOW_MS - DAY_MS,
                digest="sha256:bbb",
                workload=WORKLOAD,
            ),
        ]
        suite = suite_cell(engine_digest="sha256:bbb")
        doc = self.plan(records, suite)
        self.assertEqual(doc["stale_count"], 0)
        self.assertEqual(doc["cells"][0]["newest_ok_record_id"], "r-new")
        suite_rotated = suite_cell(engine_digest="sha256:ccc")
        doc = self.plan(records, suite_rotated)
        self.assertEqual(doc["cells"][0]["reason"], "missing-ok-record")

    def test_provenance_only_change_never_stales(self):
        records = [
            record(
                "r1",
                created_at=NOW_MS - DAY_MS,
                workload=WORKLOAD,
                host=HOST_B,
                build="b2",
            )
        ]
        doc = self.plan(records, suite_cell())
        self.assertEqual(doc["stale_count"], 0)

    def test_newer_failed_record_does_not_invalidate_fresh_ok(self):
        records = [
            record("r-ok", created_at=NOW_MS - DAY_MS, workload=WORKLOAD),
            record(
                "r-failed",
                outcome="failed",
                created_at=NOW_MS - 1000,
                workload=WORKLOAD,
            ),
        ]
        doc = self.plan(records, suite_cell())
        self.assertEqual(doc["cells"][0]["stale"], False)
        self.assertEqual(doc["cells"][0]["matched_ok_records"], 1)

    def test_exact_cell_key_matches_gateway_format(self):
        workload_json = '{"depth":1,"kind":"chat-stream"}'
        expected = hashlib.sha256(
            f"llama-cpp|sha256:abc|lane1|{workload_json}".encode()
        ).hexdigest()
        records = [
            record(
                "r1",
                created_at=NOW_MS - DAY_MS,
                digest="sha256:abc",
                lane="lane1",
                cell_key=expected,
            )
        ]
        suite = suite_cell(cell_key=expected)
        suite["cells"][0].pop("workload")
        doc = self.plan(records, suite)
        self.assertEqual(doc["cells"][0]["stale"], False)
        self.assertEqual(doc["cells"][0]["match"], "cell_key")

    def test_fail_on_stale_exit_code(self):
        rec_path, suite_path = temp_json([]), temp_json(suite_cell())
        try:
            result = run_tool(
                "plan",
                "--suite",
                suite_path,
                "--records",
                rec_path,
                "--now-ms",
                str(NOW_MS),
                "--fail-on-stale",
            )
        finally:
            Path(rec_path).unlink(missing_ok=True)
            Path(suite_path).unlink(missing_ok=True)
        self.assertEqual(result.returncode, 1)

    def test_unknown_workload_identity_key_rejected(self):
        suite = suite_cell()
        suite["cells"][0]["workload"]["bogus_key"] = 1
        rec_path, suite_path = temp_json([]), temp_json(suite)
        try:
            result = run_tool(
                "plan",
                "--suite",
                suite_path,
                "--records",
                rec_path,
                "--now-ms",
                str(NOW_MS),
            )
        finally:
            Path(rec_path).unlink(missing_ok=True)
            Path(suite_path).unlink(missing_ok=True)
        self.assertEqual(result.returncode, 1)
        self.assertIn("bogus_key", result.stderr)

    def test_pinned_cell_mismatch_is_not_fresh(self):
        # CodeRabbit PR#170: declared engine_digest must match the
        # pinned records; a silent mismatch must not read fresh.
        workload_json = '{"depth":1,"kind":"chat-stream"}'
        expected = hashlib.sha256(
            f"llama-cpp|sha256:bbb|lane1|{workload_json}".encode()
        ).hexdigest()
        records = [
            record(
                "r1",
                created_at=NOW_MS - DAY_MS,
                digest="sha256:bbb",
                lane="lane1",
                cell_key=expected,
            )
        ]
        suite = suite_cell(cell_key=expected, engine_digest="sha256:ccc")
        suite["cells"][0].pop("workload")
        doc = self.plan(records, suite)
        self.assertEqual(doc["stale_count"], 1)
        self.assertEqual(doc["cells"][0]["reason"], "missing-ok-record")

    def test_infinite_max_age_rejected(self):
        suite_text = (
            '{"schema":"strixd.bench-suite.v1","max_age_days":1e309,'
            '"cells":[{"engine":"llama-cpp"}]}'
        )
        rec_path, suite_path = temp_json([]), temp_json(suite_text)
        try:
            result = run_tool(
                "plan",
                "--suite",
                suite_path,
                "--records",
                rec_path,
                "--now-ms",
                str(NOW_MS),
            )
        finally:
            Path(rec_path).unlink(missing_ok=True)
            Path(suite_path).unlink(missing_ok=True)
        self.assertEqual(result.returncode, 1)
        self.assertIn("max_age_days", result.stderr)

    def test_wrapper_records_shape_loads(self):
        records = {
            "benchmarks": [record("r1", created_at=NOW_MS - DAY_MS, workload=WORKLOAD)]
        }
        doc = self.plan(records, suite_cell())
        self.assertEqual(doc["stale_count"], 0)


class RegressTests(unittest.TestCase):
    def regress(self, records, *extra):
        rec_path = temp_json(records)
        try:
            result = run_tool("regress", "--records", rec_path, *extra)
        finally:
            Path(rec_path).unlink(missing_ok=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout)

    def history(self, values, *, host=HOST_A, build=None, heuristic=False):
        return [
            record(
                f"r{i}",
                decode=value,
                created_at=NOW_MS - (len(values) - i) * DAY_MS,
                workload=WORKLOAD,
                host=host,
                build=build,
                heuristic=heuristic,
            )
            for i, value in enumerate(values)
        ]

    def test_drop_past_threshold_flags_under_same_provenance(self):
        doc = self.regress(self.history([100.0, 100.0, 100.0, 80.0]))
        self.assertEqual(len(doc["flags"]), 1)
        self.assertEqual(doc["flags"][0]["delta_pct"], -20.0)
        self.assertEqual(doc["flags"][0]["trailing_median_decode_tok_s"], 100.0)
        self.assertEqual(doc["annotated"], [])

    def test_small_drop_does_not_flag(self):
        doc = self.regress(self.history([100.0, 100.0, 100.0, 95.0]))
        self.assertEqual(doc["flags"], [])

    def test_provenance_change_annotates_never_flags(self):
        records = self.history([100.0, 100.0, 100.0])
        records.append(
            record("r3", decode=50.0, created_at=NOW_MS, workload=WORKLOAD, host=HOST_B)
        )
        doc = self.regress(records)
        self.assertEqual(doc["flags"], [])
        self.assertEqual(len(doc["annotated"]), 1)
        self.assertEqual(doc["annotated"][0]["reason"], "provenance-changed")

    def test_unknown_vs_known_provenance_annotates(self):
        records = self.history([100.0, 100.0, 100.0])
        records.append(
            record("r3", decode=50.0, created_at=NOW_MS, workload=WORKLOAD, host=None)
        )
        doc = self.regress(records)
        self.assertEqual(doc["flags"], [])
        self.assertEqual(len(doc["annotated"]), 1)

    def test_insufficient_history_never_flags(self):
        doc = self.regress(self.history([100.0, 10.0]))
        self.assertEqual(doc["flags"], [])
        self.assertEqual(doc["groups_insufficient_history"], 1)

    def test_heuristic_flag_is_marked(self):
        doc = self.regress(self.history([100.0, 100.0, 100.0, 70.0], heuristic=True))
        self.assertEqual(doc["flags"][0]["heuristic"], True)

    def test_failed_newest_record_is_ignored(self):
        records = self.history([100.0, 100.0, 100.0])
        records.append(
            record(
                "r-failed",
                outcome="failed",
                decode=1.0,
                created_at=NOW_MS,
                workload=WORKLOAD,
                host=HOST_A,
            )
        )
        doc = self.regress(records)
        self.assertEqual(doc["flags"], [])
        self.assertEqual(doc["groups_evaluated"], 1)

    def test_trailing_median_uses_last_five_prior_only(self):
        # 7 prior records: a stale 10.0 outlier falls out of the
        # trailing-5 window, so the baseline is 100, not dragged down.
        records = self.history([10.0, 100.0, 100.0, 100.0, 100.0, 100.0, 100.0, 80.0])
        doc = self.regress(records)
        self.assertEqual(doc["flags"][0]["trailing_median_decode_tok_s"], 100.0)

    def test_nan_threshold_rejected(self):
        rec_path = temp_json(self.history([100.0, 100.0, 100.0, 80.0]))
        try:
            result = run_tool(
                "regress", "--records", rec_path, "--threshold-pct", "nan"
            )
        finally:
            Path(rec_path).unlink(missing_ok=True)
        self.assertEqual(result.returncode, 1)
        self.assertIn("--threshold-pct", result.stderr)

    def test_provenance_change_annotated_even_without_drop(self):
        records = self.history([100.0, 100.0])
        records.append(
            record(
                "r2", decode=100.0, created_at=NOW_MS, workload=WORKLOAD, host=HOST_B
            )
        )
        doc = self.regress(records)
        self.assertEqual(doc["flags"], [])
        self.assertEqual(len(doc["annotated"]), 1)
        self.assertEqual(doc["annotated"][0]["delta_pct"], 0.0)

    def test_baseline_heuristic_is_carried_on_flag(self):
        records = self.history([100.0, 100.0, 100.0], heuristic=True)
        records.append(
            record(
                "r3",
                decode=80.0,
                created_at=NOW_MS,
                workload=WORKLOAD,
                host=HOST_A,
                heuristic=False,
            )
        )
        doc = self.regress(records)
        self.assertEqual(len(doc["flags"]), 1)
        self.assertEqual(doc["flags"][0]["heuristic"], False)
        self.assertEqual(doc["flags"][0]["baseline_heuristic"], True)
        self.assertEqual(doc["flags"][0]["heuristic_comparison"], True)

    def test_fail_on_regression_exit_code(self):
        rec_path = temp_json(self.history([100.0, 100.0, 100.0, 80.0]))
        try:
            result = run_tool("regress", "--records", rec_path, "--fail-on-regression")
        finally:
            Path(rec_path).unlink(missing_ok=True)
        self.assertEqual(result.returncode, 1)


if __name__ == "__main__":
    unittest.main()
