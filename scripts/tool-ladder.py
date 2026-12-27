#!/usr/bin/env python3
"""Context-length tool-call ladder over an OpenAI-compatible endpoint (MB-10).

Adapted from MBufo tools/bench/tool_ladder.py (Copyright (c) 2026 gufo
contributors, MIT License; pinned MBufo commit
235c2736e5a3eb2a1a9e14245f09733e7db81d3b). See
THIRD_PARTY_NOTICES.md for provenance and license terms.

Three single-call tool tasks (weather / email / search) are posted at
growing deterministic filler lengths with temperature 0; each answer
must be exactly one tool call with valid JSON arguments that carry the
requested values. Only ``/v1/chat/completions`` with ``tools`` is used,
so the ladder is engine-agnostic and does not assert model-specific
corpus behavior. Missing cache fields render as ``?``.

This is a portable scaffold: CI unit tests exercise argument checking
and HTTP behavior against a local fake, not a live model. Run it against
a loaded route manually or from an opt-in nightly job:

  python3 scripts/tool-ladder.py --url http://127.0.0.1:8080/v1/chat/completions \\
      --model <served-route> --lengths 0,2000 [--reps 1] [--out report.json]

Exit status is 1 when any case fails, so it can gate a change.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
import time
import urllib.error
import urllib.request
from email.utils import parseaddr
from pathlib import Path
from typing import Any

REPORT_SCHEMA = "strixd.tool-ladder.v1"
DEFAULT_URL = "http://127.0.0.1:8080/v1/chat/completions"

BASE = (
    "The quick brown fox jumps over the lazy dog. In distributed "
    "systems, consistency models trade latency for guarantees; "
    "linearizability offers the strongest guarantee, while eventual "
    "consistency relaxes it. Benchmarks must isolate prefill from decode "
    "to attribute cost correctly, because prompt processing is compute "
    "bound and token generation is memory bandwidth bound. Careful "
    "experiment design repeats each measurement three times and reports "
    "the median. "
)
SYSTEM = (
    "You are an operations assistant with tools. When a tool can answer "
    "the request, call it instead of writing the arguments as text."
)

TOOLS = [
    {
        "type": "function",
        "function": {
            "name": "get_weather",
            "description": "Current weather for a city.",
            "parameters": {
                "type": "object",
                "properties": {
                    "city": {"type": "string"},
                    "unit": {"type": "string", "enum": ["C", "F"]},
                },
                "required": ["city", "unit"],
            },
        },
    },
    {
        "type": "function",
        "function": {
            "name": "send_email",
            "description": "Send an email to a recipient.",
            "parameters": {
                "type": "object",
                "properties": {
                    "to": {"type": "string"},
                    "subject": {"type": "string"},
                    "body": {"type": "string"},
                },
                "required": ["to", "subject", "body"],
            },
        },
    },
    {
        "type": "function",
        "function": {
            "name": "search_docs",
            "description": "Search the internal documentation.",
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "limit": {"type": "integer"},
                },
                "required": ["query", "limit"],
            },
        },
    },
]

TASKS = [
    (
        "weather",
        "What is the weather in Taipei right now? Use Celsius.",
        "get_weather",
    ),
    (
        "email",
        "Email ops@example.com about the disk being full on db-7. Keep it short.",
        "send_email",
    ),
    (
        "search",
        "Search our docs for the KV cache eviction policy. Return five results.",
        "search_docs",
    ),
]


def build_filler(length: int, rep: int) -> str:
    if length == 0:
        return ""
    return f"tooltest {length} r{rep} " + BASE * max(1, round(length / 77))


def check(task: str, args: Any) -> tuple[bool, str]:
    """Validate tool-call arguments for one ladder task."""
    try:
        parsed = json.loads(args) if isinstance(args, str) else args
    except Exception:
        return False, "args not JSON"
    if not isinstance(parsed, dict):
        return False, "args not object"
    lowered = {str(key).lower(): value for key, value in parsed.items()}

    def get(key: str, default: Any = "") -> Any:
        return lowered.get(key, default)

    if task == "weather":
        if str(get("city", "")).lower() != "taipei":
            return False, f"city={get('city')!r}"
        if str(get("unit", "")).upper() not in ("C", "CELSIUS"):
            return False, f"unit={get('unit')!r}"
        return True, "ok"
    if task == "email":
        recipient = get("to", "")
        if not isinstance(recipient, str) or parseaddr(recipient)[1].lower() != "ops@example.com":
            return False, f"to={get('to')!r}"
        if "disk" not in str(get("subject", "")).lower():
            return False, f"subject={get('subject')!r}"
        body = get("body", "")
        if not isinstance(body, str) or not body.strip():
            return False, "empty body"
        return True, "ok"
    if task == "search":
        try:
            limit = int(get("limit", 0) or 0)
        except (TypeError, ValueError):
            return False, f"limit={get('limit')!r}"
        if "eviction" not in str(get("query", "")).lower():
            return False, f"query={get('query')!r}"
        if limit != 5:
            return False, f"limit={limit}"
        return True, "ok"
    return False, "unknown task"


def _nonnegative_counter(value: Any, what: str) -> int:
    if isinstance(value, bool):
        raise ValueError(f"{what} must be a non-negative integer")
    if isinstance(value, int):
        result = value
    elif isinstance(value, str) and value.isdigit():
        result = int(value)
    else:
        raise ValueError(f"{what} must be a non-negative integer")
    if result < 0:
        raise ValueError(f"{what} must be a non-negative integer")
    return result


def _optional_object(value: Any, what: str) -> dict[str, Any]:
    if value is None:
        return {}
    if not isinstance(value, dict):
        raise ValueError(f"{what} must be an object")
    return value


def cache_state(payload: dict[str, Any]) -> tuple[str, int]:
    if not isinstance(payload, dict):
        raise ValueError("response must be an object")
    usage = _optional_object(payload.get("usage"), "usage")
    mbufo_usage = _optional_object(usage.get("mbufo"), "usage.mbufo")
    cache = _optional_object(
        mbufo_usage.get("component_cache"), "usage.mbufo.component_cache"
    )
    if cache:
        raw_tokens = cache.get("selected_tokens", 0)
        return str(cache.get("reuse", "?")), _nonnegative_counter(
            raw_tokens if raw_tokens is not None else 0, "selected_tokens"
        )
    details = _optional_object(
        usage.get("prompt_tokens_details"), "usage.prompt_tokens_details"
    )
    if "cached_tokens" in details:
        raw_cached = details.get("cached_tokens")
        return "openai-cached", _nonnegative_counter(
            raw_cached if raw_cached is not None else 0, "cached_tokens"
        )
    return "?", 0


def http_call(
    url: str,
    payload: dict[str, Any],
    headers: dict[str, str],
    timeout: float,
) -> tuple[float, dict[str, Any]]:
    body = json.dumps(payload).encode("utf-8")
    request = urllib.request.Request(url, data=body, headers=headers)
    started = time.perf_counter()
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            parsed = json.loads(response.read().decode("utf-8"))
    except urllib.error.HTTPError as error:
        detail = error.read().decode("utf-8", errors="replace")[:200]
        raise RuntimeError(f"HTTP {error.code}: {detail}") from error
    if not isinstance(parsed, dict):
        raise RuntimeError("response is not a JSON object")
    return time.perf_counter() - started, parsed


def resolve_out_path(raw: str | Path) -> Path:
    """Resolve a report output path and keep relative arguments inside the cwd."""
    candidate = Path(raw).expanduser()
    if not candidate.is_absolute():
        cwd = Path.cwd().resolve()
        resolved = (cwd / candidate).resolve()
        if not resolved.is_relative_to(cwd):
            raise ValueError(f"output path escapes current directory: {raw!r}")
    else:
        resolved = candidate.resolve()
    if not resolved.parent.is_dir():
        raise ValueError(f"output directory does not exist: {resolved.parent}")
    return resolved


def write_report(raw_path: str | Path, report: dict[str, Any]) -> None:
    path = resolve_out_path(raw_path)
    path.write_text(
        json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )


def dry_run_report(lengths: list[int], reps: int) -> dict[str, Any]:
    rows = [
        {
            "length": length,
            "rep": rep,
            "task": task,
            "expected_tool": expected,
            "ok": None,
            "detail": "dry-run",
        }
        for length in lengths
        for rep in range(reps)
        for task, _question, expected in TASKS
    ]
    return {
        "schema": REPORT_SCHEMA,
        "dry_run": True,
        "total": len(rows),
        "planned": len(rows),
        "passed": 0,
        "failed": 0,
        "skipped": len(rows),
        "cases": rows,
    }


def run_ladder(
    *,
    url: str,
    model: str,
    lengths: list[int],
    reps: int,
    tool_choice: str = "auto",
    timeout: float = 1800.0,
    api_key: str | None = None,
    max_tokens: int = 1024,
    call=http_call,
) -> dict[str, Any]:
    headers = {"Content-Type": "application/json"}
    if api_key:
        headers["Authorization"] = f"Bearer {api_key}"
    total = 0
    failures: list[Any] = []
    cases: list[dict[str, Any]] = []
    by_task: dict[str, list[int]] = {}
    by_cache: dict[str, list[int]] = {}

    for length in lengths:
        for rep in range(reps):
            filler = build_filler(length, rep)
            for task, question, expected in TASKS:
                total += 1
                messages = [
                    {"role": "system", "content": SYSTEM},
                    {"role": "user", "content": filler + "\n\n" + question},
                ]
                payload = {
                    "model": model,
                    "messages": messages,
                    "tools": TOOLS,
                    "tool_choice": tool_choice,
                    "temperature": 0.0,
                    "max_tokens": max_tokens,
                    "stream": False,
                }
                row: dict[str, Any] = {
                    "length": length,
                    "rep": rep,
                    "task": task,
                    "expected_tool": expected,
                }
                try:
                    wall, response = call(url, payload, headers, timeout)
                except Exception as error:  # noqa: BLE001 - record case failure
                    row.update(
                        {
                            "ok": False,
                            "detail": f"ERROR {error}",
                            "wall_s": None,
                        }
                    )
                    cases.append(row)
                    failures.append((length, rep, task, "ERROR", str(error)))
                    by_task.setdefault(task, [0, 0])[1] += 1
                    print(
                        f"{total:3d} len={length} rep={rep:02d} {task:7s} "
                        f"FAIL error={error}",
                        flush=True,
                    )
                    continue
                try:
                    if not isinstance(response, dict):
                        raise ValueError("response is not an object")
                    choices = response.get("choices")
                    if not isinstance(choices, list) or not choices:
                        raise ValueError("response has no choices[0]")
                    choice = choices[0]
                    if not isinstance(choice, dict):
                        raise ValueError("choices[0] is not an object")
                    raw_message = choice.get("message")
                    if raw_message is not None and not isinstance(raw_message, dict):
                        raise ValueError("message is not an object")
                    message = raw_message or {}
                    raw_calls = message.get("tool_calls")
                    if raw_calls is not None and not isinstance(raw_calls, list):
                        raise ValueError("tool_calls must be a list of objects")
                    calls = raw_calls or []
                    if any(not isinstance(call, dict) for call in calls):
                        raise ValueError("tool_calls must be a list of objects")
                    usage = _optional_object(response.get("usage"), "usage")
                    raw_prompt = usage.get("prompt_tokens")
                    actual = _nonnegative_counter(
                        raw_prompt if raw_prompt is not None else 0,
                        "prompt_tokens",
                    )
                    finish = choice.get("finish_reason")
                    raw_content = message.get("content")
                    content = (
                        raw_content
                        if isinstance(raw_content, str)
                        else str(raw_content or "")
                    )
                    reuse, selected = cache_state(response)
                    ok = False
                    detail = ""
                    if len(calls) == 1:
                        raw_function = calls[0].get("function")
                        if raw_function is not None and not isinstance(
                            raw_function, dict
                        ):
                            raise ValueError("tool call function is not an object")
                        function = raw_function or {}
                        name = function.get("name", "")
                        args = function.get("arguments", "")
                        if not isinstance(name, str):
                            raise ValueError("tool call name must be a string")
                        args_json_ok = True
                        try:
                            if not isinstance(args, str):
                                raise TypeError("arguments must be a string")
                            json.loads(args)
                        except Exception:
                            args_json_ok = False
                        args_ok, note = check(task, args)
                        ok = name == expected and args_ok and args_json_ok
                        detail = "ok" if ok else f"{name} {note} {str(args)[:70]}"
                    else:
                        kind = (
                            "text-json"
                            if re.search(
                                r"get_weather|send_email|search_docs", content
                            )
                            else "no-call"
                        )
                        detail = f"{kind} {content[:70]!r}"
                except (KeyError, IndexError, TypeError, AttributeError, ValueError) as error:
                    row.update(
                        {
                            "ok": False,
                            "detail": f"invalid response: {error}",
                            "wall_s": round(wall, 3),
                        }
                    )
                    cases.append(row)
                    failures.append(
                        (length, rep, task, "ERROR", f"invalid response: {error}")
                    )
                    by_task.setdefault(task, [0, 0])[1] += 1
                    print(
                        f"{total:3d} len={length} rep={rep:02d} {task:7s} "
                        f"FAIL invalid response={error}",
                        flush=True,
                    )
                    continue

                by_task.setdefault(task, [0, 0])
                by_cache.setdefault(reuse, [0, 0])
                row.update(
                    {
                        "ok": ok,
                        "detail": detail,
                        "finish_reason": finish,
                        "prompt_tokens": actual,
                        "reuse": reuse,
                        "cached_tokens": selected,
                        "wall_s": round(wall, 3),
                    }
                )
                cases.append(row)
                if ok:
                    by_task[task][0] += 1
                    by_cache[reuse][0] += 1
                else:
                    by_task[task][1] += 1
                    by_cache[reuse][1] += 1
                    failures.append(
                        (length, rep, task, finish, detail, reuse, selected)
                    )
                print(
                    f"{total:3d} len={length} rep={rep:02d} {task:7s} "
                    f"{'PASS' if ok else 'FAIL'} tok={actual} finish={finish} "
                    f"reuse={reuse} cached={selected}"
                    + ("" if ok else f" {detail}"),
                    flush=True,
                )

    failed = len(failures)
    return {
        "schema": REPORT_SCHEMA,
        "dry_run": False,
        "model": model,
        "url": url,
        "total": total,
        "passed": total - failed,
        "failed": failed,
        "by_task": {
            task: {"passed": good, "failed": bad}
            for task, (good, bad) in sorted(by_task.items())
        },
        "by_cache": {
            reuse: {"passed": good, "failed": bad}
            for reuse, (good, bad) in sorted(by_cache.items())
        },
        "failures": [list(item) for item in failures],
        "cases": cases,
    }


def format_summary(report: dict[str, Any]) -> str:
    if report.get("dry_run"):
        return (
            f"dry-run: {report['total']} case(s) planned "
            f"(no requests sent)"
        )
    total = report["total"]
    failed = report["failed"]
    lines = [
        f"\n=== result: {total - failed}/{total} pass, "
        f"{failed}/{total} fail ({failed / total:.0%}) ==="
        if total
        else "=== result: no cases executed ==="
    ]
    for task, counts in report["by_task"].items():
        passed = counts["passed"]
        count = passed + counts["failed"]
        lines.append(f"  {task:8s} {passed}/{count} pass")
    for reuse, counts in report["by_cache"].items():
        passed = counts["passed"]
        count = passed + counts["failed"]
        lines.append(f"  cache={reuse:12s} {passed}/{count} pass")
    if report["failures"]:
        lines.append("\nfailures:")
        for row in report["failures"]:
            lines.append(f"  {row}")
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", default=DEFAULT_URL)
    parser.add_argument("--model", required=True, help="served route/model name")
    parser.add_argument(
        "--lengths",
        default="0,2000,8000,32000",
        help="comma-separated filler lengths (default: 0,2000,8000,32000)",
    )
    parser.add_argument("--reps", type=int, default=1)
    parser.add_argument("--tool-choice", default="auto")
    parser.add_argument("--timeout", type=float, default=1800.0)
    parser.add_argument(
        "--api-key-env",
        default="STRIXD_API_KEY",
        help="environment variable holding a bearer key, if any (default: STRIXD_API_KEY)",
    )
    parser.add_argument("--max-tokens", type=int, default=1024)
    parser.add_argument("--out", help="optional JSON report output path")
    parser.add_argument(
        "--dry-run", action="store_true", help="print planned cases without requests"
    )
    args = parser.parse_args(argv)

    if args.reps < 1:
        parser.error("--reps must be >= 1")
    try:
        lengths = [int(item) for item in args.lengths.split(",") if item.strip()]
    except ValueError:
        parser.error("--lengths must be comma-separated integers")
    if not lengths or any(length < 0 for length in lengths):
        parser.error("--lengths must contain non-negative integers")

    if args.out:
        try:
            resolve_out_path(args.out)
        except ValueError as error:
            parser.error(str(error))

    if args.dry_run:
        report = dry_run_report(lengths, args.reps)
        if args.out:
            write_report(args.out, report)
        print(format_summary(report))
        return 0

    api_key = os.environ.get(args.api_key_env) if args.api_key_env else None
    report = run_ladder(
        url=args.url,
        model=args.model,
        lengths=lengths,
        reps=args.reps,
        tool_choice=args.tool_choice,
        timeout=args.timeout,
        api_key=api_key,
        max_tokens=args.max_tokens,
    )
    print(format_summary(report))
    if args.out:
        write_report(args.out, report)
    return 1 if report["failed"] else 0


if __name__ == "__main__":
    raise SystemExit(main())
