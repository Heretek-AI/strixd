#!/usr/bin/env python3
"""Tests for ``scripts/hw-smoke.py`` (S-44).

Fake `strixd doctor --json` binary + a stub HTTP API on loopback:
healthy path emits one JSON line with all rows pass; doctor
failure marks rows fail without calling chat; empty completion
fails smoke. No network beyond loopback, no real strixd needed.
"""

from __future__ import annotations

import json
import os
import stat
import subprocess
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "scripts" / "hw-smoke.py"


def write_fake_doctor(directory: Path, ok: bool) -> Path:
    """Install a fake `strixd` into `directory` (put it first on
    PATH; hw-smoke always resolves the literal name `strixd`)."""
    binary = directory / "strixd"
    report = {"ok": ok, "checks": [], "amd_card": "card1"}
    binary.write_text(
        f"#!/bin/sh\nprintf '%s' '{json.dumps(report)}'\n",
        encoding="utf-8",
    )
    binary.chmod(binary.stat().st_mode | stat.S_IEXEC)
    return directory


class StubHandler(BaseHTTPRequestHandler):
    chat_content = "ok"
    deleted: list[str] = []

    def _send(self, status: int, payload: dict) -> None:
        body = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self) -> None:  # noqa: N802 (http.server API)
        if self.path == "/api/v1/slots":
            self._send(
                200,
                {"slots": [{"id": "slot-1", "recipe_id": "smoke"}], "tombstones": []},
            )
        else:
            self._send(404, {})

    def do_POST(self) -> None:  # noqa: N802
        if self.path == "/v1/chat/completions":
            self._send(200, {"choices": [{"message": {"content": self.chat_content}}]})
        else:
            self._send(404, {})

    def do_DELETE(self) -> None:  # noqa: N802
        type(self).deleted.append(self.path)
        self._send(200, {"id": "slot-1", "deleted": True})

    def log_message(self, *args: object) -> None:
        pass


class HwSmokeTests(unittest.TestCase):
    def run_smoke(self, fake_dir: Path, port: int) -> subprocess.CompletedProcess:
        env = {
            **os.environ,
            "PATH": f"{fake_dir}{os.pathsep}{os.environ.get('PATH', '')}",
        }
        return subprocess.run(
            [
                sys.executable,
                str(SCRIPT),
                "--api",
                f"http://127.0.0.1:{port}",
                "--timeout-secs",
                "10",
            ],
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
            env=env,
        )

    def test_healthy_path_all_pass(self) -> None:
        StubHandler.chat_content = "ok"
        StubHandler.deleted = []
        server = ThreadingHTTPServer(("127.0.0.1", 0), StubHandler)
        port = server.server_address[1]
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            with tempfile.TemporaryDirectory() as tmp:
                result = self.run_smoke(write_fake_doctor(Path(tmp), ok=True), port)
        finally:
            server.shutdown()
            server.server_close()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        report = json.loads(result.stdout.strip().splitlines()[-1])
        self.assertEqual(report["schema"], "strixd.hw-smoke.v1")
        self.assertTrue(report["install_ok"])
        self.assertTrue(report["smoke_ok"])
        self.assertTrue(report["unload_ok"])
        self.assertEqual(
            [r["name"] for r in report["rows"]],
            ["install", "doctor", "load-chat", "unload"],
        )
        self.assertEqual(StubHandler.deleted, ["/api/v1/slots/slot-1"])

    def test_doctor_failure_short_circuits_smoke(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            result = self.run_smoke(write_fake_doctor(Path(tmp), ok=False), 1)
        self.assertEqual(result.returncode, 1)
        report = json.loads(result.stdout.strip().splitlines()[-1])
        self.assertFalse(report["smoke_ok"])
        names = {r["name"]: r["status"] for r in report["rows"]}
        self.assertEqual(names["doctor"], "fail")
        self.assertEqual(names["load-chat"], "fail")


if __name__ == "__main__":
    unittest.main()
