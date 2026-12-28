#!/usr/bin/env python3
"""Unit tests for the strixd OpenAI agent wire-contract verifier.

Adapted from MBufo tools/ci/verify_inkling_agent.py checks (MIT, see
THIRD_PARTY_NOTICES.md); runs without GPU, model weights, or live services.
"""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO_ROOT / "scripts"))

from strixd_verify.client import StreamResult  # noqa: E402
from strixd_verify.wire import WIRE_SCHEMA, run_wire_checks  # noqa: E402


class FakeWireClient:
    base_url = "http://127.0.0.1:18081"

    def __init__(
        self,
        *,
        leak_text: str | None = None,
        bad_cache: bool = False,
        report_cached: bool = True,
        bad_tool_args: bool = False,
        plain_finish: str = "stop",
    ) -> None:
        self.leak_text = leak_text
        self.bad_cache = bad_cache
        self.report_cached = report_cached
        self.bad_tool_args = bad_tool_args
        self.plain_finish = plain_finish

    def _usage(self, prompt_tokens: int, completion_tokens: int, cached: int = 0) -> dict:
        usage = {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "total_tokens": prompt_tokens + completion_tokens,
        }
        if self.report_cached:
            usage["prompt_tokens_details"] = {"cached_tokens": cached}
            usage["cached_tokens"] = cached
        return usage

    def chat(self, payload: dict) -> dict:
        messages = payload["messages"]
        content = "The capital of France is Paris."
        if payload.get("stop"):
            content = "1 2 3 4"
        if payload.get("max_tokens") == 8:
            return {
                "choices": [
                    {
                        "finish_reason": "length",
                        "message": {"role": "assistant", "content": "Once upon a"},
                    }
                ],
                "usage": self._usage(10, 8),
            }
        if self.leak_text:
            content = self.leak_text
        return {
            "choices": [
                {
                    "finish_reason": self.plain_finish,
                    "message": {"role": "assistant", "content": content},
                }
            ],
            "usage": self._usage(12, 4),
        }

    def chat_stream(self, payload: dict) -> StreamResult:
        messages = payload["messages"]
        if payload.get("max_tokens") == 8:
            return StreamResult("Once upon a", "", [], "length", self._usage(10, 8), True)
        if self.leak_text:
            return StreamResult(self.leak_text, "", [], "stop", self._usage(12, 4), True)
        if payload.get("tools"):
            tool_turns = sum(1 for m in messages if m.get("role") == "tool")
            if self.bad_tool_args and tool_turns == 0:
                call = {
                    "id": "call_bad",
                    "type": "function",
                    "function": {"name": "read_file", "arguments": "{not json"},
                }
                return StreamResult("", "", [call], "tool_calls", self._usage(50, 4), True)
            is_loop = any("parts/a.txt" in str(m.get("content") or "") for m in messages)
            if is_loop:
                if tool_turns < 3:
                    prompt_tokens = 100 + 250 * tool_turns
                    cached = 0
                    if tool_turns > 0:
                        cached = 0 if self.bad_cache else int(prompt_tokens * 0.85)
                    call = {
                        "id": f"call_{tool_turns}",
                        "type": "function",
                        "function": {
                            "name": "read_file",
                            "arguments": json.dumps({"path": f"parts/{tool_turns}.txt"}),
                        },
                    }
                    return StreamResult(
                        "",
                        "",
                        [call],
                        "tool_calls",
                        self._usage(prompt_tokens, 5, cached),
                        True,
                    )
                return StreamResult(
                    "Read 4 files.", "", [], "stop", self._usage(900, 5, 800), True
                )
            if tool_turns == 0:
                call = {
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "read_file",
                        "arguments": json.dumps({"path": "notes/todo.txt"}),
                    },
                }
                return StreamResult("", "", [call], "tool_calls", self._usage(60, 8), True)
            return StreamResult(
                "The list has three items.", "", [], "stop", self._usage(90, 8), True
            )
        return StreamResult(
            "Hello from the assistant.", "", [], "stop", self._usage(20, 6), True
        )


class WireVerifierTests(unittest.TestCase):
    def test_all_wire_checks_pass_healthy_fake(self) -> None:
        client = FakeWireClient()
        report = run_wire_checks(client, "demo-model", max_tokens=256, loop_tokens=99999)
        self.assertTrue(
            report.passed, [r for r in report.results if r.status == "FAIL"]
        )
        self.assertEqual(
            [r.name for r in report.results],
            [
                "chat_plain",
                "chat_stream",
                "sampled_stream",
                "max_tokens",
                "stop_sequence",
                "tool_stream",
                "tool_round_trip",
                "tool_loop",
                "concurrency",
            ],
        )
        document = report.to_dict()
        self.assertEqual(document["schema"], WIRE_SCHEMA)
        self.assertEqual(document["summary"]["total"], len(document["rows"]))
        self.assertTrue(all(row["status"] == "pass" for row in document["rows"]))

    def test_leaked_control_tag_fails_wire_check(self) -> None:
        report = run_wire_checks(
            FakeWireClient(leak_text="answer <|im_end|> leaked"),
            "demo-model",
            only=("chat_stream",),
        )
        self.assertFalse(report.passed)
        self.assertEqual(report.results[0].status, "FAIL")
        self.assertIn("leaks control tag", report.results[0].detail)

    def test_bad_finish_reason_fails_plain_chat(self) -> None:
        report = run_wire_checks(
            FakeWireClient(plain_finish="length"),
            "demo-model",
            only=("chat_plain",),
        )
        self.assertFalse(report.passed)
        self.assertIn("finish_reason", report.results[0].detail)

    def test_unserializable_tool_arguments_fail_tool_stream(self) -> None:
        report = run_wire_checks(
            FakeWireClient(bad_tool_args=True),
            "demo-model",
            only=("tool_stream",),
        )
        self.assertFalse(report.passed)
        self.assertEqual(report.results[0].status, "FAIL")

    def test_tool_loop_fails_when_reported_cache_is_not_reused(self) -> None:
        report = run_wire_checks(
            FakeWireClient(bad_cache=True),
            "demo-model",
            max_tokens=256,
            loop_tokens=99999,
            only=("tool_loop",),
        )
        self.assertFalse(report.passed)
        self.assertIn("re-prefilled", report.results[0].detail)

    def test_tool_loop_skips_cache_assertion_when_endpoint_never_reports_it(self) -> None:
        report = run_wire_checks(
            FakeWireClient(report_cached=False),
            "demo-model",
            max_tokens=256,
            loop_tokens=99999,
            only=("tool_loop",),
        )
        self.assertTrue(report.passed, report.results)
        self.assertIn("cache accounting unreported", report.results[0].detail)

    def test_empty_result_set_is_not_passed(self) -> None:
        report = run_wire_checks(
            FakeWireClient(),
            "demo-model",
            only=("does-not-exist",),
        )
        self.assertEqual(report.results, [])
        self.assertFalse(report.passed)
        self.assertFalse(report.to_dict()["passed"])

    def test_cli_writes_checker_compatible_report(self) -> None:
        class Handler(BaseHTTPRequestHandler):
            def do_POST(self) -> None:  # noqa: N802
                length = int(self.headers.get("Content-Length", "0"))
                self.rfile.read(length)
                body = json.dumps(
                    {
                        "choices": [
                            {
                                "finish_reason": "stop",
                                "message": {
                                    "role": "assistant",
                                    "content": "The capital of France is Paris.",
                                },
                            }
                        ],
                        "usage": {"prompt_tokens": 12, "completion_tokens": 4, "total_tokens": 16},
                    }
                ).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *args: object) -> None:
                pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        port = server.server_address[1]
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            with tempfile.TemporaryDirectory() as tmp:
                out = Path(tmp) / "wire.json"
                result = subprocess.run(
                    [
                        sys.executable,
                        str(REPO_ROOT / "scripts" / "verify-openai-wire.py"),
                        "--url",
                        f"http://127.0.0.1:{port}",
                        "--model",
                        "demo",
                        "--only",
                        "chat_plain",
                        "--out",
                        str(out),
                    ],
                    capture_output=True,
                    text=True,
                    check=False,
                    timeout=30,
                )
                check = subprocess.run(
                    [
                        sys.executable,
                        str(REPO_ROOT / "scripts" / "check-gate-report.py"),
                        str(out),
                        "--require",
                        "chat_plain",
                    ],
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(check.returncode, 0, check.stdout + check.stderr)
                document = json.loads(out.read_text(encoding="utf-8"))
        finally:
            server.shutdown()
            server.server_close()
        self.assertEqual(document["schema"], WIRE_SCHEMA)
        self.assertEqual(document["rows"][0]["name"], "chat_plain")

    def test_cli_rejects_ambiguous_model_discovery(self) -> None:
        class Handler(BaseHTTPRequestHandler):
            def do_GET(self) -> None:  # noqa: N802
                body = json.dumps(
                    {"object": "list", "data": [{"id": "a"}, {"id": "b"}]}
                ).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *args: object) -> None:
                pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        port = server.server_address[1]
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            result = subprocess.run(
                [
                    sys.executable,
                    str(REPO_ROOT / "scripts" / "verify-openai-wire.py"),
                    "--url",
                    f"http://127.0.0.1:{port}",
                ],
                capture_output=True,
                text=True,
                check=False,
                timeout=30,
            )
        finally:
            server.shutdown()
            server.server_close()
        self.assertEqual(result.returncode, 2)
        self.assertIn("pass --model", result.stderr)


if __name__ == "__main__":
    unittest.main()
