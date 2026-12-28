#!/usr/bin/env python3
"""Tests for ``scripts/check-gate-report.py`` (S-15).

Black-box CLI tests with an injected ``--now``. Tampered counts, a
stale report, future skew beyond 5m, a fail row, a missing named
required row (the Hal0 unlimited-skip hole), a skipped required row,
and malformed JSON must all exit 1; a coherent fresh report exits 0.
Also covers the sibling ``strixd.verified-gate.v1`` mapping.
"""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "scripts" / "check-gate-report.py"
NOW = "2026-12-21T12:00:00+00:00"


def run_checker(
    document, *extra_args: str, now: str = NOW
) -> subprocess.CompletedProcess:
    text = document if isinstance(document, str) else json.dumps(document)
    with tempfile.NamedTemporaryFile(
        "w", suffix=".json", delete=False, encoding="utf-8"
    ) as handle:
        handle.write(text)
        path = handle.name
    try:
        return subprocess.run(
            [sys.executable, str(SCRIPT), path, "--now", now, *extra_args],
            capture_output=True,
            text=True,
            check=False,
        )
    finally:
        Path(path).unlink(missing_ok=True)


def wrapper(
    rows,
    *,
    required=None,
    evaluated_at="2026-12-21T11:00:00+00:00",
    **summary_overrides,
):
    counts = {"pass": 0, "fail": 0, "skip": 0, "deferred": 0, "running": 0}
    for row in rows:
        status = "skip" if row["status"] == "skipped" else row["status"]
        if status in counts:
            counts[status] += 1
    summary = {"total": len(rows), **counts}
    summary.update(summary_overrides)
    document = {
        "schema": "strixd.release-gate-report.v1",
        "evaluated_at": evaluated_at,
        "summary": summary,
        "rows": rows,
    }
    if required is not None:
        document["required"] = required
    return document


def good_rows():
    return [
        {"name": "cargo-test", "status": "pass"},
        {"name": "web-build", "status": "pass"},
        {"name": "optional-lint", "status": "skip"},
    ]


class WrapperShapeTests(unittest.TestCase):
    def test_valid_report_passes(self):
        result = run_checker(wrapper(good_rows(), required=["cargo-test"]))
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_valid_report_required_via_cli(self):
        result = run_checker(wrapper(good_rows()), "--require", "web-build")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_tampered_total_fails(self):
        result = run_checker(wrapper(good_rows(), total=99))
        self.assertEqual(result.returncode, 1)
        self.assertIn("total", result.stderr)

    def test_tampered_status_count_fails(self):
        # Summary claims 3 passes (and total 4); the rows say otherwise:
        # counts must be recomputed from the rows, never trusted.
        result = run_checker(wrapper(good_rows(), total=4, **{"pass": 3}))
        self.assertEqual(result.returncode, 1)

    def test_stale_report_fails(self):
        result = run_checker(
            wrapper(good_rows(), evaluated_at="2026-12-20T11:59:59+00:00")
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("stale", result.stderr)

    def test_exactly_24h_old_passes(self):
        result = run_checker(
            wrapper(
                good_rows(),
                required=["cargo-test"],
                evaluated_at="2026-12-20T12:00:00+00:00",
            )
        )
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_future_skew_beyond_5m_fails(self):
        result = run_checker(
            wrapper(good_rows(), evaluated_at="2026-12-21T12:06:00+00:00")
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("future", result.stderr)

    def test_future_skew_within_5m_passes(self):
        result = run_checker(
            wrapper(
                good_rows(),
                required=["cargo-test"],
                evaluated_at="2026-12-21T12:05:00+00:00",
            )
        )
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_missing_evaluated_at_fails(self):
        document = wrapper(good_rows())
        del document["evaluated_at"]
        result = run_checker(document)
        self.assertEqual(result.returncode, 1)

    def test_naive_timestamp_fails(self):
        result = run_checker(wrapper(good_rows(), evaluated_at="2026-12-21T11:00:00"))
        self.assertEqual(result.returncode, 1)

    def test_fail_row_fails_even_if_summary_hides_it(self):
        rows = good_rows() + [{"name": "cargo-test", "status": "fail"}]
        # Summary counts are recomputed from rows by wrapper(), so
        # this report is internally coherent -- it must still fail
        # because fail==0 is counted from the rows.
        result = run_checker(wrapper(rows))
        self.assertEqual(result.returncode, 1)
        self.assertIn("failed row", result.stderr)

    def test_missing_named_required_row_fails(self):
        # The Hal0 hole: every present row passes, yet a required
        # check is absent entirely. Must still exit 1.
        result = run_checker(
            wrapper(good_rows(), required=["cargo-test", "bench-hardware"])
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("bench-hardware", result.stderr)
        self.assertIn("no row", result.stderr)

    def test_missing_named_required_row_via_cli_fails(self):
        result = run_checker(wrapper(good_rows()), "--require", "bench-hardware")
        self.assertEqual(result.returncode, 1)

    def test_skipped_required_row_fails(self):
        result = run_checker(wrapper(good_rows(), required=["optional-lint"]))
        self.assertEqual(result.returncode, 1)
        self.assertIn("optional-lint", result.stderr)

    def test_running_required_row_fails(self):
        rows = [{"name": "cargo-test", "status": "running"}]
        result = run_checker(wrapper(rows, required=["cargo-test"]))
        self.assertEqual(result.returncode, 1)

    def test_all_skipped_report_fails(self):
        rows = [{"name": "a", "status": "skipped"}, {"name": "b", "status": "deferred"}]
        result = run_checker(wrapper(rows))
        self.assertEqual(result.returncode, 1)

    def test_skipped_alias_in_rows_and_summary(self):
        rows = [
            {"name": "cargo-test", "status": "pass"},
            {"name": "x", "status": "skipped"},
        ]
        document = wrapper(rows, required=["cargo-test"])
        # Rewrite the summary to the "skipped" spelling; still coherent.
        document["summary"] = {
            "total": 2,
            "pass": 1,
            "fail": 0,
            "skipped": 1,
            "deferred": 0,
            "running": 0,
        }
        result = run_checker(document)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_boolean_count_fails(self):
        result = run_checker(wrapper(good_rows(), **{"pass": True}))
        self.assertEqual(result.returncode, 1)

    def test_unknown_summary_key_fails(self):
        result = run_checker(wrapper(good_rows(), mystery=1))
        self.assertEqual(result.returncode, 1)

    def test_unknown_row_status_fails(self):
        rows = [{"name": "cargo-test", "status": "green"}]
        result = run_checker(wrapper(rows))
        self.assertEqual(result.returncode, 1)

    def test_hal0_generated_epoch_accepted(self):
        document = wrapper(good_rows(), required=["cargo-test"])
        del document["evaluated_at"]
        # 2026-12-21T11:00:00Z as epoch seconds.
        document["generated"] = 1797850800
        result = run_checker(document)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_malformed_json_fails(self):
        result = run_checker("{not json")
        self.assertEqual(result.returncode, 1)
        self.assertIn("not valid JSON", result.stderr)

    def test_non_object_json_fails(self):
        result = run_checker("[1, 2, 3]")
        self.assertEqual(result.returncode, 1)

    def test_unknown_shape_fails(self):
        result = run_checker({"hello": "world"})
        self.assertEqual(result.returncode, 1)

    def test_fresh_but_shapeless_document_fails(self):
        # Regression (S-15 review): a document with only a fresh
        # evaluated_at has no rows in either shape. It must fail on
        # shape, not pass on freshness alone -- even (especially)
        # when a required check is named.
        document = {"evaluated_at": "2026-12-21T11:00:00+00:00"}
        result = run_checker(document, "--require", "cargo-test")
        self.assertEqual(result.returncode, 1)
        self.assertIn("unrecognized", result.stderr)
        result = run_checker(document)
        self.assertEqual(result.returncode, 1)

    def test_epoch_now_string_accepted(self):
        # Regression (S-15 review): --help promises epoch seconds,
        # but CLI values arrive as strings; "1797854400" is
        # 2026-12-21T12:00:00Z, exactly NOW.
        result = run_checker(
            wrapper(good_rows(), required=["cargo-test"]), now="1797854400"
        )
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_epoch_now_string_still_enforces_freshness(self):
        # 1797768000 == 2026-12-20T12:00:00Z: the good wrapper's
        # evaluated_at (2026-12-21T11:00:00Z) is then >5m in the
        # future, so the epoch path must reach the freshness checks.
        result = run_checker(wrapper(good_rows()), now="1797768000")
        self.assertEqual(result.returncode, 1)
        self.assertIn("future", result.stderr)

    def test_stdin_input(self):
        document = json.dumps(wrapper(good_rows(), required=["cargo-test"]))
        result = subprocess.run(
            [sys.executable, str(SCRIPT), "-", "--now", NOW],
            input=document,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)


class IncompleteReportRejectionTests(unittest.TestCase):
    def test_sibling_minimal_missing_sha_and_version_rejected(self):
        document = {
            "schema": "strixd.verified-gate.v1",
            "runner_id": "x",
            "result": "pass",
            "evaluated_at": "2026-12-21T11:00:00+00:00",
            "verified": None,
        }
        result = run_checker(document)
        self.assertEqual(result.returncode, 1)
        self.assertIn("sha256", result.stderr)
        self.assertIn("version", result.stderr)

    def test_sibling_null_or_invalid_evidence_fields_rejected(self):
        for extra, needle in (
            ({"sha256": None}, "sha256"),
            ({"sha256": "A" * 64}, "sha256"),
            ({"version": None}, "version"),
            ({"version": ""}, "version"),
            ({"hardware": None}, "hardware"),
            ({"metrics": None}, "metrics"),
            ({"url": None}, "url"),
        ):
            document = {
                "schema": "strixd.verified-gate.v1",
                "runner_id": "llama-cpp-rocm-gfx1151",
                "result": "pass",
                "sha256": "a" * 64,
                "version": "b1.2.3",
                "hardware": {"device": "gfx1151"},
                "metrics": {"tok_s": 42},
                "evaluated_at": "2026-12-21T11:00:00+00:00",
            }
            document.update(extra)
            with self.subTest(extra=extra):
                result = run_checker(document)
                self.assertEqual(result.returncode, 1)
                self.assertIn(needle, result.stderr)

    def test_wrapper_single_arbitrary_row_without_required_rejected(self):
        document = {
            "evaluated_at": "2026-12-21T11:00:00+00:00",
            "summary": {
                "total": 1,
                "pass": 1,
                "fail": 0,
                "skip": 0,
                "deferred": 0,
                "running": 0,
            },
            "rows": [{"name": "anything", "status": "pass"}],
        }
        result = run_checker(document)
        self.assertEqual(result.returncode, 1)
        self.assertIn("required", result.stderr)

    def test_wrapper_empty_required_list_rejected(self):
        result = run_checker(wrapper(good_rows(), required=[]))
        self.assertEqual(result.returncode, 1)
        self.assertIn("required", result.stderr)


class HwSmokeShapeTests(unittest.TestCase):
    """Schema 3 (issue #183): hw-smoke reports are wrapper-shaped
    and must pass the documented --require composition."""

    def hw_smoke(self, *, smoke_ok=True, rows=None, **extra):
        if rows is None:
            rows = [
                {"name": "install", "status": "pass"},
                {"name": "doctor", "status": "pass"},
                {"name": "load-chat", "status": "pass" if smoke_ok else "fail"},
                {"name": "unload", "status": "pass"},
            ]
        counts = {"pass": 0, "fail": 0, "skip": 0, "deferred": 0, "running": 0}
        for row in rows:
            if row["status"] in counts:
                counts[row["status"]] += 1
        document = {
            "schema": "strixd.hw-smoke.v1",
            "install_ok": True,
            "smoke_ok": smoke_ok,
            "unload_ok": True,
            "alias": "smoke",
            "evaluated_at": "2026-12-21T11:00:00+00:00",
            "summary": {"total": len(rows), **counts},
            "rows": rows,
        }
        document.update(extra)
        return document

    def test_documented_require_command_passes(self):
        # The exact composition from the W2-11 rehearsal / hw-smoke
        # docstring: require all four smoke rows.
        result = run_checker(
            self.hw_smoke(),
            "--require",
            "install",
            "--require",
            "doctor",
            "--require",
            "load-chat",
            "--require",
            "unload",
        )
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_smoke_boolean_must_agree_with_row(self):
        # smoke_ok=true while the load-chat row failed: incoherent
        # evidence fails even though rows/summary agree.
        document = self.hw_smoke(smoke_ok=True)
        document["rows"][2] = {"name": "load-chat", "status": "fail"}
        document["summary"] = {
            "total": 4,
            "pass": 3,
            "fail": 1,
            "skip": 0,
            "deferred": 0,
            "running": 0,
        }
        result = run_checker(document)
        self.assertEqual(result.returncode, 1)
        self.assertIn("smoke_ok", result.stderr)

    def test_smoke_boolean_false_with_passing_row_fails(self):
        # smoke_ok=false while every row passes: the boolean
        # contradicts its passing row and must fail on that rule.
        document = self.hw_smoke()
        document["smoke_ok"] = False
        result = run_checker(document)
        self.assertEqual(result.returncode, 1)
        self.assertIn("smoke_ok", result.stderr)

    def test_smoke_boolean_without_matching_row_fails(self):
        document = self.hw_smoke()
        document["rows"] = [r for r in document["rows"] if r["name"] != "load-chat"]
        document["summary"]["total"] = 3
        document["summary"]["pass"] = 3
        result = run_checker(document)
        self.assertEqual(result.returncode, 1)
        self.assertIn("load-chat", result.stderr)

    def test_smoke_boolean_non_boolean_fails(self):
        document = self.hw_smoke(smoke_ok="yes")
        result = run_checker(document)
        self.assertEqual(result.returncode, 1)
        self.assertIn("smoke_ok", result.stderr)

    def test_failed_smoke_rows_fail_report(self):
        result = run_checker(self.hw_smoke(smoke_ok=False))
        self.assertEqual(result.returncode, 1)


class SiblingShapeTests(unittest.TestCase):
    def sibling(
        self, *, result="pass", evaluated_at="2026-12-21T11:00:00+00:00", **extra
    ):
        document = {
            "schema": "strixd.verified-gate.v1",
            "runner_id": "llama-cpp-rocm-gfx1151",
            "result": result,
            "sha256": "a" * 64,
            "version": "b1.2.3",
            "hardware": {"device": "gfx1151"},
            "metrics": {"tok_s": 42},
            "evaluated_at": evaluated_at,
        }
        document.update(extra)
        return document

    def test_sibling_pass_report_passes(self):
        result = run_checker(self.sibling())
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_sibling_fail_result_fails(self):
        result = run_checker(self.sibling(result="fail"))
        self.assertEqual(result.returncode, 1)

    def test_sibling_stale_report_fails(self):
        result = run_checker(self.sibling(evaluated_at="2026-12-19T12:00:00+00:00"))
        self.assertEqual(result.returncode, 1)
        self.assertIn("stale", result.stderr)

    def test_sibling_missing_evaluated_at_fails(self):
        document = self.sibling()
        del document["evaluated_at"]
        result = run_checker(document)
        self.assertEqual(result.returncode, 1)

    def test_sibling_required_runner_id_passes(self):
        result = run_checker(self.sibling(), "--require", "llama-cpp-rocm-gfx1151")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_sibling_cannot_prove_unrelated_named_row(self):
        # Documented mapping limit: the sibling schema has no named
        # rows, so an unrelated required name must fail, not pass.
        result = run_checker(self.sibling(), "--require", "cargo-test")
        self.assertEqual(result.returncode, 1)
        self.assertIn("cargo-test", result.stderr)

    def test_sibling_metrics_checks_provide_named_rows(self):
        document = self.sibling(
            metrics={
                "checks": [
                    {"name": "cargo-test", "status": "pass"},
                    {"name": "bench-hardware", "status": "pass"},
                ]
            }
        )
        result = run_checker(document, "--require", "bench-hardware")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_sibling_fail_result_with_passing_named_checks_fails(self):
        # Regression (S-15 review, medium): the synthesized
        # {runner_id, result} row must survive alongside named
        # checks -- a sibling "fail" result can never exit 0 just
        # because metrics.checks rows pass.
        document = self.sibling(
            result="fail",
            metrics={"checks": [{"name": "cargo-test", "status": "pass"}]},
        )
        result = run_checker(document, "--require", "cargo-test")
        self.assertEqual(result.returncode, 1)
        self.assertIn("failed row", result.stderr)

    def test_sibling_pass_result_with_passing_named_checks_passes(self):
        document = self.sibling(
            result="pass",
            metrics={"checks": [{"name": "cargo-test", "status": "pass"}]},
        )
        result = run_checker(document, "--require", "cargo-test")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_sibling_fail_with_wrapper_fields_cannot_bypass(self):
        # Regression (S-15 review): wrapper rows/summary grafted
        # onto a sibling document must not short-circuit synthesis
        # of the sibling's explicit "fail" result. The mixed shape
        # is rejected outright, so --require runner cannot pass.
        document = self.sibling(
            result="fail",
            runner_id="runner",
            rows=[{"name": "runner", "status": "pass"}],
            summary={"total": 1, "pass": 1},
        )
        result = run_checker(document, "--require", "runner")
        self.assertEqual(result.returncode, 1)
        self.assertIn("wrapper fields", result.stderr)

    def test_sibling_pass_with_wrapper_fields_rejected(self):
        # The mixed shape is ambiguous regardless of result: reject
        # it rather than guessing which field set is authoritative.
        document = self.sibling(
            result="pass",
            rows=[{"name": "cargo-test", "status": "pass"}],
            summary={"total": 1, "pass": 1},
        )
        result = run_checker(document)
        self.assertEqual(result.returncode, 1)
        self.assertIn("wrapper fields", result.stderr)

    def test_sibling_metrics_checks_skipped_required_fails(self):
        document = self.sibling(
            metrics={"checks": [{"name": "cargo-test", "status": "skip"}]}
        )
        result = run_checker(document, "--require", "cargo-test")
        self.assertEqual(result.returncode, 1)


if __name__ == "__main__":
    unittest.main()
