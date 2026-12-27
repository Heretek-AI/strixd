#!/usr/bin/env python3
"""Tests for ``scripts/prof.py`` (MB-10) with a synthetic sqlite trace."""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import sqlite3
import subprocess
import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest import mock

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "scripts" / "prof.py"

_spec = importlib.util.spec_from_file_location("strixd_prof", SCRIPT)
assert _spec is not None and _spec.loader is not None
prof = importlib.util.module_from_spec(_spec)
sys.modules[_spec.name] = prof
_spec.loader.exec_module(prof)


def make_db(path: Path, rows: list[tuple]) -> None:
    conn = sqlite3.connect(path)
    conn.executescript(
        """
        CREATE TABLE rocpd_info_kernel_symbol (
            id INTEGER PRIMARY KEY,
            display_name TEXT NOT NULL
        );
        CREATE TABLE rocpd_kernel_dispatch (
            kernel_id INTEGER NOT NULL,
            start INTEGER NOT NULL,
            end INTEGER NOT NULL,
            grid_size_x INTEGER NOT NULL,
            grid_size_y INTEGER NOT NULL,
            grid_size_z INTEGER NOT NULL,
            workgroup_size_x INTEGER NOT NULL,
            workgroup_size_y INTEGER NOT NULL,
            workgroup_size_z INTEGER NOT NULL
        );
        """
    )
    names = {row[0] for row in rows}
    for kernel_id, name in enumerate(sorted(names), start=1):
        conn.execute(
            "INSERT INTO rocpd_info_kernel_symbol (id, display_name) VALUES (?, ?)",
            (kernel_id, name),
        )
    ids = {
        name: index
        for index, name in enumerate(sorted(names), start=1)
    }
    for name, start, end in rows:
        conn.execute(
            """
            INSERT INTO rocpd_kernel_dispatch
            (kernel_id, start, end, grid_size_x, grid_size_y, grid_size_z,
             workgroup_size_x, workgroup_size_y, workgroup_size_z)
            VALUES (?, ?, ?, 256, 1, 1, 64, 1, 1)
            """,
            (ids[name], start, end),
        )
    conn.commit()
    conn.close()


class ProfLoadTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.db = Path(self.tmp.name) / "trace.db"
        make_db(
            self.db,
            [
                ("void mbufo::hip::RmsNormKernel<...>(...)", 0, 1_000_000),
                ("void mbufo::hip::Cijk(...)", 1_000_000, 2_000_000),
                ("void mbufo::hip::Cijk(...)", 1_500_000, 2_500_000),
                ("fillBuffer", 7_000_000, 8_000_000),
                ("bad", 9_000_000, 9_000_000),
            ],
        )

    def test_load_rollup_and_gaps(self):
        loaded = prof.load(str(self.db))
        self.assertEqual(loaded.invalid_dispatches, 1)
        self.assertEqual(loaded.dispatches, 4)
        self.assertEqual(loaded.total_ns, 1_000_000 + 1_000_000 + 1_000_000 + 1_000_000)
        self.assertEqual(loaded.wall_ns, 8_000_000)
        self.assertEqual(loaded.busy_ns, 3_500_000)
        self.assertEqual(loaded.gaps[0][0], 4_500_000)
        stages = prof.rollup(loaded, prof.STAGE_MAPS["generic"])
        self.assertEqual(stages["norm"][0], 1)
        self.assertEqual(stages["gemm"][0], 2)
        self.assertEqual(stages["runtime: fill"][0], 1)

    def test_pass_splitting_and_selection(self):
        grouped = prof.load(str(self.db), pass_gap_ms=0.5)
        self.assertEqual(len(grouped.passes), 2)
        self.assertEqual(grouped.passes[0].dispatches, 3)
        self.assertEqual(grouped.passes[1].dispatches, 1)
        only_second = prof.load(str(self.db), pass_gap_ms=0.5, pass_index=1)
        self.assertEqual(only_second.dispatches, 1)
        self.assertIn("fillBuffer", only_second.kernels)
        with self.assertRaises(SystemExit):
            prof.load(str(self.db), pass_gap_ms=0.5, pass_index=5)
        with self.assertRaises(SystemExit):
            prof.load(str(self.db), pass_index=0)

    def test_stage_of_defaults_to_other(self):
        self.assertEqual(prof.stage_of("MysteryKernel", prof.STAGE_MAPS["generic"]), "other")
        self.assertEqual(
            prof.stage_of("void mbufo::hip::FlashAttnFwd", prof.STAGE_MAPS["generic"]),
            "attention",
        )


class ProfCliTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        root = Path(self.tmp.name)
        self.before = root / "before.db"
        self.after = root / "after.db"
        make_db(self.before, [("Cijk", 0, 2_000_000), ("fillBuffer", 3_000_000, 4_000_000)])
        make_db(self.after, [("Cijk", 0, 1_000_000), ("fillBuffer", 1_000_000, 2_000_000)])

    def run_cli(self, *args):
        return subprocess.run(
            [sys.executable, str(SCRIPT), *args],
            capture_output=True,
            text=True,
            check=False,
        )

    def test_show_json_and_pass_flags(self):
        result = self.run_cli("show", str(self.before), "--json", "--passes", "0.5")
        self.assertEqual(result.returncode, 0, result.stderr)
        document = json.loads(result.stdout)
        self.assertEqual(document["schema"], "strixd.trace-profile.v1")
        self.assertEqual(document["dispatches"], 2)
        self.assertEqual(len(document["passes"]), 2)
        self.assertEqual(document["stages"]["gemm"]["calls"], 1)
        text = self.run_cli("show", str(self.before), "--passes", "0.5", "--pass", "1")
        self.assertEqual(text.returncode, 0, text.stderr)
        self.assertIn("pass 1", text.stdout)
        self.assertIn("fillBuffer", text.stdout)
        self.assertNotIn("Cijk", text.stdout.split("-- kernels")[1])
        error = self.run_cli("show", str(self.before), "--pass", "1")
        self.assertNotEqual(error.returncode, 0)
        self.assertIn("--pass requires --passes", error.stderr)

    def test_pass_idle_uses_union_busy_and_run_json_is_clean(self):
        db = Path(self.tmp.name) / "overlap.db"
        make_db(
            db,
            [("Cijk", 0, 6_000_000), ("fillBuffer", 1_000_000, 7_000_000)],
        )
        loaded = prof.load(str(db), pass_gap_ms=5.0)
        self.assertEqual(len(loaded.passes), 1)
        self.assertEqual(loaded.passes[0].span_ns, 7_000_000)
        self.assertEqual(loaded.passes[0].busy_ns, 7_000_000)
        self.assertEqual(loaded.passes[0].kernel_ns, 12_000_000)
        shown = self.run_cli("show", str(db), "--passes", "5.0")
        self.assertEqual(shown.returncode, 0, shown.stderr)
        self.assertNotIn("-5.0", shown.stdout)

        outdir = Path(self.tmp.name) / "run"
        outdir.mkdir()

        def fake_run(_cmd, **_kwargs):
            make_db(outdir / "t_results.db", [("Cijk", 0, 1_000_000)])
            return types.SimpleNamespace(returncode=0, stdout="captured\n")

        with (
            mock.patch.object(prof.shutil, "which", return_value="/bin/rocprofv3"),
            mock.patch.object(prof.subprocess, "run", side_effect=fake_run),
        ):
            stdout, stderr = io.StringIO(), io.StringIO()
            with (
                contextlib.redirect_stdout(stdout),
                contextlib.redirect_stderr(stderr),
            ):
                code = prof.main(
                    [
                        "run",
                        "-o",
                        str(outdir),
                        "--tag",
                        "t",
                        "--json",
                        "--show-output",
                        "--",
                        "fake",
                    ]
                )
        self.assertEqual(code, 0)
        document = json.loads(stdout.getvalue())
        self.assertEqual(document["schema"], "strixd.trace-profile.v1")
        self.assertIn("database:", stderr.getvalue())
        self.assertIn("captured", stderr.getvalue())

    def test_diff_and_validation_errors(self):
        result = self.run_cli("diff", str(self.before), str(self.after))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("kernel time", result.stdout)
        self.assertIn("stage delta", result.stdout)
        self.assertIn("-50.0%", result.stdout)
        unknown = self.run_cli("show", str(self.before), "--stages", "nope")
        self.assertNotEqual(unknown.returncode, 0)
        self.assertIn("unknown stage map", unknown.stderr)
        missing = self.run_cli("show", str(Path(self.tmp.name) / "missing.db"))
        self.assertNotEqual(missing.returncode, 0)
        self.assertIn("database not found", missing.stderr)


if __name__ == "__main__":
    unittest.main()
