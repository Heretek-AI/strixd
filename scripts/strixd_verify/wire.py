# Adapted from MBufo (dardeaw/MBufo, MIT License, Copyright (c) 2026 gufo
# contributors) at commit 235c2736e5a3eb2a1a9e14245f09733e7db81d3b:
# tools/ci/verify_inkling_agent.py. Changes for strixd: shared LiveClient/
# assemble_stream validation, model-agnostic semantic assertions (the wire
# contract is not a knowledge test), auth token support, explicit
# unreported-vs-broken prompt-cache accounting, and wrapper JSON report.
# See THIRD_PARTY_NOTICES.md.

"""OpenAI agent-path wire-contract verifier for strixd."""

from __future__ import annotations

import json
import re
import threading
import time
from dataclasses import dataclass, field
from typing import Any, Callable

from .client import extract_cached_tokens, reports_cached_tokens
from .report import build_wrapper, utc_now_rfc3339
from .text import GateFailure, find_text_defect, words

WIRE_SCHEMA = "strixd.openai-wire.v1"

READ_TOOL = {
    "type": "function",
    "function": {
        "name": "read_file",
        "description": "Read a text file and return its contents.",
        "parameters": {
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path"}
            },
            "required": ["path"],
        },
    },
}

SHELL_TOOL = {
    "type": "function",
    "function": {
        "name": "shell",
        "description": "Run a shell command and return its output.",
        "parameters": {
            "type": "object",
            "properties": {"command": {"type": "string"}},
            "required": ["command"],
        },
    },
}


@dataclass
class WireResult:
    name: str
    status: str
    elapsed_s: float
    detail: str
    metrics: dict[str, Any] = field(default_factory=dict)

    def row(self) -> dict[str, Any]:
        return {
            "name": self.name,
            "status": self.status.lower(),
            "detail": self.detail[:500],
        }


@dataclass
class WireReport:
    url: str
    model: str
    results: list[WireResult] = field(default_factory=list)
    evaluated_at: str = field(default_factory=utc_now_rfc3339)

    @property
    def passed(self) -> bool:
        # An empty/zero-PASS run is never a pass; require at least one PASS
        # and no FAIL.
        return any(result.status == "PASS" for result in self.results) and all(
            result.status != "FAIL" for result in self.results
        )

    def to_dict(self) -> dict[str, Any]:
        return build_wrapper(
            [result.row() for result in self.results],
            schema=WIRE_SCHEMA,
            evaluated_at=self.evaluated_at,
            extra={
                "url": self.url,
                "model": self.model,
                "results": [
                    {
                        "name": result.name,
                        "status": result.status,
                        "elapsed_s": round(result.elapsed_s, 3),
                        "detail": result.detail,
                        "metrics": result.metrics,
                    }
                    for result in self.results
                ],
            },
        )


def clean_text(text: str, what: str, *, allow_empty: bool = False) -> None:
    if not text.strip():
        if allow_empty:
            return
        raise GateFailure(f"{what} is empty")
    for tag in (
        "<|message_model|>",
        "<|content_thinking|>",
        "<|content_text|>",
        "<|end_message|>",
        "<|im_start|>",
        "<|im_end|>",
        "<|endoftext|>",
    ):
        if tag in text:
            raise GateFailure(f"{what} leaks control tag {tag}: {text[:200]!r}")
    if "\ufffd" in text:
        raise GateFailure(f"{what} has replacement characters: {text[:200]!r}")
    if re.search(r"[\U00010000-\U0010ffff]", text.strip()[:8]):
        raise GateFailure(f"{what} starts with stray token garbage: {text[:40]!r}")
    if find_text_defect(text):
        raise GateFailure(f"{what}: {find_text_defect(text)}")
    if not re.search(r"[A-Za-z0-9\u4e00-\u9fff]", text):
        raise GateFailure(f"{what} has no readable characters: {text[:80]!r}")


def _int_usage(usage: dict[str, Any] | None, key: str) -> int:
    if not isinstance(usage, dict):
        raise GateFailure("usage is missing")
    value = usage.get(key)
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        raise GateFailure(f"usage.{key} is missing or invalid: {value!r}")
    return value


def _chat_text(content: str, what: str) -> None:
    if not isinstance(content, str):
        raise GateFailure(f"{what} is not a string")


def test_chat_plain(client: Any, model: str, args: Any) -> str:
    prompt = "Reply with exactly one short sentence: what is the capital of France?"
    done = client.chat(
        {
            "model": model,
            "messages": [{"role": "user", "content": prompt}],
            "max_tokens": args.max_tokens,
            "temperature": 0,
        }
    )
    choice = (done.get("choices") or [{}])[0]
    if choice.get("finish_reason") != "stop":
        raise GateFailure(f"plain chat finish_reason={choice.get('finish_reason')!r}")
    content = (choice.get("message") or {}).get("content") or ""
    clean_text(content, "plain chat content")
    usage = done.get("usage")
    if _int_usage(usage, "prompt_tokens") <= 0:
        raise GateFailure("plain chat usage.prompt_tokens is zero")
    _int_usage(usage, "completion_tokens")
    return f"finish=stop completion_tokens={usage['completion_tokens']}"


def test_chat_stream(client: Any, model: str, args: Any) -> str:
    out = client.chat_stream(
        {
            "model": model,
            "messages": [{"role": "user", "content": "Say hello in five words."}],
            "max_tokens": args.max_tokens,
            "temperature": 0,
        }
    )
    clean_text(out.content, "streamed content")
    if out.reasoning:
        clean_text(out.reasoning, "streamed reasoning", allow_empty=True)
    if out.finish_reason != "stop":
        raise GateFailure(f"stream finish_reason={out.finish_reason!r}")
    prompt_tokens = _int_usage(out.usage, "prompt_tokens")
    completion_tokens = _int_usage(out.usage, "completion_tokens")
    if prompt_tokens <= 0 or completion_tokens <= 0:
        raise GateFailure(
            f"stream usage is empty: prompt={prompt_tokens} completion={completion_tokens}"
        )
    return f"finish=stop completion_tokens={completion_tokens}"


def test_sampled_stream(client: Any, model: str, args: Any) -> str:
    out = client.chat_stream(
        {
            "model": model,
            "messages": [{"role": "user", "content": "Name three colours, comma separated."}],
            "max_tokens": args.max_tokens,
            "temperature": 0.7,
            "top_p": 0.95,
        }
    )
    clean_text(out.content, "sampled content")
    if out.finish_reason != "stop":
        raise GateFailure(f"sampled finish_reason={out.finish_reason!r}")
    return f"finish=stop completion_tokens={(out.usage or {}).get('completion_tokens')}"


def test_max_tokens(client: Any, model: str, args: Any) -> str:
    messages = [
        {"role": "user", "content": "Write a long story about a lighthouse keeper."}
    ]
    done = client.chat(
        {
            "model": model,
            "messages": messages,
            "max_tokens": 8,
            "temperature": 0,
        }
    )
    choice = (done.get("choices") or [{}])[0]
    if choice.get("finish_reason") != "length":
        raise GateFailure(
            f"max_tokens=8 nonstream finish_reason={choice.get('finish_reason')!r}"
        )
    completion = _int_usage(done.get("usage"), "completion_tokens")
    if completion > 8:
        raise GateFailure(f"nonstream completion_tokens {completion} > 8")
    out = client.chat_stream(
        {
            "model": model,
            "messages": messages,
            "max_tokens": 8,
            "temperature": 0,
        }
    )
    if out.finish_reason != "length":
        raise GateFailure(f"max_tokens=8 stream finish_reason={out.finish_reason!r}")
    stream_completion = _int_usage(out.usage, "completion_tokens")
    if stream_completion > 8:
        raise GateFailure(f"stream completion_tokens {stream_completion} > 8")
    return f"finish=length completion_tokens={completion}/{stream_completion}"


def test_stop_sequence(client: Any, model: str, args: Any) -> str:
    done = client.chat(
        {
            "model": model,
            "messages": [
                {
                    "role": "user",
                    "content": "Count from 1 to 9 as digits separated by spaces, nothing else.",
                }
            ],
            "max_tokens": args.max_tokens,
            "temperature": 0,
            "stop": ["5"],
        }
    )
    choice = (done.get("choices") or [{}])[0]
    msg = choice.get("message") or {}
    text = msg.get("content") or ""
    reasoning = msg.get("reasoning_content") or ""
    clean_text(reasoning, "stop reasoning", allow_empty=True)
    if "5" in text:
        raise GateFailure(f"stop sequence not honoured: {text!r}")
    if choice.get("finish_reason") != "stop":
        raise GateFailure(f"stop finish_reason={choice.get('finish_reason')!r}")
    return "stop sequence honoured"


def test_tool_stream(client: Any, model: str, args: Any) -> str:
    out = client.chat_stream(
        {
            "model": model,
            "messages": [
                {"role": "system", "content": "You are a coding agent. Use the tools."},
                {
                    "role": "user",
                    "content": "Read the file notes/todo.txt and tell me what is in it.",
                },
            ],
            "tools": [READ_TOOL, SHELL_TOOL],
            "tool_choice": "auto",
            "max_tokens": args.max_tokens,
            "temperature": 0,
        }
    )
    if out.finish_reason != "tool_calls":
        raise GateFailure(
            f"tool turn finish_reason={out.finish_reason!r} content={out.content[:120]!r}"
        )
    if not out.tool_calls:
        raise GateFailure("no tool call emitted")
    call = out.tool_calls[0]
    name = call["function"]["name"]
    if name not in ("read_file", "shell"):
        raise GateFailure(f"unexpected tool {name!r}")
    try:
        parsed = json.loads(call["function"]["arguments"])
    except ValueError as exc:
        raise GateFailure(
            f"tool arguments are not valid JSON: {call['function']['arguments']!r}"
        ) from exc
    if not isinstance(parsed, dict):
        raise GateFailure(f"tool arguments must be a JSON object: {parsed!r}")
    if out.content:
        clean_text(out.content, "tool turn content", allow_empty=True)
    if out.reasoning:
        clean_text(out.reasoning, "tool turn reasoning", allow_empty=True)
    return f"tool={name}"


def test_tool_round_trip(client: Any, model: str, args: Any) -> str:
    messages: list[dict[str, Any]] = [
        {"role": "system", "content": "You are a coding agent. Use the tools."},
        {
            "role": "user",
            "content": "Read the file notes/todo.txt and list the items.",
        },
    ]
    out = client.chat_stream(
        {
            "model": model,
            "messages": messages,
            "tools": [READ_TOOL, SHELL_TOOL],
            "tool_choice": "auto",
            "max_tokens": args.max_tokens,
            "temperature": 0,
        }
    )
    if out.finish_reason != "tool_calls" or not out.tool_calls:
        raise GateFailure("no tool call in the first turn")
    call = out.tool_calls[0]
    messages.append(
        {
            "role": "assistant",
            "content": out.content or None,
            "tool_calls": [
                {
                    "id": call["id"],
                    "type": "function",
                    "function": {
                        "name": call["function"]["name"],
                        "arguments": call["function"]["arguments"],
                    },
                }
            ],
        }
    )
    messages.append(
        {
            "role": "tool",
            "tool_call_id": call["id"],
            "content": "TODO list:\n- buy milk\n- fix the compressor bug\n- call the dentist",
        }
    )
    final = client.chat_stream(
        {
            "model": model,
            "messages": messages,
            "tools": [READ_TOOL, SHELL_TOOL],
            "tool_choice": "auto",
            "max_tokens": args.max_tokens,
            "temperature": 0,
        }
    )
    if final.finish_reason != "stop":
        raise GateFailure(f"answer turn finish_reason={final.finish_reason!r}")
    clean_text(final.content, "answer content")
    return "tool result round-trip completed"


def test_tool_loop(client: Any, model: str, args: Any) -> str:
    big = words(1800, 7)
    messages: list[dict[str, Any]] = [
        {
            "role": "system",
            "content": (
                "You are a coding agent. Call read_file once per turn for every "
                "file asked, then answer briefly."
            ),
        },
        {
            "role": "user",
            "content": (
                "Read parts/a.txt, parts/b.txt, parts/c.txt, parts/d.txt one at a "
                "time, then say how many files you read."
            ),
        },
    ]
    prompt_tokens: list[int] = []
    cached: list[int] = []
    cached_reported = False
    turns = 0
    while True:
        out = client.chat_stream(
            {
                "model": model,
                "messages": messages,
                "tools": [READ_TOOL, SHELL_TOOL],
                "tool_choice": "auto",
                "max_tokens": args.max_tokens,
                "temperature": 0,
            }
        )
        usage = out.usage or {}
        prompt_tokens.append(_int_usage(out.usage, "prompt_tokens"))
        cached.append(extract_cached_tokens(usage))
        cached_reported = cached_reported or reports_cached_tokens(usage)
        turns += 1
        if out.finish_reason != "tool_calls":
            clean_text(out.content, "loop final content")
            break
        if not out.tool_calls:
            raise GateFailure(f"turn {turns} finish=tool_calls without calls")
        if turns >= 8:
            raise GateFailure("tool loop does not terminate")
        call = out.tool_calls[0]
        messages.append(
            {
                "role": "assistant",
                "content": out.content or None,
                "tool_calls": [
                    {
                        "id": call["id"],
                        "type": "function",
                        "function": {
                            "name": call["function"]["name"],
                            "arguments": call["function"]["arguments"],
                        },
                    }
                ],
            }
        )
        messages.append(
            {
                "role": "tool",
                "tool_call_id": call["id"],
                "content": big + "\n" + words(60, turns),
            }
        )
        if prompt_tokens[-1] > args.loop_tokens:
            break
    if turns < 3:
        raise GateFailure(f"tool loop ended after {turns} turns")
    cache_note = "cache accounting unreported"
    if cached_reported:
        for i in range(1, len(prompt_tokens)):
            if cached[i] < 0.6 * prompt_tokens[i - 1]:
                raise GateFailure(
                    f"turn {i + 1} re-prefilled its history: cached {cached[i]} of "
                    f"{prompt_tokens[i]} (previous prompt {prompt_tokens[i - 1]})"
                )
        cache_note = "prefix reuse verified"
    return (
        f"{turns} turns, prompts {prompt_tokens}, cached {cached} ({cache_note})"
    )


def test_concurrency(client: Any, model: str, args: Any) -> str:
    long_prompt = [
        {
            "role": "user",
            "content": words(2400, 11) + "\nSummarize in one short sentence.",
        }
    ]
    short_prompt = [
        {"role": "user", "content": "Write a four word title for: fixing a bug."}
    ]

    def timed(messages: list[dict[str, Any]], max_tokens: int) -> float:
        start = time.monotonic()
        out = client.chat_stream(
            {
                "model": model,
                "messages": messages,
                "max_tokens": max_tokens,
                "temperature": 0,
            }
        )
        if not out.saw_done:
            raise GateFailure("stream did not reach [DONE]")
        return time.monotonic() - start

    sequential = timed(
        [{"role": "user", "content": words(2400, 21) + "\nSummarize."}], 40
    ) + timed(short_prompt, 40)
    results: dict[str, float] = {}
    errors: list[BaseException] = []

    def run(name: str, messages: list[dict[str, Any]]) -> None:
        try:
            results[name] = timed(messages, 40)
        except BaseException as exc:  # noqa: BLE001 - re-raised on main thread
            errors.append(exc)

    threads = [
        threading.Thread(
            target=run,
            args=("long", [{"role": "user", "content": words(2400, 31) + "\nSummarize."}]),
        ),
        threading.Thread(target=run, args=("short", short_prompt)),
    ]
    start = time.monotonic()
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    wall = time.monotonic() - start
    if errors:
        raise GateFailure(f"concurrent request failed: {errors[0]!r}")
    if set(results) != {"long", "short"}:
        raise GateFailure(f"concurrent requests did not complete: results={sorted(results)}")
    if wall > 2.5 * sequential + 5:
        raise GateFailure(
            f"concurrent requests took {wall:.1f}s vs {sequential:.1f}s sequential "
            "(prefill restart regression)"
        )
    return f"concurrent {wall:.1f}s, sequential {sequential:.1f}s"


TESTS: tuple[tuple[str, Callable[[Any, str, Any], str]], ...] = (
    ("chat_plain", test_chat_plain),
    ("chat_stream", test_chat_stream),
    ("sampled_stream", test_sampled_stream),
    ("max_tokens", test_max_tokens),
    ("stop_sequence", test_stop_sequence),
    ("tool_stream", test_tool_stream),
    ("tool_round_trip", test_tool_round_trip),
    ("tool_loop", test_tool_loop),
    ("concurrency", test_concurrency),
)


def run_wire_checks(
    client: Any,
    model: str,
    *,
    max_tokens: int = 2048,
    loop_tokens: int = 12000,
    only: tuple[str, ...] = (),
) -> WireReport:
    report = WireReport(url=getattr(client, "base_url", ""), model=model)
    args = type(
        "WireArgs",
        (),
        {"max_tokens": max_tokens, "loop_tokens": loop_tokens},
    )()
    for name, test in TESTS:
        if only and not any(selector in name for selector in only):
            continue
        start = time.monotonic()
        try:
            detail = test(client, model, args) or ""
            report.results.append(
                WireResult(name, "PASS", time.monotonic() - start, detail)
            )
        except Exception as exc:  # noqa: BLE001 - transport/protocol errors are failures
            report.results.append(
                WireResult(name, "FAIL", time.monotonic() - start, str(exc))
            )
    return report
