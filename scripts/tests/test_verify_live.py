#!/usr/bin/env python3
"""Unit tests for the strixd live verification gate (no GPU/model needed).

Adapted from MBufo tests/tools/verify_live_gate_test.py (MIT, see
THIRD_PARTY_NOTICES.md), extended for strixd /healthz + management
endpoints, the unknown-vision probe, wrapper report checker compatibility,
and admin memory/slot checks.
"""

from __future__ import annotations

import base64
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO_ROOT / "scripts"))

from strixd_verify.client import ServerError, StreamResult, assemble_stream  # noqa: E402
from strixd_verify.live_gate import (  # noqa: E402
    REPORT_SCHEMA,
    GateFailure,
    assert_clean_text,
    compute_repetition_ratio,
    find_text_defect,
    make_split_png_b64,
    run_live_gate,
)


class FakeClient:
    """In-memory mock client exercising every live-gate branch."""

    base_url = "http://127.0.0.1:18080"

    def __init__(
        self,
        *,
        speculative_mode: str = "mtp",
        supports_images: bool | None = True,
        draft_tokens: int = 12,
        cached_tokens: int = 1000,
        vision_reply: str = "Left half is red, right half is blue.",
        leak_text: str | None = None,
        stalled: bool = False,
        memory_available: bool = True,
        memory_bytes: int = 1024 * 1024 * 1024,
        unknown_accepts: bool = False,
    ) -> None:
        self.speculative_mode = speculative_mode
        self.supports_images = supports_images
        self.draft_tokens = draft_tokens
        self.cached_tokens = cached_tokens
        self.vision_reply = vision_reply
        self.leak_text = leak_text
        self.stalled = stalled
        self.memory_available = memory_available
        self.memory_bytes = memory_bytes
        self.unknown_accepts = unknown_accepts
        self._cache_calls = 0

    def healthz(self) -> dict:
        return {"status": "ok", "service": "strixd", "embedded_ui": True}

    def health(self) -> dict:
        return self.healthz()

    def models(self) -> dict:
        entry: dict = {
            "id": "demo-model",
            "object": "model",
            "created": 0,
            "owned_by": "strixd",
        }
        if self.supports_images is not None:
            mods = ["text", "image"] if self.supports_images else ["text"]
            entry["architecture"] = {"input_modalities": mods}
        if self.speculative_mode != "unknown":
            entry["speculative_mode"] = self.speculative_mode
        return {"object": "list", "data": [entry]}

    def slots(self) -> dict:
        return {
            "slots": [
                {
                    "id": "demo-model",
                    "recipe_id": "demo/recipe",
                    "engine": "gufo",
                    "state": "running",
                    "pinned": False,
                    "pid": 1234,
                    "stalled": self.stalled,
                    "requests_served": 3,
                    "requests_failed": 0,
                }
            ],
            "tombstones": [],
        }

    def memory(self) -> dict:
        if not self.memory_available:
            raise ServerError(404, "no such route: /api/v1/memory")
        return {
            "live_used_bytes": self.memory_bytes,
            "estimated_used_bytes": self.memory_bytes,
            "headroom_bytes": 8 * 1024 * 1024 * 1024,
            "configured_max_bytes": 16 * 1024 * 1024 * 1024,
        }

    def _usage(self, prompt_tokens: int = 1200, comp: int = 8, cached: int = 0) -> dict:
        return {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": comp,
            "total_tokens": prompt_tokens + comp,
            "cached_tokens": cached,
            "prompt_tokens_details": {"cached_tokens": cached},
            "draft_tokens": self.draft_tokens,
            "draft_tokens_accepted": self.draft_tokens // 2,
        }

    def chat(self, payload: dict) -> dict:
        msg_content = payload["messages"][0]["content"]
        if isinstance(msg_content, list):
            if self.supports_images is False:
                raise ServerError(400, "model does not support images")
            if self.supports_images is None and not self.unknown_accepts:
                raise ServerError(400, "model does not support images")
            return {
                "choices": [
                    {
                        "finish_reason": "stop",
                        "message": {"content": self.vision_reply, "reasoning_content": ""},
                    }
                ],
                "usage": self._usage(256, 12),
            }
        text = str(msg_content)
        if "1234 + 5678" in text:
            reply = self.leak_text or "6912"
            return {
                "choices": [{"finish_reason": "stop", "message": {"content": reply}}],
                "usage": self._usage(32, 4),
            }
        if "春夏秋冬" in text:
            return {
                "choices": [
                    {
                        "finish_reason": "stop",
                        "message": {"content": "一年有春、夏、秋、冬四個季節。"},
                    }
                ],
                "usage": self._usage(40, 10),
            }
        if 's = "abc-xyz"' in text:
            return {
                "choices": [{"finish_reason": "stop", "message": {"content": "ABC-XYZ"}}],
                "usage": self._usage(48, 3),
            }
        if "is_even" in text:
            return {
                "choices": [
                    {
                        "finish_reason": "stop",
                        "message": {
                            "content": "def is_even(n):\n    return n % 2 == 0"
                        },
                    }
                ],
                "usage": self._usage(44, 14),
            }
        if "Count from 1 to 9" in text:
            return {
                "choices": [{"finish_reason": "stop", "message": {"content": "1 2 3 4"}}],
                "usage": self._usage(32, 4),
            }
        if payload.get("tool_choice") == "none":
            return {
                "choices": [
                    {
                        "finish_reason": "stop",
                        "message": {"content": "Cannot check live weather right now."},
                    }
                ],
                "usage": self._usage(40, 8),
            }
        if "Reference notes " in text:
            self._cache_calls += 1
            salt = text.split("Reference notes ", 1)[1].split(".", 1)[0]
            cached = 0 if self._cache_calls == 1 else self.cached_tokens
            ans = f"OK {salt}" if "reply with OK" in text else f"Reference {salt}"
            return {
                "choices": [{"finish_reason": "stop", "message": {"content": ans}}],
                "usage": self._usage(1200, 6, cached=cached),
            }
        return {
            "choices": [{"finish_reason": "stop", "message": {"content": "ok"}}],
            "usage": self._usage(),
        }

    def chat_stream(self, payload: dict) -> StreamResult:
        msgs = payload["messages"]
        if payload.get("max_tokens") == 8:
            return StreamResult("Once upon a", "", [], "length", self._usage(20, 8), True)
        if payload.get("tools"):
            if any(m.get("role") == "tool" for m in msgs):
                last_tool = [m for m in msgs if m.get("role") == "tool"][-1]["content"]
                if "Taipei" in last_tool:
                    return StreamResult(
                        "Taipei is 24 C and sunny.",
                        "",
                        [],
                        "stop",
                        self._usage(90, 8, cached=50),
                        True,
                    )
                tool_turns = sum(1 for m in msgs if m.get("role") == "tool")
                if tool_turns >= 2:
                    return StreamResult(
                        "Read 2 files.", "", [], "stop", self._usage(2500, 5, cached=1200), True
                    )
                call = {
                    "id": "call_2",
                    "type": "function",
                    "function": {"name": "read_file", "arguments": '{"path":"parts/b.txt"}'},
                }
                return StreamResult(
                    "", "", [call], "tool_calls", self._usage(1300, 6, cached=1100), True
                )
            user_text = str(msgs[-1]["content"])
            if "parts/a.txt" in user_text:
                call = {
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "read_file", "arguments": '{"path":"parts/a.txt"}'},
                }
                return StreamResult(
                    "", "", [call], "tool_calls", self._usage(80, 6, cached=0), True
                )
            call = {
                "id": "call_w",
                "type": "function",
                "function": {
                    "name": "get_weather",
                    "arguments": json.dumps({"city": "Taipei", "unit": "C"}),
                },
            }
            return StreamResult("", "", [call], "tool_calls", self._usage(60, 8), True)
        return StreamResult("Red, blue, green.", "", [], "stop", self._usage(20, 5), True)


class VerifyLiveGateTests(unittest.TestCase):
    def test_clean_text_catches_leaks_and_garble(self) -> None:
        self.assertIsNone(find_text_defect("All normal text 123."))
        self.assertIn("leaked control tag", find_text_defect("hi <|im_end|>"))
        self.assertIn("leaked control tag", find_text_defect("<｜DSML｜function_calls>"))
        self.assertIn("U+FFFD", find_text_defect("bad \ufffd char"))
        self.assertIn("private-use", find_text_defect("x \ue001 y"))
        with self.assertRaises(GateFailure):
            assert_clean_text("   ", "empty check")

    def test_assemble_stream_validates_frames(self) -> None:
        res = assemble_stream(
            [
                {"id": "1", "choices": [{"delta": {"role": "assistant", "content": "hi"}}]},
                {
                    "id": "1",
                    "choices": [
                        {
                            "delta": {
                                "tool_calls": [
                                    {
                                        "index": 0,
                                        "id": "c1",
                                        "function": {"name": "f", "arguments": '{"a":'},
                                    }
                                ]
                            }
                        }
                    ],
                },
                {
                    "id": "1",
                    "choices": [
                        {
                            "delta": {
                                "tool_calls": [
                                    {"index": 0, "function": {"arguments": "1}"}}
                                ]
                            },
                            "finish_reason": "tool_calls",
                        }
                    ],
                },
                {"id": "1", "choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 2}},
                "[DONE]",
            ]
        )
        self.assertEqual(res.finish_reason, "tool_calls")
        self.assertEqual(res.tool_calls[0]["function"]["arguments"], '{"a":1}')

    def test_assemble_stream_rejects_protocol_violations(self) -> None:
        good_chunk = {"id": "1", "choices": [{"delta": {"role": "assistant", "content": "hi"}}]}
        finish = {"id": "1", "choices": [{"delta": {}, "finish_reason": "stop"}]}
        usage = {"id": "1", "choices": [], "usage": {"prompt_tokens": 1, "completion_tokens": 1}}
        with self.assertRaisesRegex(ValueError, r"\[DONE\]"):
            assemble_stream([good_chunk, finish, usage])
        with self.assertRaisesRegex(ValueError, "assistant role"):
            assemble_stream(
                [{"id": "1", "choices": [{"delta": {"content": "hi"}}]}, finish, usage, "[DONE]"]
            )
        with self.assertRaisesRegex(ValueError, "exactly one finish_reason"):
            assemble_stream([good_chunk, finish, finish, usage, "[DONE]"])
        with self.assertRaisesRegex(ValueError, "empty choices"):
            assemble_stream(
                [
                    good_chunk,
                    {"id": "1", "choices": [{"delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 1}},
                    "[DONE]",
                ]
            )
        with self.assertRaisesRegex(ValueError, "chunk ids differ"):
            assemble_stream(
                [
                    good_chunk,
                    {"id": "2", "choices": [{"delta": {}, "finish_reason": "stop"}]},
                    usage,
                    "[DONE]",
                ]
            )

    def test_png_generator_produces_valid_png_header(self) -> None:
        raw = base64.b64decode(make_split_png_b64())
        self.assertTrue(raw.startswith(b"\x89PNG\r\n\x1a\n"))

    def test_full_gate_passes_healthy_server(self) -> None:
        report = run_live_gate(FakeClient(), "demo-model")
        self.assertTrue(report.passed, [r for r in report.results if r.status == "FAIL"])
        document = report.to_dict()
        self.assertEqual(document["schema"], REPORT_SCHEMA)
        self.assertEqual(document["summary"]["total"], len(document["rows"]))
        self.assertEqual(
            [row["name"] for row in document["rows"]],
            ["discovery", "text", "tools", "cache", "vision", "draft", "admin"],
        )
        self.assertTrue(all(row["status"] == "pass" for row in document["rows"]))

    def test_wrapper_report_is_consumed_by_check_gate_report(self) -> None:
        report = run_live_gate(FakeClient(), "demo-model", suites=("discovery", "text"))
        document = report.to_dict()
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "live.json"
            path.write_text(json.dumps(document), encoding="utf-8")
            ok = subprocess.run(
                [
                    sys.executable,
                    str(REPO_ROOT / "scripts" / "check-gate-report.py"),
                    str(path),
                    "--require",
                    "discovery",
                    "--require",
                    "text",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            bad = subprocess.run(
                [
                    sys.executable,
                    str(REPO_ROOT / "scripts" / "check-gate-report.py"),
                    str(path),
                    "--require",
                    "discovery",
                    "--require",
                    "missing-suite",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
        self.assertEqual(ok.returncode, 0, ok.stdout + ok.stderr)
        self.assertEqual(bad.returncode, 1, bad.stdout + bad.stderr)
        self.assertIn("missing-suite", bad.stderr)

    def test_draft_gate_fails_when_speculative_loaded_but_zero_drafts(self) -> None:
        report = run_live_gate(FakeClient(speculative_mode="mtp", draft_tokens=0), "demo-model")
        self.assertFalse(report.passed)
        failed = [r for r in report.results if r.status == "FAIL"]
        self.assertEqual([r.suite for r in failed], ["draft"])

    def test_draft_gate_skips_when_mode_unknown_and_no_counters(self) -> None:
        # A SKIP-only run has zero PASS results and must not be passed.
        report = run_live_gate(
            FakeClient(speculative_mode="unknown", draft_tokens=0),
            "demo-model",
            suites=("draft",),
        )
        self.assertFalse(report.passed)
        self.assertEqual(report.results[-1].status, "SKIP")
        document = report.to_dict()
        self.assertFalse(document["passed"])
        self.assertEqual(document["rows"][0]["status"], "skip")

    def test_mixed_pass_and_skip_gate_report_still_passes(self) -> None:
        report = run_live_gate(
            FakeClient(speculative_mode="unknown", draft_tokens=0),
            "demo-model",
            suites=("discovery", "draft"),
        )
        self.assertTrue(report.passed)
        self.assertEqual(report.results[-1].status, "SKIP")
        self.assertTrue(report.to_dict()["passed"])

    def test_cli_skip_only_run_exits_nonzero(self) -> None:
        result = subprocess.run(
            [
                sys.executable,
                str(REPO_ROOT / "scripts" / "verify-live.py"),
                "--url",
                "http://127.0.0.1:1",
                "--model",
                "demo-model",
                "--suites",
                "draft",
            ],
            capture_output=True,
            text=True,
            check=False,
            timeout=30,
        )
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("SUMMARY demo-model: FAIL", result.stdout)

    def test_cache_gate_fails_when_no_reuse(self) -> None:
        report = run_live_gate(FakeClient(cached_tokens=0), "demo-model", suites=("discovery", "cache"))
        self.assertFalse(report.passed)
        self.assertTrue(any(r.suite == "cache" and r.status == "FAIL" for r in report.results))

    def test_zh_and_code_gates_fail_on_wrong_answer(self) -> None:
        client = FakeClient()
        orig_chat = client.chat

        def bad_zh_chat(payload: dict) -> dict:
            text = str(payload["messages"][0]["content"])
            if "春夏秋冬" in text:
                return {
                    "choices": [{"finish_reason": "stop", "message": {"content": "Four seasons."}}],
                    "usage": client._usage(30, 3),
                }
            return orig_chat(payload)

        client.chat = bad_zh_chat  # type: ignore[method-assign]
        report = run_live_gate(client, "demo-model", suites=("discovery", "text"))
        self.assertFalse(report.passed)
        failed = [r.name for r in report.results if r.status == "FAIL"]
        self.assertEqual(failed, ["chat_zh_fact"])

    def test_text_only_vision_rejection_passes_on_4xx(self) -> None:
        report = run_live_gate(
            FakeClient(supports_images=False),
            "demo-model",
            suites=("discovery", "vision"),
        )
        self.assertTrue(report.passed)

    def test_unknown_vision_capability_probes_and_accepts_clean_rejection(self) -> None:
        report = run_live_gate(
            FakeClient(supports_images=None, unknown_accepts=False),
            "demo-model",
            suites=("discovery", "vision"),
        )
        self.assertTrue(report.passed, [r for r in report.results if r.status == "FAIL"])
        self.assertIn("capability unknown", report.results[-1].detail)

    def test_unknown_vision_capability_accepts_verified_image_reply(self) -> None:
        report = run_live_gate(
            FakeClient(supports_images=None, unknown_accepts=True),
            "demo-model",
            suites=("discovery", "vision"),
        )
        self.assertTrue(report.passed)
        self.assertIn("recognized red+blue", report.results[-1].detail)

    def test_expected_vision_on_fails_for_text_only_metadata(self) -> None:
        report = run_live_gate(
            FakeClient(supports_images=False),
            "demo-model",
            suites=("discovery", "vision"),
            expect_vision="on",
        )
        self.assertFalse(report.passed)
        self.assertTrue(any(r.suite == "vision" and r.status == "FAIL" for r in report.results))

    def test_expected_vision_on_fails_when_unknown_metadata_rejects_image(self) -> None:
        report = run_live_gate(
            FakeClient(supports_images=None, unknown_accepts=False),
            "demo-model",
            suites=("discovery", "vision"),
            expect_vision="on",
        )
        self.assertFalse(report.passed)
        self.assertTrue(any(r.suite == "vision" and r.status == "FAIL" for r in report.results))

    def test_cache_gate_fails_on_empty_reply(self) -> None:
        client = FakeClient()

        def empty_a_chat(payload: dict) -> dict:
            response = FakeClient.chat(client, payload)
            message = str(payload["messages"][0]["content"])
            if "Reference notes " in message and "reply with OK" in message:
                response["choices"][0]["message"]["content"] = ""
            return response

        client.chat = empty_a_chat  # type: ignore[method-assign]
        report = run_live_gate(client, "demo-model", suites=("cache",))
        self.assertFalse(report.passed)
        self.assertTrue(any(r.suite == "cache" and r.status == "FAIL" for r in report.results))

    def test_admin_matches_percent_encoded_slot_id(self) -> None:
        class EncodedSlotClient(FakeClient):
            def models(self) -> dict:
                listing = super().models()
                listing["data"][0]["id"] = "org/model:tag"
                return listing

            def slots(self) -> dict:
                return {
                    "slots": [
                        {
                            "id": "org%2Fmodel%3Atag",
                            "state": "running",
                            "stalled": False,
                            "pid": 1234,
                        }
                    ],
                    "tombstones": [],
                }

        report = run_live_gate(
            EncodedSlotClient(),
            "org/model:tag",
            suites=("discovery", "admin"),
        )
        self.assertTrue(report.passed, report.results)
        admin = [r for r in report.results if r.suite == "admin"]
        self.assertEqual(admin[0].status, "PASS")

    def test_leaked_tag_fails_text_gate(self) -> None:
        report = run_live_gate(
            FakeClient(leak_text="6912 <|message_model|>"),
            "demo-model",
            suites=("discovery", "text"),
        )
        self.assertFalse(report.passed)

    def test_repetition_defect_catches_loop_and_allows_normal_prose(self) -> None:
        loop_en = " ".join(["the output repeats here"] * 12)
        loop_zh = "這段文字一直在重複。" * 6
        self.assertIsNotNone(find_text_defect(loop_en))
        self.assertIsNotNone(find_text_defect(loop_zh))
        prose = (
            "Modern compilers split frontend parsing from intermediate representation "
            "lowering and target machine code emission so each backend can evolve independently."
        )
        self.assertIsNone(find_text_defect(prose))
        rep, total = compute_repetition_ratio(loop_en)
        self.assertGreater(rep, 0.45)
        self.assertGreaterEqual(total, 20)

    def test_cache_gate_fails_when_recompute_ratio_exceeded(self) -> None:
        report = run_live_gate(
            FakeClient(cached_tokens=800),
            "demo-model",
            suites=("discovery", "cache"),
            max_recompute_ratio=0.25,
        )
        self.assertFalse(report.passed)
        failed = [r for r in report.results if r.suite == "cache" and r.status == "FAIL"]
        self.assertTrue(failed)
        self.assertIn("recompute ratio", failed[0].detail)

    def test_admin_memory_bound_and_stalled_slot_failures(self) -> None:
        over = run_live_gate(
            FakeClient(memory_bytes=900 * 1024 * 1024),
            "demo-model",
            suites=("discovery", "admin"),
            max_live_used_mib=512,
        )
        self.assertFalse(over.passed)
        self.assertIn("exceeds max", over.results[-1].detail)

        stalled = run_live_gate(
            FakeClient(stalled=True),
            "demo-model",
            suites=("discovery", "admin"),
        )
        self.assertFalse(stalled.passed)
        self.assertIn("stalled", stalled.results[-1].detail)

    def test_admin_tolerates_missing_memory_endpoint(self) -> None:
        report = run_live_gate(
            FakeClient(memory_available=False),
            "demo-model",
            suites=("discovery", "admin"),
        )
        self.assertTrue(report.passed, report.results)
        self.assertIn("memory status unavailable", report.results[-1].detail)

    def test_server_log_audit_flags_rust_panic(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "server.log"
            log.write_text("INFO started\nthread 'main' panicked at boom\n", encoding="utf-8")
            report = run_live_gate(
                FakeClient(),
                "demo-model",
                suites=("discovery", "cache"),
                server_log=log,
            )
            self.assertFalse(report.passed)
            audit = [r for r in report.results if r.name == "server_log_audit"]
            self.assertEqual(audit[0].status, "FAIL")
            self.assertIn("panicked at", audit[0].detail)

    def test_cli_usage_errors_exit_2(self) -> None:
        bad_suite = subprocess.run(
            [
                sys.executable,
                str(REPO_ROOT / "scripts" / "verify-live.py"),
                "--suites",
                "bogus",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(bad_suite.returncode, 2)
        missing_env = subprocess.run(
            [
                sys.executable,
                str(REPO_ROOT / "scripts" / "verify-live.py"),
                "--token-env",
                "STRXD_TEST_TOKEN_MISSING",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(missing_env.returncode, 2)
        self.assertIn("not set", missing_env.stderr)


if __name__ == "__main__":
    unittest.main()
