#!/usr/bin/env python3
"""Unit tests for generic strixd HTTP conformance suites and --baseline diff.

Adapted from MBufo tests/functional/{run,metrics}.py comparison ideas (MIT,
see THIRD_PARTY_NOTICES.md); no GPU/model needed (loopback stub only).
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

from strixd_verify.client import LiveClient  # noqa: E402
from strixd_verify.conformance import (  # noqa: E402
    ALL_SUITES,
    BASELINE_SCHEMA,
    CONFORMANCE_SCHEMA,
    compare_baseline,
    report_to_dict,
    run_conformance,
    shape_signature,
)


class StubHandler(BaseHTTPRequestHandler):
    responses_enabled = True
    extra_field: dict | None = None
    tool_choice_violation = False
    cache_calls = 0

    def _json(self, status: int, payload: dict) -> None:
        body = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _error(self, status: int, code: str | None, message: str) -> None:
        self._json(status, {"error": {"message": message, "type": "invalid_request_error", "code": code}})

    def do_GET(self) -> None:  # noqa: N802
        if self.path == "/v1/models":
            self._json(
                200,
                {
                    "object": "list",
                    "data": [
                        {"id": "demo-model", "object": "model", "created": 0, "owned_by": "strixd"},
                        {"id": "embed-model", "object": "model", "created": 0, "owned_by": "strixd"},
                        {"id": "rerank-model", "object": "model", "created": 0, "owned_by": "strixd"},
                    ],
                },
            )
        else:
            self._error(404, "not_found", "no route")

    def _sse(self, chunks: list[dict]) -> None:
        lines = []
        for chunk in chunks:
            lines.append(f"data: {json.dumps(chunk)}\n\n".encode())
        lines.append(b"data: [DONE]\n\n")
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(sum(len(line) for line in lines)))
        self.end_headers()
        for line in lines:
            self.wfile.write(line)

    def do_POST(self) -> None:  # noqa: N802
        length = int(self.headers.get("Content-Length", "0"))
        body = json.loads(self.rfile.read(length) or b"{}")
        if self.path == "/v1/chat/completions":
            if body.get("stream"):
                self._stream_chat(body)
            else:
                self._nonstream_chat(body)
        elif self.path == "/v1/responses":
            if not self.responses_enabled:
                self._error(404, None, "not found (POST /v1/chat/completions)")
                return
            self._json(
                200,
                {
                    "id": "resp_1",
                    "object": "response",
                    "created_at": 123,
                    "status": "completed",
                    "model": body["model"],
                    "output": [
                        {
                            "type": "message",
                            "id": "msg_1",
                            "role": "assistant",
                            "content": [{"type": "output_text", "text": "ok"}],
                        }
                    ],
                    "usage": {"input_tokens": 8, "output_tokens": 2, "total_tokens": 10},
                },
            )
        elif self.path == "/v1/messages":
            self._json(
                200,
                {
                    "id": "msg_1",
                    "type": "message",
                    "role": "assistant",
                    "model": body["model"],
                    "content": [{"type": "text", "text": "ok"}],
                    "stop_reason": "end_turn",
                    "usage": {"input_tokens": 10, "output_tokens": 2},
                },
            )
        elif self.path == "/v1/embeddings":
            if body.get("model") != "embed-model":
                self._error(404, "model_not_found", "model not found")
                return
            self._json(
                200,
                {
                    "object": "list",
                    "data": [{"object": "embedding", "index": 0, "embedding": [0.1, -0.2, 0.3]}],
                    "usage": {"prompt_tokens": 4, "total_tokens": 4},
                },
            )
        elif self.path == "/v1/rerank":
            if body.get("model") != "rerank-model":
                self._error(404, "model_not_found", "model not found")
                return
            self._json(
                200,
                {
                    "model": body["model"],
                    "object": "list",
                    "results": [
                        {"index": 0, "relevance_score": 0.9},
                        {"index": 1, "relevance_score": 0.1},
                        {"index": 2, "relevance_score": 0.05},
                    ],
                    "usage": {"prompt_tokens": 10, "total_tokens": 10},
                },
            )
        else:
            self._error(404, "not_found", "no route")

    def _nonstream_chat(self, body: dict) -> None:
        choices = body.get("messages") or []
        prompt = str(choices[-1].get("content") if choices else "")
        tools = body.get("tools")
        tool_choice = body.get("tool_choice", "auto")
        message: dict = {"role": "assistant", "content": "ok"}
        finish = "stop"
        usage = {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}
        if prompt.startswith("Reference notes conformance"):
            type(self).cache_calls += 1
            cached = 0 if type(self).cache_calls == 1 else 1000
            usage = {
                "prompt_tokens": 1100,
                "completion_tokens": 4,
                "total_tokens": 1104,
                "prompt_tokens_details": {"cached_tokens": cached},
            }
            message = {"role": "assistant", "content": "OK conformance"}
        if tools and (tool_choice == "none" or type(self).tool_choice_violation):
            if type(self).tool_choice_violation:
                message = {
                    "role": "assistant",
                    "content": None,
                    "tool_calls": [
                        {
                            "id": "call_x",
                            "type": "function",
                            "function": {"name": "read_file", "arguments": '{"path":"x"}'},
                        }
                    ],
                }
                finish = "tool_calls"
            else:
                message = {"role": "assistant", "content": "Cannot use tools now."}
        payload = {
            "id": "chatcmpl-1",
            "object": "chat.completion",
            "created": 1,
            "model": body["model"],
            "choices": [{"index": 0, "message": message, "finish_reason": finish}],
            "usage": usage,
        }
        if type(self).extra_field:
            payload.update(type(self).extra_field)
        self._json(200, payload)

    def _stream_chat(self, body: dict) -> None:
        if body.get("tools") and body.get("tool_choice", "auto") != "none":
            chunks = [
                {
                    "id": "chatcmpl-1",
                    "object": "chat.completion.chunk",
                    "choices": [{"index": 0, "delta": {"role": "assistant"}, "finish_reason": None}],
                },
                {
                    "id": "chatcmpl-1",
                    "object": "chat.completion.chunk",
                    "choices": [
                        {
                            "index": 0,
                            "delta": {
                                "tool_calls": [
                                    {
                                        "index": 0,
                                        "id": "call_1",
                                        "type": "function",
                                        "function": {
                                            "name": "read_file",
                                            "arguments": '{"path":',
                                        },
                                    }
                                ]
                            },
                            "finish_reason": None,
                        }
                    ],
                },
                {
                    "id": "chatcmpl-1",
                    "object": "chat.completion.chunk",
                    "choices": [
                        {
                            "index": 0,
                            "delta": {
                                "tool_calls": [
                                    {"index": 0, "function": {"arguments": '"notes/todo.txt"}'}}
                                ]
                            },
                            "finish_reason": None,
                        }
                    ],
                },
                {
                    "id": "chatcmpl-1",
                    "object": "chat.completion.chunk",
                    "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
                },
                {
                    "id": "chatcmpl-1",
                    "object": "chat.completion.chunk",
                    "choices": [],
                    "usage": {"prompt_tokens": 30, "completion_tokens": 5, "total_tokens": 35},
                },
            ]
        else:
            chunks = [
                {
                    "id": "chatcmpl-1",
                    "object": "chat.completion.chunk",
                    "choices": [{"index": 0, "delta": {"role": "assistant"}, "finish_reason": None}],
                },
                {
                    "id": "chatcmpl-1",
                    "object": "chat.completion.chunk",
                    "choices": [
                        {"index": 0, "delta": {"content": "Hello there"}, "finish_reason": None}
                    ],
                },
                {
                    "id": "chatcmpl-1",
                    "object": "chat.completion.chunk",
                    "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                },
                {
                    "id": "chatcmpl-1",
                    "object": "chat.completion.chunk",
                    "choices": [],
                    "usage": {"prompt_tokens": 20, "completion_tokens": 3, "total_tokens": 23},
                },
            ]
        self._sse(chunks)

    def log_message(self, *args: object) -> None:
        pass


class ConformanceTests(unittest.TestCase):
    def setUp(self) -> None:
        StubHandler.responses_enabled = True
        StubHandler.extra_field = None
        StubHandler.tool_choice_violation = False
        StubHandler.cache_calls = 0
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), StubHandler)
        self.port = self.server.server_address[1]
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{self.port}"
        self.client = LiveClient(self.url, timeout=10)

    def tearDown(self) -> None:
        self.server.shutdown()
        self.server.server_close()

    def run_report(self, **kwargs):
        return run_conformance(
            self.client,
            kwargs.pop("model", "demo-model"),
            embedding_model=kwargs.pop("embedding_model", "embed-model"),
            rerank_model=kwargs.pop("rerank_model", "rerank-model"),
            **kwargs,
        )

    def test_all_generic_suites_pass_and_report_is_checker_compatible(self) -> None:
        report = self.run_report()
        self.assertTrue(report.passed, [s for s in report.suites if s.status == "FAIL"])
        self.assertEqual([s.name for s in report.suites], list(ALL_SUITES))
        self.assertTrue(all(s.status == "PASS" for s in report.suites))
        document = report_to_dict(report)
        self.assertEqual(document["schema"], CONFORMANCE_SCHEMA)
        self.assertEqual(document["summary"]["total"], len(document["rows"]))
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "conf.json"
            path.write_text(json.dumps(document), encoding="utf-8")
            check = subprocess.run(
                [
                    sys.executable,
                    str(REPO_ROOT / "scripts" / "check-gate-report.py"),
                    str(path),
                    "--require",
                    "discovery",
                    "--require",
                    "chat",
                    "--require",
                    "messages",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
        self.assertEqual(check.returncode, 0, check.stdout + check.stderr)

    def test_required_endpoint_404_fails_while_optional_suites_skip(self) -> None:
        # #284: /v1/responses is a required LLM endpoint; a 404 must be
        # FAIL, not a silent SKIP. Unconfigured optional modality suites
        # (embeddings/rerank without a model) remain SKIP.
        StubHandler.responses_enabled = False
        report = self.run_report(embedding_model=None, rerank_model=None)
        by_name = {s.name: s for s in report.suites}
        self.assertFalse(report.passed)
        self.assertEqual(by_name["responses"].status, "FAIL")
        self.assertEqual(by_name["embeddings"].status, "SKIP")
        self.assertEqual(by_name["rerank"].status, "SKIP")
        self.assertIn("404", by_name["responses"].detail)

    def test_skip_only_conformance_report_is_not_passed(self) -> None:
        report = self.run_report(
            embedding_model=None,
            rerank_model=None,
            suites=("embeddings", "rerank"),
        )
        self.assertFalse(report.passed)
        self.assertTrue(all(s.status == "SKIP" for s in report.suites))
        document = report_to_dict(report)
        self.assertFalse(document["passed"])
        self.assertTrue(all(row["status"] == "skip" for row in document["rows"]))

    def test_cli_skip_only_run_exits_nonzero(self) -> None:
        result = subprocess.run(
            [
                sys.executable,
                str(REPO_ROOT / "scripts" / "verify-conformance.py"),
                "--url",
                self.url,
                "--model",
                "demo-model",
                "--suites",
                "embeddings,rerank",
            ],
            capture_output=True,
            text=True,
            check=False,
            timeout=30,
        )
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("SUMMARY demo-model: FAIL", result.stdout)

    def test_missing_explicit_embedding_model_is_failure_not_skip(self) -> None:
        report = self.run_report(embedding_model="nope", suites=("embeddings",))
        self.assertFalse(report.passed)
        self.assertEqual(report.suites[0].status, "FAIL")
        self.assertIn("model_not_found", report.suites[0].detail)

    def test_tool_choice_none_violation_fails(self) -> None:
        StubHandler.tool_choice_violation = True
        report = self.run_report(suites=("tool-choice",))
        self.assertFalse(report.passed)
        self.assertEqual(report.suites[0].status, "FAIL")
        self.assertIn("tool_choice=none", report.suites[0].detail)

    def test_shape_signature_ignores_ids_and_numbers_but_tracks_fields(self) -> None:
        a = {"id": "a", "object": "chat.completion", "usage": {"prompt_tokens": 1}, "choices": []}
        b = {"id": "b", "object": "chat.completion", "usage": {"prompt_tokens": 99}, "choices": []}
        c = dict(a, extra="new")
        self.assertEqual(shape_signature(a), shape_signature(b))
        self.assertNotEqual(shape_signature(a), shape_signature(c))

    def test_baseline_round_trip_and_shape_drift_detection(self) -> None:
        first = self.run_report()
        baseline = first.baseline_document()
        self.assertEqual(baseline["schema"], BASELINE_SCHEMA)
        same = self.run_report(baseline=baseline)
        self.assertTrue(same.passed, same.baseline)
        self.assertEqual(same.baseline["differences"], [])

        StubHandler.extra_field = {"service_tier": "default"}
        drifted = self.run_report(baseline=baseline)
        self.assertFalse(drifted.passed)
        self.assertTrue(
            any("chat: response shape changed" in d for d in drifted.baseline["differences"])
        )
        document = report_to_dict(drifted)
        self.assertTrue(any(row["name"] == "baseline" and row["status"] == "fail" for row in document["rows"]))

    def test_baseline_status_downgrade_fails(self) -> None:
        StubHandler.responses_enabled = False
        first = self.run_report()
        baseline = first.baseline_document()
        self.assertEqual({s.name: s.status for s in first.suites}["responses"], "FAIL")
        StubHandler.responses_enabled = True
        improved = self.run_report(baseline=baseline)
        self.assertFalse(improved.passed)
        self.assertIn(
            "responses: status changed 'FAIL' -> 'PASS'",
            improved.baseline["differences"],
        )

    def test_baseline_validation_rejects_wrong_schema(self) -> None:
        with self.assertRaises(ValueError):
            compare_baseline({"schema": "wrong", "suites": {}}, self.run_report())

    def test_cli_record_and_compare_baseline(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            baseline = Path(tmp) / "baseline.json"
            out = Path(tmp) / "report.json"
            common = [
                sys.executable,
                str(REPO_ROOT / "scripts" / "verify-conformance.py"),
                "--url",
                self.url,
                "--model",
                "demo-model",
                "--embedding-model",
                "embed-model",
                "--rerank-model",
                "rerank-model",
            ]
            record = subprocess.run(
                [*common, "--record-baseline", str(baseline), "--out", str(out)],
                capture_output=True,
                text=True,
                check=False,
                timeout=60,
            )
            self.assertEqual(record.returncode, 0, record.stdout + record.stderr)
            baseline_doc = json.loads(baseline.read_text(encoding="utf-8"))
            self.assertEqual(baseline_doc["schema"], BASELINE_SCHEMA)
            compare = subprocess.run(
                [*common, "--baseline", str(baseline)],
                capture_output=True,
                text=True,
                check=False,
                timeout=60,
            )
            self.assertEqual(compare.returncode, 0, compare.stdout + compare.stderr)
            StubHandler.extra_field = {"service_tier": "default"}
            drift = subprocess.run(
                [*common, "--baseline", str(baseline)],
                capture_output=True,
                text=True,
                check=False,
                timeout=60,
            )
        self.assertEqual(drift.returncode, 1, drift.stdout + drift.stderr)
        self.assertIn("chat: response shape changed", drift.stdout + drift.stderr)


if __name__ == "__main__":
    unittest.main()
