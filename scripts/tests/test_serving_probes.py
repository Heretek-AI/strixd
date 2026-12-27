#!/usr/bin/env python3
"""Unit tests for fairness, PP-ladder, and decode probes.

Adapted from MBufo tools/bench/{serving_bench,v2fast_bench}.py protocols
(MIT, see THIRD_PARTY_NOTICES.md); runs without GPU/weights.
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
from unittest.mock import patch

REPO_ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO_ROOT / "scripts"))

from strixd_verify import probes  # noqa: E402


class ProbeHandler(BaseHTTPRequestHandler):
    requests: list[dict] = []

    def _json(self, payload: dict) -> None:
        body = json.dumps(payload).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self) -> None:  # noqa: N802
        length = int(self.headers.get("Content-Length", "0"))
        body = json.loads(self.rfile.read(length) or b"{}")
        type(self).requests.append(body)
        if body.get("stream"):
            chunks = [
                {
                    "id": "chatcmpl-p",
                    "choices": [{"index": 0, "delta": {"role": "assistant"}, "finish_reason": None}],
                },
                {
                    "id": "chatcmpl-p",
                    "choices": [
                        {"index": 0, "delta": {"content": "hello "}, "finish_reason": None}
                    ],
                },
                {
                    "id": "chatcmpl-p",
                    "choices": [
                        {"index": 0, "delta": {"content": "world"}, "finish_reason": "stop"}
                    ],
                },
                {
                    "id": "chatcmpl-p",
                    "choices": [],
                    "usage": {"prompt_tokens": 8, "completion_tokens": 2, "total_tokens": 10},
                },
            ]
            data = b"".join(f"data: {json.dumps(c)}\n\n".encode() for c in chunks)
            data += b"data: [DONE]\n\n"
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            return
        prompt = body["messages"][0]["content"]
        self._json(
            {
                "id": "chatcmpl-p",
                "object": "chat.completion",
                "model": body["model"],
                "choices": [
                    {
                        "index": 0,
                        "message": {"role": "assistant", "content": "some generated text"},
                        "finish_reason": "stop",
                    }
                ],
                "usage": {
                    "prompt_tokens": max(1, len(prompt) // 4),
                    "completion_tokens": 4,
                    "total_tokens": max(1, len(prompt) // 4) + 4,
                    "prompt_tokens_details": {"cached_tokens": 0},
                },
                "timings": {
                    "prompt_per_second": 123.4,
                    "predicted_per_second": 56.7,
                    "draft_n": 2,
                    "draft_n_accepted": 1,
                    "cache_n": 0,
                },
            }
        )

    def log_message(self, *args: object) -> None:
        pass


class ProbeTests(unittest.TestCase):
    def setUp(self) -> None:
        ProbeHandler.requests = []
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), ProbeHandler)
        self.port = self.server.server_address[1]
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{self.port}"

    def tearDown(self) -> None:
        self.server.shutdown()
        self.server.server_close()

    def test_fairness_summary_ratio_and_thresholds(self) -> None:
        results = {
            "isolated_short": {"ttft_ms": 100.0},
            "short_under_prefill": {"ttft_ms": 250.0},
            "resident": {"itl_median_ms": 20.0, "itl_max_ms": 90.0},
        }
        summary, passed = probes.summarize_fairness(results, None)
        self.assertEqual(summary["short_ttft_degradation_ratio"], 2.5)
        self.assertEqual(summary["resident_itl_max_ms"], 90.0)
        self.assertTrue(passed)
        summary, passed = probes.summarize_fairness(
            results,
            {"max_short_degradation_ratio": 2.0, "max_resident_itl_ms": 80.0},
        )
        self.assertFalse(passed)
        self.assertEqual(len(summary["violations"]), 2)
        errored, passed = probes.summarize_fairness(
            {"isolated_short": {"error": "boom"}}, None
        )
        self.assertFalse(passed)
        self.assertEqual(errored["errors"], ["isolated_short: boom"])

    def test_fairness_probe_thread_shape_with_injected_stream(self) -> None:
        lock = threading.Lock()
        calls: list[int] = []

        def fake_stream(base_url, model, prompt, max_tokens, *, token=None, timeout=1.0):
            with lock:
                calls.append(1)
                index = len(calls)
            if index == 1:
                return {"ttft_ms": 100.0, "itl_median_ms": 5.0, "itl_max_ms": 8.0}
            if index == 2:  # resident
                return {"ttft_ms": 20.0, "itl_median_ms": 18.0, "itl_max_ms": 42.0}
            if index == 3:  # long prefill
                return {"ttft_ms": 900.0, "itl_median_ms": None, "itl_max_ms": None}
            return {"ttft_ms": 220.0, "itl_median_ms": 10.0, "itl_max_ms": 20.0}

        config = probes.FairnessConfig(
            short_prompt="short", resident_prompt="resident", long_repeat=2,
            resident_delay=0.0, prefill_delay=0.0, join_timeout=5.0,
        )
        document, passed = probes.run_fairness_probe(
            "http://127.0.0.1:1",
            "demo",
            config,
            thresholds={"max_short_degradation_ratio": 3.0},
            stream_fn=fake_stream,
        )
        self.assertTrue(passed, document)
        self.assertEqual(document["schema"], probes.FAIRNESS_SCHEMA)
        self.assertEqual(document["summary"]["short_ttft_degradation_ratio"], 2.2)
        self.assertEqual(document["resident"]["itl_max_ms"], 42.0)
        self.assertEqual(len(calls), 4)
        serialized = json.dumps(document)
        self.assertNotIn("Write a detailed essay", serialized)
        self.assertNotIn("Say hello", serialized)

    def test_fairness_probe_timeout_is_recorded_as_error(self) -> None:
        release = threading.Event()

        def slow_stream(
            base_url, model, prompt, max_tokens, *, token=None, timeout=1.0
        ):
            del base_url, model, max_tokens, token, timeout
            if "Say hello" in prompt:
                return {"ttft_ms": 100.0, "itl_median_ms": 5.0, "itl_max_ms": 8.0}
            release.wait(5.0)
            return {"ttft_ms": 50.0, "itl_median_ms": 10.0, "itl_max_ms": 20.0}

        config = probes.FairnessConfig(
            short_prompt="Say hello in one short sentence.",
            resident_prompt="resident",
            long_repeat=1,
            resident_delay=0.0,
            prefill_delay=0.0,
            join_timeout=0.05,
        )
        try:
            document, passed = probes.run_fairness_probe(
                "http://127.0.0.1:1",
                "demo",
                config,
                stream_fn=slow_stream,
            )
        finally:
            release.set()
        self.assertFalse(passed)
        self.assertTrue(
            any("timed out" in error for error in document["summary"]["errors"]),
            document["summary"]["errors"],
        )

    def test_fairness_probe_without_first_token_timing_fails(self) -> None:
        def no_ttft(base_url, model, prompt, max_tokens, *, token=None, timeout=1.0):
            del base_url, model, prompt, max_tokens, token, timeout
            return {"ttft_ms": None}

        config = probes.FairnessConfig(
            short_prompt="short",
            resident_prompt="resident",
            long_repeat=1,
            resident_delay=0.0,
            prefill_delay=0.0,
            join_timeout=1.0,
        )
        document, passed = probes.run_fairness_probe(
            "http://127.0.0.1:1", "demo", config, stream_fn=no_ttft
        )
        self.assertFalse(passed)
        self.assertTrue(
            any("first-token" in error for error in document["summary"]["errors"]),
            document["summary"]["errors"],
        )

    def test_stream_metrics_rejects_error_frame_and_missing_done(self) -> None:
        class FakeSSE:
            def __init__(self, lines: list[bytes]) -> None:
                self.headers = {"Content-Type": "text/event-stream"}
                self._lines = lines

            def __enter__(self):
                return self

            def __exit__(self, *_args):
                return False

            def __iter__(self):
                return iter(self._lines)

        error_lines = [
            b'data: {"error": {"message": "boom"}}\n\n',
            b"data: [DONE]\n\n",
        ]
        with patch.object(
            probes.urllib.request, "urlopen", return_value=FakeSSE(error_lines)
        ):
            with self.assertRaisesRegex(RuntimeError, "serving stream failed"):
                probes.stream_metrics(self.url, "demo", "hi", 4, timeout=1.0)
        truncated_lines = [
            b'data: {"choices": [{"delta": {"content": "hi"}}]}\n\n',
        ]
        with patch.object(
            probes.urllib.request, "urlopen", return_value=FakeSSE(truncated_lines)
        ):
            with self.assertRaisesRegex(RuntimeError, r"without \[DONE\]"):
                probes.stream_metrics(self.url, "demo", "hi", 4, timeout=1.0)

    def test_ladder_prompt_is_deterministic_and_nonce_unique(self) -> None:
        a = probes.build_ladder_prompt(1024, "nonce-a", None)
        b = probes.build_ladder_prompt(1024, "nonce-b", None)
        again = probes.build_ladder_prompt(1024, "nonce-a", None)
        self.assertEqual(a, again)
        self.assertNotEqual(a, b)
        self.assertIn("nonce-a", a)
        self.assertGreater(len(a), 1024 * 4)

    def test_pp_ladder_dry_run_and_skip_semantics(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            prefix = Path(tmp) / "run"
            result = subprocess.run(
                [
                    sys.executable,
                    str(REPO_ROOT / "scripts" / "bench-probes.py"),
                    "pp-ladder",
                    "--base-url",
                    "http://127.0.0.1:1",
                    "--model",
                    "demo",
                    "--out",
                    str(prefix),
                    "--sizes",
                    "16,600,32",
                    "--context",
                    "1024",
                    "--dry-run",
                    "--nonce",
                    "n1",
                ],
                capture_output=True,
                text=True,
                check=False,
                timeout=30,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            rows = [
                json.loads(line)
                for line in Path(str(prefix) + "-ladder.jsonl").read_text(encoding="utf-8").splitlines()
            ]
        self.assertEqual([row["target"] for row in rows], [16, 600, 32])
        self.assertTrue(rows[1]["skipped"])
        self.assertNotEqual(rows[0]["prompt_sha256"], rows[2]["prompt_sha256"])

    def test_pp_ladder_and_decode_against_stub_server(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            prefix = Path(tmp) / "live"
            rows, ok = probes.run_pp_ladder(
                self.url,
                "demo-model",
                Path(str(prefix) + "-ladder.jsonl"),
                [16, 32],
                1024,
                settle=0.0,
                nonce="fixed",
                timeout=5.0,
            )
            self.assertTrue(ok, rows)
            self.assertEqual(len(rows), 2)
            self.assertEqual(rows[0]["prefill_tps"], 123.4)
            self.assertEqual(rows[0]["metrics_source"], "llama_timings")
            self.assertEqual(rows[0]["draft_tokens"], 2)
            self.assertEqual(rows[0]["draft_tokens_accepted"], 1)
            self.assertNotEqual(rows[0]["prompt_sha256"], rows[1]["prompt_sha256"])
            ladder_text = Path(str(prefix) + "-ladder.jsonl").read_text(encoding="utf-8")
            self.assertNotIn("some generated text", ladder_text)
            self.assertNotIn("Request fixed", ladder_text)

            decode_path = Path(str(prefix) + "-decode.jsonl")
            decode_rows, decode_ok = probes.run_decode_probe(
                self.url,
                "demo-model",
                decode_path,
                settle=0.0,
                nonce="fixed",
                max_tokens_limit=4,
                timeout=5.0,
            )
            self.assertTrue(decode_ok, decode_rows)
            self.assertEqual(
                [row["scen"] for row in decode_rows],
                ["prose", "fib", "json", "code", "repeat"],
            )
            self.assertEqual(decode_rows[0]["decode_tps"], 56.7)
            self.assertEqual(decode_rows[0]["completion_sha256"], probes.hashlib.sha256(b"some generated text").hexdigest())
            decode_text = decode_path.read_text(encoding="utf-8")
            self.assertNotIn("some generated text", decode_text)
        # Ladder used unique nonce prompts with zero cached tokens.
        ladder_requests = [r for r in ProbeHandler.requests if r["max_tokens"] == 1]
        self.assertEqual(len(ladder_requests), 2)
        self.assertNotEqual(
            ladder_requests[0]["messages"][0]["content"],
            ladder_requests[1]["messages"][0]["content"],
        )

    def test_stream_metrics_probe(self) -> None:
        metrics = probes.stream_metrics(self.url, "demo-model", "hi", 16, timeout=5.0)
        self.assertEqual(metrics["chunks"], 4)
        self.assertEqual(metrics["events"], 2)
        self.assertIsNotNone(metrics["ttft_ms"])
        self.assertEqual(metrics["completion_tokens"], 2)
        self.assertEqual(
            metrics["completion_sha256"],
            probes.hashlib.sha256(b"hello world").hexdigest(),
        )
        self.assertNotIn("hello", json.dumps(metrics))

    def test_cli_usage_errors(self) -> None:
        missing = subprocess.run(
            [
                sys.executable,
                str(REPO_ROOT / "scripts" / "bench-probes.py"),
                "fairness",
                "--model",
                "demo",
                "--token-env",
                "STRXD_MISSING_TOKEN_ENV",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(missing.returncode, 2)
        self.assertIn("not set", missing.stderr)
        bad_sizes = subprocess.run(
            [
                sys.executable,
                str(REPO_ROOT / "scripts" / "bench-probes.py"),
                "pp-ladder",
                "--model",
                "demo",
                "--out",
                "/tmp/never",
                "--sizes",
                "0",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(bad_sizes.returncode, 2)


if __name__ == "__main__":
    unittest.main()
