#!/usr/bin/env python3
"""Tests for ``scripts/modality-probes.py`` (#273).

Loopback stub server only: no GPU, weights, or real strixd process.
"""

from __future__ import annotations

import importlib.util
import json
import subprocess
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "scripts" / "modality-probes.py"
CHECK_GATE_REPORT = REPO_ROOT / "scripts" / "check-gate-report.py"

_spec = importlib.util.spec_from_file_location("modality_probes", SCRIPT)
assert _spec is not None and _spec.loader is not None
modality_probes = importlib.util.module_from_spec(_spec)
sys.modules[_spec.name] = modality_probes
_spec.loader.exec_module(modality_probes)


class StubGateway(BaseHTTPRequestHandler):
    missing_routes: set[str] = set()
    connect_fields: dict[str, str] = {}
    auth_headers: list[str] = []

    def _send(self, status: int, payload: dict) -> None:
        body = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self) -> None:  # noqa: N802
        type(self).auth_headers.append(self.headers.get("Authorization", ""))
        length = int(self.headers.get("Content-Length", "0"))
        self.rfile.read(length)
        if self.path in type(self).missing_routes:
            self._send(404, {"error": "no such route"})
        else:
            self._send(422, {"error": "validation"})

    def do_GET(self) -> None:  # noqa: N802
        if self.path == "/api/v1/connect":
            self._send(
                200,
                {
                    "base_url": "http://127.0.0.1",
                    "endpoints": dict(type(self).connect_fields),
                },
            )
        else:
            self._send(404, {"error": "no route"})

    def log_message(self, *args: object) -> None:
        pass


class ModalityProbeTests(unittest.TestCase):
    def setUp(self) -> None:
        StubGateway.missing_routes = set()
        StubGateway.connect_fields = dict(modality_probes.CONNECT_FIELDS)
        StubGateway.auth_headers = []
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), StubGateway)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.addCleanup(self._stop)
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"

    def _stop(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)

    def _run_cli(self, *args: str) -> subprocess.CompletedProcess:
        return subprocess.run(
            [sys.executable, str(SCRIPT), "--url", self.url, *args],
            capture_output=True,
            text=True,
            check=False,
        )

    def test_all_modalities_present_passes_and_report_checks(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "modality-probes.json"
            result = self._run_cli("--out", str(out))
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            payload = json.loads(out.read_text(encoding="utf-8"))
            self.assertTrue(payload["passed"])
            self.assertEqual(payload["summary"]["total"], 8)
            self.assertEqual(payload["summary"]["pass"], 8)
            names = {row["name"] for row in payload["rows"]}
            for modality in (
                "llm",
                "embedding",
                "rerank",
                "tts",
                "asr",
                "image",
                "decision",
            ):
                self.assertIn(f"modality-{modality}", names)
            self.assertIn("connect-modalities", names)
            checked = subprocess.run(
                [
                    sys.executable,
                    str(CHECK_GATE_REPORT),
                    str(out),
                    "--require",
                    "modality-tts",
                    "--require",
                    "connect-modalities",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(checked.returncode, 0, checked.stderr)

    def test_missing_route_fails_its_modality_row(self):
        StubGateway.missing_routes = {"/v1/audio/speech"}
        result = self._run_cli()
        self.assertEqual(result.returncode, 1)
        self.assertIn("fail modality-tts", result.stdout)
        self.assertIn("404", result.stdout)

    def test_missing_connect_field_fails(self):
        StubGateway.connect_fields = {
            name: path
            for name, path in modality_probes.CONNECT_FIELDS
            if name != "classify"
        }
        result = self._run_cli()
        self.assertEqual(result.returncode, 1)
        self.assertIn("fail connect-modalities", result.stdout)
        self.assertIn("endpoints.classify missing", result.stdout)

    def test_wrong_connect_path_fails(self):
        StubGateway.connect_fields = {
            **dict(modality_probes.CONNECT_FIELDS),
            "classify": "/v1/not-classify",
        }
        result = self._run_cli()
        self.assertEqual(result.returncode, 1)
        self.assertIn("endpoints.classify='/v1/not-classify'", result.stdout)

    def test_token_env_is_sent_and_never_printed(self):
        StubGateway.connect_fields = dict(modality_probes.CONNECT_FIELDS)
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "probe.json"
            result = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT),
                    "--url",
                    self.url,
                    "--token-env",
                    "STRIXD_PROBE_TOKEN",
                    "--out",
                    str(out),
                ],
                capture_output=True,
                text=True,
                check=False,
                env={"PATH": "/usr/bin:/bin", "STRIXD_PROBE_TOKEN": "secret-value"},
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertNotIn("secret-value", result.stdout + result.stderr)
            self.assertTrue(all(h == "Bearer secret-value" for h in StubGateway.auth_headers))

    def test_invalid_url_exits_two(self):
        result = subprocess.run(
            [sys.executable, str(SCRIPT), "--url", "ftp://127.0.0.1:1"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(result.returncode, 2)


if __name__ == "__main__":
    unittest.main()
