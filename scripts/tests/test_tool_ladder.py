#!/usr/bin/env python3
"""Tests for ``scripts/tool-ladder.py`` (MB-10) using fake clients/servers."""

from __future__ import annotations

import http.server
import importlib.util
import json
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "scripts" / "tool-ladder.py"

_spec = importlib.util.spec_from_file_location("tool_ladder", SCRIPT)
assert _spec is not None and _spec.loader is not None
ladder = importlib.util.module_from_spec(_spec)
sys.modules[_spec.name] = ladder
_spec.loader.exec_module(ladder)


def tool_response(name: str, arguments: dict | str):
    return {
        "choices": [
            {
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": None,
                    "tool_calls": [
                        {
                            "id": "call_1",
                            "type": "function",
                            "function": {
                                "name": name,
                                "arguments": arguments
                                if isinstance(arguments, str)
                                else json.dumps(arguments),
                            },
                        }
                    ],
                },
            }
        ],
        "usage": {
            "prompt_tokens": 128,
            "prompt_tokens_details": {"cached_tokens": 64},
        },
    }


class CheckTests(unittest.TestCase):
    def test_task_argument_checks(self):
        self.assertTrue(
            ladder.check(
                "weather", '{"city": "Taipei", "unit": "C"}'
            )[0]
        )
        self.assertFalse(ladder.check("weather", '{"city": "Oslo", "unit": "C"}')[0])
        self.assertFalse(ladder.check("weather", "not json")[0])
        self.assertFalse(ladder.check("weather", "[]")[0])
        self.assertTrue(
            ladder.check(
                "email",
                '{"to":"ops@example.com","subject":"disk full","body":"details"}',
            )[0]
        )
        self.assertFalse(
            ladder.check(
                "email", '{"to":"ops@example.com","subject":"disk full","body":" "}'
            )[0]
        )
        self.assertFalse(
            ladder.check(
                "email",
                '{"to":"ops@example.com.invalid","subject":"disk full","body":"x"}',
            )[0]
        )
        self.assertFalse(
            ladder.check(
                "email",
                '{"to":"ops@example.com","subject":"disk full","body":null}',
            )[0]
        )
        self.assertTrue(
            ladder.check(
                "email",
                '{"to":"Ops <ops@example.com>","subject":"disk full","body":"x"}',
            )[0]
        )
        self.assertTrue(
            ladder.check("search", '{"query":"cache eviction","limit":5}')[0]
        )
        self.assertFalse(
            ladder.check("search", '{"query":"cache eviction","limit":4}')[0]
        )
        self.assertFalse(ladder.check("unknown", "{}")[0])

    def test_cache_state_variants(self):
        self.assertEqual(
            ladder.cache_state(tool_response("get_weather", {})),
            ("openai-cached", 64),
        )
        self.assertEqual(
            ladder.cache_state(
                {"usage": {"mbufo": {"component_cache": {"reuse": "hit", "selected_tokens": 12}}}}
            ),
            ("hit", 12),
        )
        self.assertEqual(ladder.cache_state({}), ("?", 0))
        with self.assertRaises(ValueError):
            ladder.cache_state(
                {"usage": {"prompt_tokens_details": {"cached_tokens": "bad"}}}
            )
        with self.assertRaises(ValueError):
            ladder.cache_state({"usage": []})

    def test_run_ladder_records_pass_fail_and_uses_api_key(self):
        seen = []

        def fake_call(url, payload, headers, timeout):
            seen.append((url, payload, headers, timeout))
            task_text = payload["messages"][-1]["content"]
            if "Taipei" in task_text:
                return 0.01, tool_response(
                    "get_weather", {"city": "Taipei", "unit": "C"}
                )
            if "ops@example.com" in task_text:
                return 0.01, tool_response(
                    "send_email",
                    {"to": "ops@example.com", "subject": "disk full", "body": "db-7"},
                )
            return 0.01, tool_response(
                "search_docs", {"query": "KV cache eviction policy", "limit": 5}
            )

        report = ladder.run_ladder(
            url="http://example.invalid/v1/chat/completions",
            model="test-route",
            lengths=[0, 2000],
            reps=1,
            api_key="secret",
            call=fake_call,
        )
        self.assertEqual(report["schema"], "strixd.tool-ladder.v1")
        self.assertEqual(report["total"], 6)
        self.assertEqual(report["failed"], 0)
        self.assertEqual(seen[0][2]["Authorization"], "Bearer secret")
        self.assertEqual(seen[0][1]["model"], "test-route")
        self.assertEqual(seen[0][1]["temperature"], 0.0)
        self.assertEqual(report["by_cache"]["openai-cached"]["passed"], 6)

    def test_malformed_response_is_a_case_failure_and_continues(self):
        responses = [
            {"choices": [None]},
            {
                "choices": [
                    {
                        "message": {"tool_calls": "bad"},
                        "finish_reason": "stop",
                    }
                ]
            },
            tool_response("search_docs", {"query": "cache eviction", "limit": 5}),
        ]

        def fake_call(_url, _payload, _headers, _timeout):
            return 0.01, responses.pop(0)

        report = ladder.run_ladder(
            url="http://example.invalid/v1/chat/completions",
            model="test-route",
            lengths=[0],
            reps=1,
            call=fake_call,
        )
        self.assertEqual(report["total"], 3)
        self.assertEqual(report["failed"], 2)
        self.assertEqual(report["passed"], 1)
        details = [case["detail"] for case in report["cases"]]
        self.assertTrue(details[0].startswith("invalid response:"))
        self.assertTrue(details[1].startswith("invalid response:"))
        self.assertEqual(report["cases"][2]["ok"], True)

    def test_wrong_tool_or_content_fails(self):
        def bad_call(_url, payload, _headers, _timeout):
            if "Taipei" in payload["messages"][-1]["content"]:
                return 0.01, {
                    "choices": [
                        {
                            "finish_reason": "stop",
                            "message": {
                                "role": "assistant",
                                "content": "get_weather is in the text",
                            },
                        }
                    ]
                }
            return 0.01, tool_response(
                "send_email",
                {"to": "ops@example.com", "subject": "disk full", "body": "x"},
            )

        report = ladder.run_ladder(
            url="http://example.invalid/v1/chat/completions",
            model="test-route",
            lengths=[0],
            reps=1,
            call=bad_call,
        )
        self.assertEqual(report["failed"], 2)
        weather = [c for c in report["cases"] if c["task"] == "weather"][0]
        self.assertFalse(weather["ok"])
        self.assertIn("text-json", weather["detail"])


class CliTests(unittest.TestCase):
    def test_out_path_cannot_escape_cwd(self):
        with tempfile.TemporaryDirectory() as outer:
            root = Path(outer)
            cwd = root / "work"
            cwd.mkdir()
            result = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT),
                    "--model",
                    "test-route",
                    "--lengths",
                    "0",
                    "--dry-run",
                    "--out",
                    "../escape.json",
                ],
                cwd=cwd,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(result.returncode, 2)
            self.assertIn("escapes current directory", result.stderr)
            self.assertFalse((root / "escape.json").exists())

    def test_dry_run_and_http_mock(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "report.json"
            dry = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT),
                    "--model",
                    "test-route",
                    "--lengths",
                    "0,10",
                    "--dry-run",
                    "--out",
                    str(out),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(dry.returncode, 0, dry.stderr)
            self.assertIn("dry-run: 6 case", dry.stdout)
            report = json.loads(out.read_text(encoding="utf-8"))
            self.assertTrue(report["dry_run"])
            self.assertEqual(report["passed"], 0)
            self.assertEqual(report["planned"], 6)
            self.assertEqual(report["skipped"], 6)

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self):
                length = int(self.headers.get("Content-Length", "0"))
                request = json.loads(self.rfile.read(length))
                text = request["messages"][-1]["content"]
                if "Taipei" in text:
                    payload = tool_response(
                        "get_weather", {"city": "Taipei", "unit": "C"}
                    )
                elif "ops@example.com" in text:
                    payload = tool_response(
                        "send_email",
                        {
                            "to": "ops@example.com",
                            "subject": "disk full",
                            "body": "db-7",
                        },
                    )
                else:
                    payload = tool_response(
                        "search_docs",
                        {"query": "KV cache eviction policy", "limit": 5},
                    )
                body = json.dumps(payload).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, format, *args):  # noqa: A002
                return

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            port = server.server_address[1]
            result = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT),
                    "--url",
                    f"http://127.0.0.1:{port}/v1/chat/completions",
                    "--model",
                    "test-route",
                    "--lengths",
                    "0",
                    "--api-key-env",
                    "",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn("3/3 pass", result.stdout)
        finally:
            server.shutdown()
            server.server_close()


if __name__ == "__main__":
    unittest.main()
