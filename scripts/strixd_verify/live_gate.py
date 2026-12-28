# Adapted from MBufo (dardeaw/MBufo, MIT License, Copyright (c) 2026 gufo
# contributors) at commit 235c2736e5a3eb2a1a9e14245f09733e7db81d3b:
# tools/mbufo/verify/checks.py. Changes for strixd: /healthz, bearer auth,
# management /api/v1/slots + /api/v1/memory instead of /admin/models,
# unknown-vision capability probe (MBufo called a non-existent
# client.get_json method), dropped MBufo-only server-log regexes, and
# strixd.live-gate.v1 wrapper rows/summary for check-gate-report.py.
# See THIRD_PARTY_NOTICES.md.

"""Modular live-server verification gates for strixd."""

from __future__ import annotations

import json
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable

from .client import (
    LiveClient,
    ServerError,
    extract_cached_tokens,
    extract_draft_counts,
)
from .report import build_wrapper, utc_now_rfc3339
from .text import (
    GateFailure,
    assert_clean_text,
    compute_repetition_ratio,
    find_text_defect,  # noqa: F401 (re-exported for tests/CLI users)
    make_split_png_b64,
    words as _words,
)

ALL_SUITES = ("discovery", "text", "tools", "cache", "vision", "draft", "admin")
REPORT_SCHEMA = "strixd.live-gate.v1"


def slot_id_for_assignment(name: str) -> str:
    """Mirror strixd's injective slot-id encoding for Assignment names.

    strixd stores Slots under `slot_id_for_assignment(name)`: ASCII
    alphanumerics plus `-_.` pass through, every other UTF-8 byte is
    percent-encoded in uppercase. Matching the raw assignment name alone
    misses slots for names containing `/` or `:`.
    """
    parts: list[str] = []
    for byte in name.encode("utf-8"):
        if (
            48 <= byte <= 57
            or 65 <= byte <= 90
            or 97 <= byte <= 122
            or byte in (45, 46, 95)
        ):
            parts.append(chr(byte))
        else:
            parts.append(f"%{byte:02X}")
    return "".join(parts)

WEATHER_TOOL = {
    "type": "function",
    "function": {
        "name": "get_weather",
        "description": "Get the current weather for a city.",
        "parameters": {
            "type": "object",
            "properties": {
                "city": {"type": "string"},
                "unit": {"type": "string", "enum": ["C", "F"]},
            },
            "required": ["city", "unit"],
        },
    },
}

READ_TOOL = {
    "type": "function",
    "function": {
        "name": "read_file",
        "description": "Read a text file and return its contents.",
        "parameters": {
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"],
        },
    },
}


@dataclass
class GateResult:
    """Outcome of a single verification check."""

    suite: str
    name: str
    status: str  # PASS | FAIL | SKIP
    elapsed_s: float
    detail: str
    metrics: dict[str, Any] = field(default_factory=dict)


@dataclass
class GateReport:
    """Full live-gate verification report for one served model."""

    url: str
    model: str
    results: list[GateResult] = field(default_factory=list)
    draft_tokens: int = 0
    draft_tokens_accepted: int = 0
    speculative_mode: str = "unknown"
    supports_images: bool | None = None
    evaluated_at: str = field(default_factory=utc_now_rfc3339)

    @property
    def passed(self) -> bool:
        # Zero-PASS / all-SKIP runs are not passes; at least one check
        # must actually PASS and none may FAIL.
        return any(r.status == "PASS" for r in self.results) and all(
            r.status != "FAIL" for r in self.results
        )

    def suite_rows(self) -> list[dict[str, Any]]:
        order: list[str] = []
        for result in self.results:
            if result.suite not in order:
                order.append(result.suite)
        rows: list[dict[str, Any]] = []
        for suite in order:
            members = [r for r in self.results if r.suite == suite]
            fails = [r for r in members if r.status == "FAIL"]
            passes = [r for r in members if r.status == "PASS"]
            skips = [r for r in members if r.status == "SKIP"]
            if fails:
                status = "fail"
                detail = f"{len(fails)}/{len(members)} check(s) failed: {fails[0].name}: {fails[0].detail}"
            elif not passes:
                status = "skip"
                detail = f"{len(skips)} check(s) skipped: {skips[0].detail}"
            else:
                status = "pass"
                detail = f"{len(passes)} passed"
                if skips:
                    detail += f", {len(skips)} skipped"
            rows.append(
                {
                    "name": suite,
                    "status": status,
                    "detail": detail[:500],
                }
            )
        return rows

    def to_dict(self) -> dict[str, Any]:
        return build_wrapper(
            self.suite_rows(),
            schema=REPORT_SCHEMA,
            evaluated_at=self.evaluated_at,
            extra={
                "url": self.url,
                "model": self.model,
                "speculative_mode": self.speculative_mode,
                "supports_images": self.supports_images,
                "draft_tokens": self.draft_tokens,
                "draft_tokens_accepted": self.draft_tokens_accepted,
                "results": [
                    {
                        "suite": r.suite,
                        "name": r.name,
                        "status": r.status,
                        "elapsed_s": round(r.elapsed_s, 3),
                        "detail": r.detail,
                        "metrics": r.metrics,
                    }
                    for r in self.results
                ],
            },
        )


def combined_report(reports: list[GateReport]) -> dict[str, Any]:
    """Build one wrapper report when multiple models are verified."""
    rows: list[dict[str, Any]] = []
    for report in reports:
        for row in report.suite_rows():
            tagged = dict(row)
            tagged["name"] = f"{report.model}:{row['name']}"
            rows.append(tagged)
    return build_wrapper(
        rows,
        schema=REPORT_SCHEMA,
        extra={
            "reports": [report.to_dict() for report in reports],
        },
    )


def _check_weather_call(call: dict[str, Any]) -> dict[str, Any]:
    fn = call.get("function") or {}
    name = fn.get("name", "")
    if name != "get_weather":
        raise GateFailure(f"expected tool 'get_weather', got {name!r}")
    raw_args = fn.get("arguments", "")
    try:
        args = json.loads(raw_args) if isinstance(raw_args, str) else raw_args
    except ValueError as exc:
        raise GateFailure(f"invalid tool JSON arguments {raw_args!r}: {exc}") from exc
    if not isinstance(args, dict):
        raise GateFailure(f"tool arguments must be JSON object, got {type(args).__name__}")
    city = str(args.get("city", ""))
    unit = str(args.get("unit", ""))
    if "taipei" not in city.lower():
        raise GateFailure(f"expected city Taipei, got {args!r}")
    if unit != "C":
        raise GateFailure(f"expected unit 'C', got {args!r}")
    return args


class _SkipCase(Exception):
    """Internal signal for non-applicable optional checks."""


class _Runner:
    def __init__(
        self,
        client: LiveClient,
        model: str,
        report: GateReport,
        expect_speculative: str = "auto",
        expect_vision: str = "auto",
        max_tokens: int = 1024,
        cache_words: int = 1450,
        max_recompute_ratio: float = 0.25,
        server_log: Path | None = None,
        max_live_used_mib: int | None = None,
    ) -> None:
        self.client = client
        self.model = model
        self.report = report
        self.expect_speculative = expect_speculative
        self.expect_vision = expect_vision
        self.max_tokens = max_tokens
        self.cache_words = cache_words
        self.max_recompute_ratio = max_recompute_ratio
        self.server_log = server_log
        self.max_live_used_mib = max_live_used_mib
        self.admin_snapshot: dict[str, Any] | None = None
        self.admin_error: str | None = None

    def _track_usage(self, usage: dict[str, Any] | None) -> None:
        p, a = extract_draft_counts(usage)
        self.report.draft_tokens += p
        self.report.draft_tokens_accepted += a

    def _run_case(
        self,
        suite: str,
        name: str,
        fn: Callable[[], tuple[str, dict[str, Any]] | str],
    ) -> None:
        t0 = time.monotonic()
        try:
            out = fn()
            if isinstance(out, tuple):
                detail, metrics = out
            else:
                detail, metrics = out, {}
            self.report.results.append(
                GateResult(suite, name, "PASS", time.monotonic() - t0, detail, metrics)
            )
        except _SkipCase as skip:
            self.report.results.append(
                GateResult(suite, name, "SKIP", time.monotonic() - t0, str(skip))
            )
        except Exception as exc:  # noqa: BLE001 - one failed check must not abort the run
            self.report.results.append(
                GateResult(suite, name, "FAIL", time.monotonic() - t0, str(exc))
            )

    def run_discovery(self) -> None:
        def _probe() -> tuple[str, dict[str, Any]]:
            health = self.client.healthz()
            if health.get("status") != "ok":
                raise GateFailure(f"/healthz unexpected: {health!r}")
            if health.get("service") not in (None, "strixd"):
                raise GateFailure(f"/healthz service unexpected: {health!r}")
            listing = self.client.models()
            entries = [m for m in listing.get("data", []) if m.get("id") == self.model]
            if not entries:
                raise GateFailure(f"model {self.model!r} missing from /v1/models")
            entry = entries[0]
            modalities = None
            if isinstance(entry.get("architecture"), dict):
                modalities = entry["architecture"].get("input_modalities")
            if modalities is None:
                modalities = entry.get("input_modalities")
            if isinstance(modalities, list):
                self.report.supports_images = "image" in modalities
            elif isinstance(entry.get("supports_images"), bool):
                self.report.supports_images = entry["supports_images"]

            # Management endpoints are optional: the live gate still runs
            # discovery/text/etc. against /v1/* with only an API key.
            try:
                slots = self.client.slots()
                self.admin_snapshot = slots
            except ServerError as exc:
                self.admin_error = f"GET /api/v1/slots failed: {exc}"
                slots = None

            capabilities = entry.get("capabilities")
            cap_spec = (
                capabilities.get("speculative_mode")
                if isinstance(capabilities, dict)
                else None
            )
            spec_mode = str(
                entry.get("speculative_mode") or cap_spec or "unknown"
            )
            kv = str(entry.get("kv_cache_quant") or "unknown")
            ctx = entry.get("context_length")
            if slots is not None:
                slot_ids = {self.model, slot_id_for_assignment(self.model)}
                for row in slots.get("slots") or []:
                    if row.get("id") in slot_ids:
                        spec_mode = str(row.get("speculative_mode") or spec_mode)
                        kv = str(row.get("kv_cache_quant") or kv)
                        ctx = row.get("context_length", ctx)
                        break
            self.report.speculative_mode = spec_mode
            if (
                self.expect_speculative != "auto"
                and spec_mode != "unknown"
                and spec_mode != self.expect_speculative
            ):
                raise GateFailure(
                    f"expected speculative_mode={self.expect_speculative!r}, "
                    f"loaded {spec_mode!r}"
                )
            return (
                f"ctx={ctx} kv={kv} spec={spec_mode} modalities={modalities}",
                {
                    "context_length": ctx,
                    "kv_cache_quant": kv,
                    "speculative_mode": spec_mode,
                    "input_modalities": modalities,
                },
            )

        self._run_case("discovery", "health_and_metadata", _probe)

    def run_text(self) -> None:
        def _nonstream() -> str:
            resp = self.client.chat(
                {
                    "model": self.model,
                    "temperature": 0,
                    "max_tokens": self.max_tokens,
                    "messages": [
                        {
                            "role": "user",
                            "content": "Compute 1234 + 5678. Reply with just the number.",
                        }
                    ],
                }
            )
            self._track_usage(resp.get("usage"))
            choice = resp["choices"][0]
            msg = choice["message"]
            content = msg.get("content") or ""
            reasoning = msg.get("reasoning_content") or ""
            assert_clean_text(reasoning, "nonstream reasoning", allow_empty=True)
            assert_clean_text(content, "nonstream content")
            if "6912" not in content:
                raise GateFailure(f"expected 6912 in {content!r}")
            return f"finish={choice.get('finish_reason')}"

        def _stream(temp: float, prompt: str, label: str) -> str:
            st = self.client.chat_stream(
                {
                    "model": self.model,
                    "temperature": temp,
                    "top_p": 0.95 if temp > 0 else 1.0,
                    "max_tokens": self.max_tokens,
                    "messages": [{"role": "user", "content": prompt}],
                }
            )
            self._track_usage(st.usage)
            assert_clean_text(st.reasoning, f"{label} reasoning", allow_empty=True)
            assert_clean_text(st.content, f"{label} content")
            if st.finish_reason != "stop":
                raise GateFailure(f"expected finish=stop, got {st.finish_reason!r}")
            tokens = (st.usage or {}).get("completion_tokens")
            return f"finish={st.finish_reason} tokens={tokens}"

        def _stop() -> str:
            resp = self.client.chat(
                {
                    "model": self.model,
                    "temperature": 0,
                    "max_tokens": self.max_tokens,
                    "stop": ["5"],
                    "messages": [
                        {
                            "role": "user",
                            "content": "Count from 1 to 9 separated by spaces, nothing else.",
                        }
                    ],
                }
            )
            self._track_usage(resp.get("usage"))
            choice = resp["choices"][0]
            msg = choice["message"]
            content = msg.get("content") or ""
            assert_clean_text(msg.get("reasoning_content") or "", "stop reasoning", allow_empty=True)
            assert_clean_text(content, "stop content", allow_empty=True)
            if "5" in content:
                raise GateFailure(f"stop sequence '5' leaked into content: {content!r}")
            if choice.get("finish_reason") != "stop":
                raise GateFailure(f"expected finish=stop, got {choice.get('finish_reason')!r}")
            return "stop sequence honoured"

        def _max_tokens() -> str:
            st = self.client.chat_stream(
                {
                    "model": self.model,
                    "temperature": 0,
                    "max_tokens": 8,
                    "messages": [
                        {
                            "role": "user",
                            "content": "Write a long story about a lighthouse keeper.",
                        }
                    ],
                }
            )
            self._track_usage(st.usage)
            assert_clean_text(st.reasoning, "max_tokens reasoning", allow_empty=True)
            assert_clean_text(st.content, "max_tokens content", allow_empty=True)
            comp = (st.usage or {}).get("completion_tokens", 0)
            if st.finish_reason != "length" or comp > 8:
                raise GateFailure(
                    f"expected finish=length and completion_tokens<=8, got "
                    f"finish={st.finish_reason!r} comp={comp}"
                )
            return f"finish=length completion_tokens={comp}"

        def _exact_contains(prompt: str, expected_parts: tuple[str, ...], label: str) -> str:
            resp = self.client.chat(
                {
                    "model": self.model,
                    "temperature": 0,
                    "max_tokens": self.max_tokens,
                    "messages": [{"role": "user", "content": prompt}],
                }
            )
            self._track_usage(resp.get("usage"))
            choice = resp["choices"][0]
            msg = choice["message"]
            content = msg.get("content") or ""
            reasoning = msg.get("reasoning_content") or ""
            assert_clean_text(reasoning, f"{label} reasoning", allow_empty=True)
            assert_clean_text(content, f"{label} content")
            if choice.get("finish_reason") != "stop":
                raise GateFailure(
                    f"{label} expected finish=stop, got {choice.get('finish_reason')!r}"
                )
            missing = [p for p in expected_parts if p not in content]
            if missing:
                raise GateFailure(f"{label} missing expected {missing!r} in {content!r}")
            rep, grams = compute_repetition_ratio(content)
            return (
                f"finish=stop matched={len(expected_parts)}/{len(expected_parts)} "
                f"rep={rep:.2f} (n={grams})"
            )

        self._run_case("text", "chat_nonstream_greedy", _nonstream)
        self._run_case(
            "text",
            "chat_zh_fact",
            lambda: _exact_contains(
                "請用繁體中文簡短回答：一年有哪四個季節？請包含「春夏秋冬」四個字。",
                ("春", "夏", "秋", "冬"),
                "zh_fact",
            ),
        )
        self._run_case(
            "text",
            "chat_code_trace",
            lambda: _exact_contains(
                "What does this Python snippet print? Reply with just the output.\n"
                "```python\ns = \"abc-xyz\"\nprint(s.upper())\n```",
                ("ABC-XYZ",),
                "code_trace",
            ),
        )
        self._run_case(
            "text",
            "chat_code_write",
            lambda: _exact_contains(
                "Write a minimal Python function named `is_even(n)` that returns "
                "True if n is even and False otherwise.",
                ("def is_even", "return"),
                "code_write",
            ),
        )
        self._run_case(
            "text",
            "chat_stream_greedy",
            lambda: _stream(0.0, "Say hello in five words.", "stream_greedy"),
        )
        self._run_case(
            "text",
            "chat_stream_sampled",
            lambda: _stream(0.4, "Name three colours, comma separated.", "stream_sampled"),
        )
        self._run_case("text", "stop_sequence", _stop)
        self._run_case("text", "max_tokens", _max_tokens)

    def run_tools(self) -> None:
        weather_msgs = [
            {
                "role": "system",
                "content": "You have tools. Call get_weather when asked about weather.",
            },
            {
                "role": "user",
                "content": "What is the weather in Taipei right now? Use Celsius.",
            },
        ]
        captured_call: dict[str, Any] = {}

        def _noop() -> str:
            resp = self.client.chat(
                {
                    "model": self.model,
                    "temperature": 0,
                    "max_tokens": self.max_tokens,
                    "tools": [WEATHER_TOOL],
                    "tool_choice": "none",
                    "messages": [
                        {
                            "role": "user",
                            "content": "Check the weather in Taipei or explain you cannot check right now.",
                        }
                    ],
                }
            )
            self._track_usage(resp.get("usage"))
            choice = resp["choices"][0]
            msg = choice["message"]
            tcs = msg.get("tool_calls") or []
            if tcs or choice.get("finish_reason") == "tool_calls":
                raise GateFailure(f"tool_choice=none emitted tool call: {tcs!r}")
            assert_clean_text(
                msg.get("reasoning_content") or "", "tools_noop reasoning", allow_empty=True
            )
            assert_clean_text(msg.get("content") or "", "tools_noop content")
            return "tool_choice=none suppressed calls"

        def _tool_stream(temp: float, label: str) -> str:
            st = self.client.chat_stream(
                {
                    "model": self.model,
                    "temperature": temp,
                    "max_tokens": self.max_tokens,
                    "tools": [WEATHER_TOOL],
                    "tool_choice": "auto",
                    "messages": weather_msgs,
                }
            )
            self._track_usage(st.usage)
            assert_clean_text(st.reasoning, f"{label} reasoning", allow_empty=True)
            assert_clean_text(st.content, f"{label} content", allow_empty=True)
            if st.reasoning.rstrip().endswith("get_weather"):
                raise GateFailure("tool name leaked into reasoning_content")
            if st.finish_reason != "tool_calls" or len(st.tool_calls) != 1:
                raise GateFailure(
                    f"expected 1 tool_call & finish=tool_calls, got "
                    f"n={len(st.tool_calls)} finish={st.finish_reason!r} "
                    f"content={st.content[:120]!r}"
                )
            args = _check_weather_call(st.tool_calls[0])
            captured_call["call"] = st.tool_calls[0]
            return f"args={json.dumps(args)}"

        def _roundtrip() -> str:
            call = captured_call.get("call") or {
                "id": "call_gate_1",
                "type": "function",
                "function": {
                    "name": "get_weather",
                    "arguments": '{"city":"Taipei","unit":"C"}',
                },
            }
            msgs = weather_msgs + [
                {"role": "assistant", "content": None, "tool_calls": [call]},
                {
                    "role": "tool",
                    "tool_call_id": call.get("id") or "call_gate_1",
                    "name": "get_weather",
                    "content": json.dumps(
                        {"city": "Taipei", "temperature_c": 24, "condition": "sunny"}
                    ),
                },
            ]
            st = self.client.chat_stream(
                {
                    "model": self.model,
                    "temperature": 0,
                    "max_tokens": self.max_tokens,
                    "tools": [WEATHER_TOOL],
                    "messages": msgs,
                }
            )
            self._track_usage(st.usage)
            assert_clean_text(st.reasoning, "roundtrip reasoning", allow_empty=True)
            assert_clean_text(st.content, "roundtrip content")
            if st.finish_reason != "stop":
                raise GateFailure(f"roundtrip finish_reason={st.finish_reason!r}")
            if "24" not in st.content:
                raise GateFailure(f"expected '24' in roundtrip reply: {st.content!r}")
            return "tool result round-trip ok"

        self._run_case("tools", "tools_noop", _noop)
        self._run_case(
            "tools", "tool_stream_greedy", lambda: _tool_stream(0.0, "tool_stream_greedy")
        )
        self._run_case(
            "tools", "tool_stream_sampled", lambda: _tool_stream(0.4, "tool_stream_sampled")
        )
        self._run_case("tools", "tool_roundtrip", _roundtrip)

    def run_cache(self) -> None:
        def _prefix_reuse() -> tuple[str, dict[str, Any]]:
            salt = str(int(time.time()))
            prefix = (
                f"Reference notes {salt}.\n"
                + _words(self.cache_words, 17)
                + "\nEnd of notes."
            )
            q_a = prefix + "\nQuestion: reply with OK and the reference number."
            q_b = prefix + "\nQuestion: what reference number appeared at the top? Reply briefly."
            q_c = prefix + "\nQuestion: repeat only the reference number you read above."

            r1 = self.client.chat(
                {
                    "model": self.model,
                    "temperature": 0,
                    "max_tokens": self.max_tokens,
                    "messages": [{"role": "user", "content": q_a}],
                }
            )
            self._track_usage(r1.get("usage"))
            u1 = r1.get("usage") or {}
            p1 = int(u1.get("prompt_tokens") or 0)
            c1 = (r1["choices"][0]["message"].get("content") or "").strip()
            assert_clean_text(c1, "cache A cold")

            r2 = self.client.chat(
                {
                    "model": self.model,
                    "temperature": 0,
                    "max_tokens": self.max_tokens,
                    "messages": [{"role": "user", "content": q_a}],
                }
            )
            self._track_usage(r2.get("usage"))
            u2 = r2.get("usage") or {}
            p2 = int(u2.get("prompt_tokens") or p1)
            cached2 = extract_cached_tokens(u2)
            c2 = (r2["choices"][0]["message"].get("content") or "").strip()
            assert_clean_text(c2, "cache A repeat")

            r3 = self.client.chat(
                {
                    "model": self.model,
                    "temperature": 0,
                    "max_tokens": self.max_tokens,
                    "messages": [{"role": "user", "content": q_b}],
                }
            )
            self._track_usage(r3.get("usage"))
            u3 = r3.get("usage") or {}
            cached3 = extract_cached_tokens(u3)
            c3 = (r3["choices"][0]["message"].get("content") or "").strip()
            assert_clean_text(c3, "cache B extend")

            r4 = self.client.chat(
                {
                    "model": self.model,
                    "temperature": 0,
                    "max_tokens": self.max_tokens,
                    "messages": [{"role": "user", "content": q_c}],
                }
            )
            self._track_usage(r4.get("usage"))
            u4 = r4.get("usage") or {}
            cached4 = extract_cached_tokens(u4)
            c4 = (r4["choices"][0]["message"].get("content") or "").strip()
            assert_clean_text(c4, "cache C learned-branch")

            if p1 <= 0:
                raise GateFailure(f"invalid prompt_tokens={p1}")
            recomputed_repeat = max(0, p2 - cached2)
            repeat_ratio = recomputed_repeat / max(1, p2)
            if cached2 <= 0 or repeat_ratio >= self.max_recompute_ratio:
                raise GateFailure(
                    f"repeat prompt recompute ratio too high: recomputed={recomputed_repeat}/{p2} "
                    f"({repeat_ratio:.3f} >= {self.max_recompute_ratio:.3f}, cached={cached2})"
                )
            best_extend = max(cached3, cached4)
            recomputed_extend = max(0, p1 - best_extend)
            extend_ratio = recomputed_extend / p1
            if best_extend <= 0 or extend_ratio >= self.max_recompute_ratio:
                raise GateFailure(
                    f"extended prefix recompute ratio too high: recomputed={recomputed_extend}/{p1} "
                    f"({extend_ratio:.3f} >= {self.max_recompute_ratio:.3f}, "
                    f"cached3={cached3}, cached4={cached4})"
                )
            if c1 and c2 and c1 != c2:
                raise GateFailure(f"greedy repeat diverged: cold={c1!r} warm={c2!r}")
            if salt not in c3 or salt not in c4:
                raise GateFailure(f"cache B/C lost reference number {salt}: c3={c3!r} c4={c4!r}")
            return (
                f"prompt={p1} recomputed_repeat={recomputed_repeat}/{p2} ({repeat_ratio:.1%}) "
                f"recomputed_extend={recomputed_extend}/{p1} ({extend_ratio:.1%})",
                {
                    "prompt_tokens": p1,
                    "cached_repeat": cached2,
                    "recomputed_repeat": recomputed_repeat,
                    "recompute_repeat_ratio": repeat_ratio,
                    "cached_extend": best_extend,
                    "cached_extend_b": cached3,
                    "cached_extend_c": cached4,
                    "recomputed_extend": recomputed_extend,
                    "recompute_extend_ratio": extend_ratio,
                },
            )

        def _tool_loop_cache() -> tuple[str, dict[str, Any]]:
            big = _words(self.cache_words, 23)
            messages: list[dict[str, Any]] = [
                {
                    "role": "system",
                    "content": (
                        "You are a coding agent. Call read_file once per turn for "
                        "parts/a.txt, parts/b.txt, then answer how many files you read.\n"
                        + big
                    ),
                },
                {
                    "role": "user",
                    "content": "Read parts/a.txt then parts/b.txt one at a time, then reply with the count.",
                },
            ]
            prompts: list[int] = []
            cached: list[int] = []
            for turn in range(1, 6):
                st = self.client.chat_stream(
                    {
                        "model": self.model,
                        "temperature": 0,
                        "max_tokens": self.max_tokens,
                        "tools": [READ_TOOL],
                        "tool_choice": "auto",
                        "messages": messages,
                    }
                )
                self._track_usage(st.usage)
                assert_clean_text(st.reasoning, f"loop turn {turn} reasoning", allow_empty=True)
                prompts.append(int((st.usage or {}).get("prompt_tokens") or 0))
                cached.append(extract_cached_tokens(st.usage))
                if st.finish_reason != "tool_calls":
                    assert_clean_text(st.content, "loop final content")
                    break
                if not st.tool_calls:
                    raise GateFailure(f"turn {turn} finish=tool_calls with empty calls")
                call = st.tool_calls[0]
                messages.append(
                    {
                        "role": "assistant",
                        "content": st.content or None,
                        "tool_calls": [call],
                    }
                )
                messages.append(
                    {
                        "role": "tool",
                        "tool_call_id": call["id"],
                        "content": big + "\n" + _words(40, turn),
                    }
                )
            if len(prompts) < 2:
                raise GateFailure(f"tool loop ended too early: prompts={prompts}")
            recomputed_turns: list[int] = []
            max_turn_ratio = 0.0
            for i in range(1, len(prompts)):
                prefix_len = prompts[i - 1]
                recomputed = max(0, prefix_len - cached[i])
                ratio = recomputed / max(1, prefix_len)
                recomputed_turns.append(recomputed)
                max_turn_ratio = max(max_turn_ratio, ratio)
                if prefix_len <= 0 or cached[i] <= 0 or ratio >= self.max_recompute_ratio:
                    raise GateFailure(
                        f"turn {i + 1} prefix recompute ratio too high: "
                        f"recomputed={recomputed}/{prefix_len} "
                        f"({ratio:.3f} >= {self.max_recompute_ratio:.3f}, cached={cached[i]})"
                    )
            return (
                f"turns={len(prompts)} prompts={prompts} cached={cached} "
                f"max_recompute={max_turn_ratio:.1%}",
                {
                    "prompts": prompts,
                    "cached": cached,
                    "recomputed": recomputed_turns,
                    "max_recompute_ratio": max_turn_ratio,
                },
            )

        def _server_log() -> str:
            if self.server_log is None:
                raise _SkipCase("no --server-log given")
            if not self.server_log.is_file():
                raise GateFailure(f"server log not found: {self.server_log}")
            text = self.server_log.read_text(encoding="utf-8", errors="replace")
            if "panicked at" in text:
                raise GateFailure("server log contains a Rust panic ('panicked at')")
            return f"no Rust panic markers in server log ({len(text.splitlines())} lines)"

        self._run_case("cache", "prefix_reuse", _prefix_reuse)
        self._run_case("cache", "tool_loop_cache", _tool_loop_cache)
        if self.server_log is not None:
            self._run_case("cache", "server_log_audit", _server_log)

    def run_vision(self) -> None:
        def _vision() -> str:
            wants = self.expect_vision
            has_img = self.report.supports_images
            if wants == "on" and has_img is False:
                raise GateFailure("model does not advertise image modality (--expect-vision on)")
            if wants == "off" and has_img is True:
                raise GateFailure("model advertises image modality (--expect-vision off)")

            b64 = make_split_png_b64()
            payload = {
                "model": self.model,
                "temperature": 0,
                "max_tokens": self.max_tokens,
                "messages": [
                    {
                        "role": "user",
                        "content": [
                            {
                                "type": "image_url",
                                "image_url": {"url": f"data:image/png;base64,{b64}"},
                            },
                            {
                                "type": "text",
                                "text": (
                                    "What color is the left half and what color is the right "
                                    "half of this image? Answer briefly using color names."
                                ),
                            },
                        ],
                    }
                ],
            }
            if has_img is False or wants == "off":
                try:
                    self.client.chat(payload)
                except ServerError as exc:
                    if 400 <= exc.status < 500:
                        return f"text-only model rejected image cleanly (HTTP {exc.status})"
                    raise GateFailure(
                        f"expected 4xx for text-only image request, got HTTP {exc.status}"
                    ) from exc
                raise GateFailure("text-only model accepted image request with HTTP 200")

            try:
                resp = self.client.chat(payload)
            except ServerError as exc:
                if 400 <= exc.status < 500 and wants == "on":
                    # Explicit --expect-vision on must not pass on a clean
                    # rejection just because capability metadata was absent.
                    raise GateFailure(
                        f"expected vision support (--expect-vision on), but "
                        f"model rejected image with HTTP {exc.status}"
                    ) from exc
                if has_img is None and 400 <= exc.status < 500:
                    # Capability metadata was absent; a clean 4xx proves
                    # the model rejects images (text-only route).
                    return (
                        f"capability unknown; model rejected image with HTTP {exc.status}"
                    )
                raise
            self._track_usage(resp.get("usage"))
            msg = resp["choices"][0]["message"]
            content = msg.get("content") or ""
            assert_clean_text(msg.get("reasoning_content") or "", "vision reasoning", allow_empty=True)
            assert_clean_text(content, "vision content")
            low = content.lower()
            if "red" not in low or "blue" not in low:
                raise GateFailure(f"vision failed left-red/right-blue check: {content!r}")
            return f"recognized red+blue ({content.strip()[:80]!r})"

        self._run_case("vision", "image_color_split", _vision)

    def run_draft(self) -> None:
        def _draft_gate() -> tuple[str, dict[str, Any]]:
            mode = self.report.speculative_mode
            want = self.expect_speculative
            proposed = self.report.draft_tokens
            accepted = self.report.draft_tokens_accepted
            metrics = {
                "speculative_mode": mode,
                "draft_tokens": proposed,
                "draft_tokens_accepted": accepted,
            }
            if want == "off":
                if proposed > 0:
                    raise GateFailure(
                        f"expected speculative=off, but executed {proposed} draft tokens"
                    )
                return "speculative=off verified (0 draft_tokens)", metrics
            if want != "auto":
                if proposed <= 0:
                    raise GateFailure(
                        f"expected speculative={want!r} to execute drafts, got draft_tokens=0"
                    )
                return f"mode={mode} draft_tokens={proposed} accepted={accepted}", metrics
            if mode == "off":
                if proposed > 0:
                    raise GateFailure(f"loaded speculative_mode=off, yet draft_tokens={proposed}")
                return "loaded mode=off (0 draft_tokens)", metrics
            if mode == "unknown":
                if proposed > 0:
                    return f"draft_tokens={proposed} accepted={accepted} (mode unknown)", metrics
                raise _SkipCase(
                    "speculative_mode unknown (not advertised by /v1/models) and draft_tokens=0"
                )
            if proposed <= 0:
                raise GateFailure(
                    f"loaded speculative_mode={mode!r}, but draft_tokens=0 "
                    "(draft not actually running)"
                )
            return f"mode={mode} draft_tokens={proposed} accepted={accepted}", metrics

        self._run_case("draft", "speculative_execution", _draft_gate)

    def run_admin(self) -> None:
        def _state() -> tuple[str, dict[str, Any]]:
            slots_doc = self.admin_snapshot
            if slots_doc is None:
                try:
                    slots_doc = self.client.slots()
                except ServerError as exc:
                    if exc.status == 404:
                        raise _SkipCase("management /api/v1/slots not exposed (404)") from exc
                    raise GateFailure(f"management /api/v1/slots failed: {exc}") from exc
            slots = slots_doc.get("slots")
            if not isinstance(slots, list):
                raise GateFailure(f"/api/v1/slots response has no slots list: {slots_doc!r}")
            stalled = [s.get("id") for s in slots if s.get("stalled")]
            if stalled:
                raise GateFailure(f"slot(s) flagged stalled: {stalled!r}")
            slot_ids = {self.model, slot_id_for_assignment(self.model)}
            target = [s for s in slots if s.get("id") in slot_ids]
            if not target:
                raise _SkipCase(f"no live slot for {self.model!r} in /api/v1/slots")
            slot = target[0]
            if slot.get("state") != "running":
                raise GateFailure(f"slot {self.model!r} state={slot.get('state')!r}, expected running")

            memory_metrics: dict[str, Any] = {}
            memory_detail = "memory status unavailable (no /api/v1/memory)"
            try:
                memory = self.client.memory()
            except ServerError as exc:
                if exc.status == 404:
                    memory = None
                else:
                    raise GateFailure(f"management /api/v1/memory failed: {exc}") from exc
            if memory is not None:
                used = memory.get("live_used_bytes")
                if not isinstance(used, int):
                    used = memory.get("estimated_used_bytes")
                if isinstance(used, int):
                    memory_metrics["live_used_mib"] = round(used / (1024 * 1024), 1)
                    if self.max_live_used_mib is not None:
                        limit = self.max_live_used_mib * 1024 * 1024
                        if used > limit:
                            raise GateFailure(
                                f"live_used_bytes={used} exceeds max {self.max_live_used_mib} MiB"
                            )
                    memory_detail = f"live_used={memory_metrics['live_used_mib']}MiB"
                    if self.max_live_used_mib is not None:
                        memory_detail += f" (<= {self.max_live_used_mib}MiB)"
                if isinstance(memory.get("headroom_bytes"), int):
                    memory_metrics["headroom_mib"] = round(
                        memory["headroom_bytes"] / (1024 * 1024), 1
                    )
            metrics = {
                "slots": len(slots),
                "target_pid": slot.get("pid"),
                "requests_served": slot.get("requests_served"),
                "requests_failed": slot.get("requests_failed"),
                **memory_metrics,
            }
            return (
                f"slots={len(slots)} stalled=0 state=running {memory_detail}",
                metrics,
            )

        self._run_case("admin", "slots_and_memory", _state)


def run_live_gate(
    client: LiveClient,
    model: str,
    suites: tuple[str, ...] = ALL_SUITES,
    expect_speculative: str = "auto",
    expect_vision: str = "auto",
    max_tokens: int = 1024,
    cache_words: int = 1450,
    max_recompute_ratio: float = 0.25,
    server_log: Path | None = None,
    max_live_used_mib: int | None = None,
) -> GateReport:
    """Run the selected verification suites against one served model."""
    report = GateReport(url=client.base_url, model=model)
    runner = _Runner(
        client=client,
        model=model,
        report=report,
        expect_speculative=expect_speculative,
        expect_vision=expect_vision,
        max_tokens=max_tokens,
        cache_words=cache_words,
        max_recompute_ratio=max_recompute_ratio,
        server_log=server_log,
        max_live_used_mib=max_live_used_mib,
    )
    wanted = set(suites)
    if "discovery" in wanted:
        runner.run_discovery()
    if "text" in wanted:
        runner.run_text()
    if "tools" in wanted:
        runner.run_tools()
    if "cache" in wanted:
        runner.run_cache()
    if "vision" in wanted:
        runner.run_vision()
    if "draft" in wanted:
        runner.run_draft()
    if "admin" in wanted:
        runner.run_admin()
    return report
