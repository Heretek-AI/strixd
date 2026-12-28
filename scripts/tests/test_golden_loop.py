#!/usr/bin/env python3
"""Unit tests for the strixd golden-loop verification driver.

Adapted from MBufo tests/tools/verify_golden_loop_test.py orchestration ideas
(MIT, see THIRD_PARTY_NOTICES.md); uses a loopback fake server process.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO_ROOT / "scripts"))

from strixd_verify import golden_loop  # noqa: E402


def write_fake_server(directory: Path) -> Path:
    script = directory / "fake_strixd.py"
    script.write_text(
        textwrap.dedent(
            """
            import json, os, sys
            from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

            port = int(sys.argv[1])
            pidfile = sys.argv[2]
            open(pidfile, "w", encoding="utf-8").write(str(os.getpid()))

            class Handler(BaseHTTPRequestHandler):
                def _json(self, status, payload):
                    body = json.dumps(payload).encode()
                    self.send_response(status)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)

                def do_GET(self):
                    if self.path == "/healthz":
                        self._json(200, {"status": "ok", "service": "strixd"})
                    elif self.path == "/v1/models":
                        self._json(200, {"object": "list", "data": [
                            {"id": "demo-model", "object": "model", "created": 0, "owned_by": "strixd"}
                        ]})
                    elif self.path == "/api/v1/slots":
                        self._json(200, {"slots": [{"id": "demo-model", "state": "running", "stalled": False, "pid": os.getpid(), "requests_served": 0, "requests_failed": 0}], "tombstones": []})
                    else:
                        self._json(404, {"error": {"code": "not_found", "message": "no route"}})

                def log_message(self, *args):
                    pass

            ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
            """
        ),
        encoding="utf-8",
    )
    return script


def base_kwargs(out_dir: Path, **overrides):
    values = dict(
        out_dir=out_dir,
        url=None,
        token=None,
        manifest=None,
        only=(),
        dry_run=False,
        overwrite=False,
        startup_timeout=15.0,
        timeout=10,
        max_tokens=64,
        cache_words=32,
        max_recompute_ratio=0.25,
        server_log=None,
        max_live_used_mib=None,
    )
    values.update(overrides)
    return values


class GoldenLoopTests(unittest.TestCase):
    def test_forbidden_and_loopback_url_guards(self) -> None:
        self.assertEqual(
            golden_loop.validate_loopback_url("http://127.0.0.1:18081"),
            "http://127.0.0.1:18081",
        )
        for bad in (
            "http://127.0.0.1:8080",
            "http://127.0.0.1:8741",
            "http://127.0.0.1:8742",
        ):
            with self.assertRaisesRegex(ValueError, "forbidden production port"):
                golden_loop.validate_loopback_url(bad)
        with self.assertRaisesRegex(ValueError, "loopback"):
            golden_loop.validate_loopback_url("http://192.168.31.154:18081")
        port = golden_loop.free_port()
        self.assertNotIn(port, golden_loop.FORBIDDEN_PORTS)

    def test_manifest_validation(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "manifest.json"
            path.write_text(
                json.dumps({"targets": [{"id": "a", "model": "m"}, {"id": "a", "model": "m"}]}),
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, "duplicate"):
                golden_loop.load_manifest(path)
            path.write_text(json.dumps({"targets": [{"id": "a"}]}), encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "model or explicit reason"):
                golden_loop.load_manifest(path)
            path.write_text(
                json.dumps({"targets": [{"id": "../escape", "model": "m"}]}),
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, "must match"):
                golden_loop.load_manifest(path)
            path.write_text(
                json.dumps(
                    {
                        "targets": [
                            {"id": "a", "model": "m", "suites": "discovery,text"},
                            {"id": "b", "reason": "weights missing"},
                        ]
                    }
                ),
                encoding="utf-8",
            )
            targets = golden_loop.load_manifest(path)
            self.assertEqual([t.id for t in targets], ["a", "b"])
            self.assertEqual(targets[0].suites, "discovery,text")
            self.assertEqual(targets[1].reason, "weights missing")

    def test_dry_run_no_spawn_no_output_dir(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            manifest = directory / "manifest.json"
            manifest.write_text(
                json.dumps(
                    {
                        "targets": [
                            {
                                "id": "spawned",
                                "model": "demo-model",
                                "suites": "discovery",
                                "serve_cmd": [sys.executable, "fake.py", "{port}"],
                            },
                            {"id": "skipped", "reason": "no asset"},
                            {"id": "direct", "model": "demo-model", "url": "http://127.0.0.1:18082"},
                        ]
                    }
                ),
                encoding="utf-8",
            )
            out = directory / "out"
            summaries, ok = golden_loop.run_golden_loop(
                **base_kwargs(out, manifest=manifest, dry_run=True)
            )
            self.assertTrue(ok)
            self.assertEqual([s["status"] for s in summaries], ["DRY", "DRY", "DRY"])
            self.assertFalse(out.exists())
            # Dry-run never spawns the non-existent fake.py server.
            self.assertEqual(len(summaries), 3)

    def test_explicit_skip_reason_writes_skip_report(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            manifest = directory / "manifest.json"
            manifest.write_text(
                json.dumps({"targets": [{"id": "missing", "reason": "weights missing"}]}),
                encoding="utf-8",
            )
            out = directory / "out"
            summaries, ok = golden_loop.run_golden_loop(
                **base_kwargs(out, manifest=manifest)
            )
            self.assertFalse(ok)
            self.assertEqual(summaries[0]["status"], "SKIP")
            document = json.loads((out / "missing.json").read_text(encoding="utf-8"))
            self.assertEqual(document["schema"], "strixd.live-gate.v1")
            self.assertEqual(document["status"], "SKIP")
            self.assertEqual(document["rows"][0]["status"], "skip")
            self.assertFalse(document["passed"])
            self.assertIn("weights missing", document["skip_reason"])

    def test_cli_skip_only_run_exits_nonzero(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            manifest = directory / "manifest.json"
            manifest.write_text(
                json.dumps({"targets": [{"id": "missing", "reason": "no asset"}]}),
                encoding="utf-8",
            )
            result = subprocess.run(
                [
                    sys.executable,
                    str(REPO_ROOT / "scripts" / "golden-loop.py"),
                    "--out",
                    str(directory / "out"),
                    "--manifest",
                    str(manifest),
                ],
                capture_output=True,
                text=True,
                check=False,
                timeout=30,
            )
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("GOLDEN-LOOP: FAIL", result.stdout)

    def test_spawned_isolated_server_runs_gate_and_is_cleaned_up(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            script = write_fake_server(directory)
            pidfile = directory / "server.pid"
            manifest = directory / "manifest.json"
            manifest.write_text(
                json.dumps(
                    {
                        "targets": [
                            {
                                "id": "demo",
                                "model": "demo-model",
                                "suites": "discovery",
                                "serve_cmd": [
                                    sys.executable,
                                    str(script),
                                    "{port}",
                                    str(pidfile),
                                ],
                            }
                        ]
                    }
                ),
                encoding="utf-8",
            )
            out = directory / "out"
            summaries, ok = golden_loop.run_golden_loop(
                **base_kwargs(out, manifest=manifest)
            )
            self.assertTrue(ok, summaries)
            self.assertEqual(summaries[0]["status"], "PASS")
            document = json.loads((out / "demo.json").read_text(encoding="utf-8"))
            self.assertEqual(document["schema"], "strixd.live-gate.v1")
            self.assertTrue(document["passed"])
            self.assertEqual(document["rows"][0]["name"], "discovery")
            self.assertEqual(document["rows"][0]["status"], "pass")
            pid = int(pidfile.read_text(encoding="utf-8"))
            deadline = time.monotonic() + 5
            alive = True
            while time.monotonic() < deadline:
                try:
                    os.kill(pid, 0)
                except ProcessLookupError:
                    alive = False
                    break
                time.sleep(0.05)
            self.assertFalse(alive, f"owned server pid {pid} still running")

    def test_spawn_failure_records_fail_report(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            manifest = directory / "manifest.json"
            manifest.write_text(
                json.dumps(
                    {
                        "targets": [
                            {
                                "id": "broken",
                                "model": "demo-model",
                                "suites": "discovery",
                                "serve_cmd": [sys.executable, "-c", "raise SystemExit(3)"],
                            }
                        ]
                    }
                ),
                encoding="utf-8",
            )
            out = directory / "out"
            summaries, ok = golden_loop.run_golden_loop(
                **base_kwargs(out, manifest=manifest)
            )
            self.assertFalse(ok)
            self.assertEqual(summaries[0]["status"], "FAIL")
            self.assertIn("exited early", summaries[0]["error"])
            document = json.loads((out / "broken.json").read_text(encoding="utf-8"))
            self.assertEqual(document["status"], "FAIL")
            self.assertEqual(document["rows"][0]["status"], "fail")

    def test_cli_rejects_forbidden_port(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            result = subprocess.run(
                [
                    sys.executable,
                    str(REPO_ROOT / "scripts" / "golden-loop.py"),
                    "--out",
                    str(Path(tmp) / "out"),
                    "--url",
                    "http://127.0.0.1:8080",
                ],
                capture_output=True,
                text=True,
                check=False,
                timeout=30,
            )
        self.assertEqual(result.returncode, 2)
        self.assertIn("forbidden production port", result.stderr)


if __name__ == "__main__":
    unittest.main()
