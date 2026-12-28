# Adapted from MBufo (dardeaw/MBufo, MIT License, Copyright (c) 2026 gufo
# contributors) at commit 235c2736e5a3eb2a1a9e14245f09733e7db81d3b:
# tests/functional/run.py suite/--baseline selection pattern and
# tests/functional/metrics.py canonical shape/digest comparison. Reduced to
# generic HTTP conformance suites (MBufo-specific cache/vision/model suites
# excluded); deterministic response-shape signatures replace per-request
# metric recordings. See THIRD_PARTY_NOTICES.md.

"""Generic HTTP conformance suites for strixd's OpenAI/Anthropic surface."""

from __future__ import annotations

import hashlib
import json
import math
import time
from dataclasses import dataclass, field
from typing import Any, Callable

from .client import LiveClient, ServerError, assemble_stream, extract_cached_tokens, reports_cached_tokens
from .text import words

CONFORMANCE_SCHEMA = "strixd.conformance.v1"
BASELINE_SCHEMA = "strixd.conformance-baseline.v1"

ALL_SUITES = (
    "discovery",
    "chat",
    "stream",
    "tools",
    "tool-choice",
    "cache",
    "responses",
    "messages",
    "embeddings",
    "rerank",
)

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

_ENUM_KEYS = {
    "object",
    "type",
    "role",
    "finish_reason",
    "status",
    "stop_reason",
    "code",
}


class SkipSuite(Exception):
    """Signal a capability-absent suite that should be recorded as SKIP."""


@dataclass
class SuiteResult:
    name: str
    status: str  # PASS | FAIL | SKIP
    elapsed_s: float
    detail: str
    signature: str | None = None
    metrics: dict[str, Any] = field(default_factory=dict)

    def row(self) -> dict[str, Any]:
        return {
            "name": self.name,
            "status": self.status.lower(),
            "detail": self.detail[:500],
        }


@dataclass
class ConformanceReport:
    url: str
    model: str
    suites: list[SuiteResult] = field(default_factory=list)
    baseline: dict[str, Any] | None = None

    @property
    def passed(self) -> bool:
        if any(s.status == "FAIL" for s in self.suites):
            return False
        if self.baseline and self.baseline.get("differences"):
            return False
        # Zero-PASS / all-SKIP runs are not passes.
        return any(s.status == "PASS" for s in self.suites)

    def baseline_document(self) -> dict[str, Any]:
        return {
            "schema": BASELINE_SCHEMA,
            "suites": {
                s.name: {"status": s.status, "signature": s.signature}
                for s in self.suites
            },
        }


def structural(value: Any, key: str | None = None) -> Any:
    """Deterministic response-shape projection (ignores ids/numbers/text)."""
    if isinstance(value, dict):
        return {k: structural(v, k) for k, v in sorted(value.items())}
    if isinstance(value, list):
        shapes = {
            json.dumps(structural(item), sort_keys=True, separators=(",", ":"))
            for item in value
        }
        return [json.loads(shape) for shape in sorted(shapes)]
    if isinstance(value, str):
        if key in _ENUM_KEYS:
            return value
        return "<str>"
    if isinstance(value, bool) or value is None:
        return value
    if isinstance(value, (int, float)):
        return "<num>"
    return type(value).__name__


def shape_signature(value: Any) -> str:
    canonical = json.dumps(structural(value), sort_keys=True, separators=(",", ":"))
    return hashlib.sha256(canonical.encode("utf-8")).hexdigest()


def compare_baseline(
    baseline: dict[str, Any], current: ConformanceReport
) -> dict[str, Any]:
    if not isinstance(baseline, dict) or baseline.get("schema") != BASELINE_SCHEMA:
        raise ValueError(f"baseline must have schema {BASELINE_SCHEMA!r}")
    base_suites = baseline.get("suites")
    if not isinstance(base_suites, dict):
        raise ValueError("baseline is missing suites object")
    current_by_name = {s.name: s for s in current.suites}
    differences: list[str] = []
    compared = 0
    for name, base in sorted(base_suites.items()):
        if not isinstance(base, dict):
            raise ValueError(f"baseline suite {name!r} is not an object")
        cur = current_by_name.get(name)
        if cur is None:
            differences.append(f"{name}: missing from current run")
            continue
        compared += 1
        base_status = base.get("status")
        if base_status != cur.status:
            differences.append(
                f"{name}: status changed {base_status!r} -> {cur.status!r}"
            )
            continue
        if cur.status == "PASS" and base.get("signature") != cur.signature:
            differences.append(f"{name}: response shape changed")
    added = sorted(set(current_by_name) - set(base_suites))
    return {
        "compared": compared,
        "differences": differences,
        "added": added,
    }


def _int(value: Any, what: str) -> int:
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        raise AssertionError(f"{what} must be a non-negative integer: {value!r}")
    return value


def _usage_counts(usage: Any) -> tuple[int, int, int]:
    if not isinstance(usage, dict):
        raise AssertionError("usage must be an object")
    prompt = _int(usage.get("prompt_tokens"), "usage.prompt_tokens")
    completion = _int(usage.get("completion_tokens"), "usage.completion_tokens")
    total = _int(usage.get("total_tokens"), "usage.total_tokens")
    if total != prompt + completion:
        raise AssertionError(
            f"usage.total_tokens ({total}) != prompt+completion ({prompt + completion})"
        )
    return prompt, completion, total


def _check_http_error_for_optional(exc: ServerError, path: str) -> None:
    body = exc.body
    code = None
    if isinstance(body, dict) and isinstance(body.get("error"), dict):
        code = body["error"].get("code")
    if code == "model_not_found":
        raise AssertionError(f"{path} returned model_not_found: {exc}") from exc
    if exc.status in (404, 405, 501):
        raise SkipSuite(f"{path} unavailable (HTTP {exc.status})") from exc
    raise exc


class _Context:
    def __init__(
        self,
        client: LiveClient,
        model: str,
        *,
        embedding_model: str | None,
        rerank_model: str | None,
        max_tokens: int,
        max_recompute_ratio: float,
    ) -> None:
        self.client = client
        self.model = model
        self.embedding_model = embedding_model
        self.rerank_model = rerank_model
        self.max_tokens = max_tokens
        self.max_recompute_ratio = max_recompute_ratio


def _suite_discovery(ctx: _Context) -> tuple[str, Any]:
    listing = ctx.client.models()
    if listing.get("object") != "list":
        raise AssertionError(f"/v1/models object must be 'list', got {listing.get('object')!r}")
    data = listing.get("data")
    if not isinstance(data, list) or not data:
        raise AssertionError("/v1/models data must be a non-empty list")
    for entry in data:
        if not isinstance(entry, dict):
            raise AssertionError("model entry is not an object")
        if not isinstance(entry.get("id"), str) or not entry["id"]:
            raise AssertionError(f"model entry missing id: {entry!r}")
        if entry.get("object") != "model":
            raise AssertionError(f"model entry object={entry.get('object')!r}")
        if not isinstance(entry.get("owned_by"), str):
            raise AssertionError("model entry missing owned_by")
    ids = [entry["id"] for entry in data]
    if ctx.model and ctx.model not in ids:
        raise AssertionError(f"model {ctx.model!r} not in /v1/models: {ids}")
    return f"models={len(ids)}", listing


def _suite_chat(ctx: _Context) -> tuple[str, Any]:
    resp = ctx.client.chat(
        {
            "model": ctx.model,
            "temperature": 0,
            "max_tokens": ctx.max_tokens,
            "messages": [{"role": "user", "content": "Reply with exactly: ok"}],
        }
    )
    choices = resp.get("choices")
    if not isinstance(choices, list) or not choices:
        raise AssertionError("chat response has no choices")
    choice = choices[0]
    if not isinstance(choice, dict):
        raise AssertionError("chat choice is not an object")
    msg = choice.get("message")
    if not isinstance(msg, dict) or msg.get("role") != "assistant":
        raise AssertionError(f"chat message role invalid: {msg!r}")
    if not isinstance(msg.get("content"), str):
        raise AssertionError("chat message content is not a string")
    if choice.get("finish_reason") not in (
        "stop",
        "length",
        "tool_calls",
        "content_filter",
    ):
        raise AssertionError(f"invalid finish_reason: {choice.get('finish_reason')!r}")
    _, completion, _ = _usage_counts(resp.get("usage"))
    if completion > ctx.max_tokens:
        raise AssertionError(f"completion_tokens {completion} > max_tokens {ctx.max_tokens}")
    return f"finish={choice.get('finish_reason')} completion_tokens={completion}", resp


def _suite_stream(ctx: _Context) -> tuple[str, Any]:
    frames = ctx.client.chat_stream_frames(
        {
            "model": ctx.model,
            "temperature": 0,
            "max_tokens": ctx.max_tokens,
            "messages": [{"role": "user", "content": "Say hello in five words."}],
        }
    )
    result = assemble_stream(frames)
    _usage_counts(result.usage)
    return (
        f"finish={result.finish_reason} frames={len(frames)}",
        {
            "frames": frames,
            "finish_reason": result.finish_reason,
            "tool_calls": [
                {
                    "id": call.get("id"),
                    "type": call.get("type"),
                    "function": {
                        "name": call["function"]["name"],
                        "arguments": call["function"]["arguments"],
                    },
                }
                for call in result.tool_calls
            ],
        },
    )


def _suite_tools(ctx: _Context) -> tuple[str, Any]:
    frames = ctx.client.chat_stream_frames(
        {
            "model": ctx.model,
            "temperature": 0,
            "max_tokens": ctx.max_tokens,
            "tools": [READ_TOOL],
            "tool_choice": "auto",
            "messages": [
                {"role": "system", "content": "You are a coding agent. Use the tools."},
                {
                    "role": "user",
                    "content": "Read the file notes/todo.txt and tell me what is in it.",
                },
            ],
        }
    )
    result = assemble_stream(frames)
    _usage_counts(result.usage)
    if result.finish_reason != "tool_calls" or not result.tool_calls:
        raise AssertionError(
            f"expected a streamed tool call, got finish={result.finish_reason!r} "
            f"calls={len(result.tool_calls)}"
        )
    for call in result.tool_calls:
        if call["function"]["name"] != "read_file":
            raise AssertionError(f"unexpected tool {call['function']['name']!r}")
        try:
            args = json.loads(call["function"]["arguments"])
        except ValueError as exc:
            raise AssertionError(
                f"tool arguments are not valid JSON: {call['function']['arguments']!r}"
            ) from exc
        if not isinstance(args, dict) or not isinstance(args.get("path"), str):
            raise AssertionError(f"tool arguments missing string path: {args!r}")
    return f"finish=tool_calls calls={len(result.tool_calls)}", {
        "finish_reason": result.finish_reason,
        "tool_calls": [
            {"id": c["id"], "type": c["type"], "name": c["function"]["name"]}
            for c in result.tool_calls
        ],
        "usage": result.usage,
    }


def _suite_tool_choice(ctx: _Context) -> tuple[str, Any]:
    resp = ctx.client.chat(
        {
            "model": ctx.model,
            "temperature": 0,
            "max_tokens": ctx.max_tokens,
            "tools": [READ_TOOL],
            "tool_choice": "none",
            "messages": [
                {
                    "role": "user",
                    "content": "Read notes/todo.txt or explain you cannot use tools right now.",
                }
            ],
        }
    )
    _usage_counts(resp.get("usage"))
    choice = (resp.get("choices") or [{}])[0]
    msg = (choice or {}).get("message") or {}
    if msg.get("tool_calls") or choice.get("finish_reason") == "tool_calls":
        raise AssertionError(f"tool_choice=none emitted tool calls: {msg.get('tool_calls')!r}")
    return f"finish={choice.get('finish_reason')}", resp


def _suite_cache(ctx: _Context) -> tuple[str, Any]:
    prefix = (
        "Reference notes conformance.\n"
        + words(900, 41)
        + "\nEnd of notes.\nQuestion: reply with OK and the reference number."
    )
    payload = {
        "model": ctx.model,
        "temperature": 0,
        "max_tokens": min(ctx.max_tokens, 64),
        "messages": [{"role": "user", "content": prefix}],
    }
    first = ctx.client.chat(payload)
    second = ctx.client.chat(payload)
    u1, u2 = first.get("usage"), second.get("usage")
    _usage_counts(u1)
    _usage_counts(u2)
    if not reports_cached_tokens(u1) and not reports_cached_tokens(u2):
        raise SkipSuite("endpoint does not report cached_tokens")
    prompt_tokens = _int(u2.get("prompt_tokens"), "usage.prompt_tokens")
    cached = extract_cached_tokens(u2)
    if prompt_tokens <= 0:
        raise AssertionError("cache probe prompt_tokens is zero")
    recomputed = max(0, prompt_tokens - cached)
    ratio = recomputed / prompt_tokens
    if cached <= 0 or ratio >= ctx.max_recompute_ratio:
        raise AssertionError(
            f"repeat prompt recompute ratio too high: recomputed={recomputed}/{prompt_tokens} "
            f"({ratio:.3f} >= {ctx.max_recompute_ratio:.3f}, cached={cached})"
        )
    return (
        f"cached={cached}/{prompt_tokens} ({ratio:.1%} recomputed)",
        {"usage": u2},
    )


def _suite_responses(ctx: _Context) -> tuple[str, Any]:
    try:
        resp = ctx.client.request_json(
            "POST",
            "/v1/responses",
            {
                "model": ctx.model,
                "input": "Reply with exactly: ok",
                "max_output_tokens": min(ctx.max_tokens, 64),
            },
        )
    except ServerError as exc:
        _check_http_error_for_optional(exc, "/v1/responses")
        raise
    if resp.get("object") != "response":
        raise AssertionError(f"/v1/responses object={resp.get('object')!r}")
    if resp.get("status") not in ("completed", "incomplete"):
        raise AssertionError(f"/v1/responses status={resp.get('status')!r}")
    output = resp.get("output")
    if not isinstance(output, list):
        raise AssertionError("/v1/responses output is not a list")
    usage = resp.get("usage")
    if not isinstance(usage, dict):
        raise AssertionError("/v1/responses usage missing")
    input_tokens = _int(usage.get("input_tokens"), "usage.input_tokens")
    output_tokens = _int(usage.get("output_tokens"), "usage.output_tokens")
    total_tokens = _int(usage.get("total_tokens"), "usage.total_tokens")
    if total_tokens != input_tokens + output_tokens:
        raise AssertionError("Responses usage total mismatch")
    return f"status={resp.get('status')} output_items={len(output)}", resp


def _suite_messages(ctx: _Context) -> tuple[str, Any]:
    try:
        resp = ctx.client.request_json(
            "POST",
            "/v1/messages",
            {
                "model": ctx.model,
                "max_tokens": min(ctx.max_tokens, 128),
                "messages": [{"role": "user", "content": "Reply with exactly: ok"}],
            },
        )
    except ServerError as exc:
        _check_http_error_for_optional(exc, "/v1/messages")
        raise
    if resp.get("type") != "message" or resp.get("role") != "assistant":
        raise AssertionError(
            f"/v1/messages type/role invalid: {resp.get('type')!r}/{resp.get('role')!r}"
        )
    content = resp.get("content")
    if not isinstance(content, list) or not content:
        raise AssertionError("/v1/messages content must be a non-empty list")
    for block in content:
        if not isinstance(block, dict) or not isinstance(block.get("type"), str):
            raise AssertionError(f"/v1/messages invalid content block: {block!r}")
        if block["type"] == "text" and not isinstance(block.get("text"), str):
            raise AssertionError("/v1/messages text block missing text")
    if resp.get("stop_reason") not in (
        "end_turn",
        "max_tokens",
        "stop_sequence",
        "tool_use",
    ):
        raise AssertionError(f"/v1/messages stop_reason={resp.get('stop_reason')!r}")
    usage = resp.get("usage")
    if not isinstance(usage, dict):
        raise AssertionError("/v1/messages usage missing")
    _int(usage.get("input_tokens"), "usage.input_tokens")
    _int(usage.get("output_tokens"), "usage.output_tokens")
    return f"blocks={len(content)} stop_reason={resp.get('stop_reason')}", resp


def _suite_embeddings(ctx: _Context) -> tuple[str, Any]:
    if not ctx.embedding_model:
        raise SkipSuite("no --embedding-model supplied")
    try:
        resp = ctx.client.request_json(
            "POST",
            "/v1/embeddings",
            {"model": ctx.embedding_model, "input": "strixd conformance probe"},
        )
    except ServerError as exc:
        _check_http_error_for_optional(exc, "/v1/embeddings")
        raise
    if resp.get("object") != "list":
        raise AssertionError(f"/v1/embeddings object={resp.get('object')!r}")
    data = resp.get("data")
    if not isinstance(data, list) or not data:
        raise AssertionError("/v1/embeddings data must be a non-empty list")
    item = data[0]
    if not isinstance(item, dict) or item.get("object") != "embedding":
        raise AssertionError(f"/v1/embeddings item invalid: {item!r}")
    _int(item.get("index"), "embedding.index")
    vector = item.get("embedding")
    if not isinstance(vector, list) or not vector:
        raise AssertionError("/v1/embeddings embedding must be a non-empty list")
    if not all(
        isinstance(v, (int, float)) and not isinstance(v, bool) and math.isfinite(v)
        for v in vector
    ):
        raise AssertionError("/v1/embeddings embedding contains non-finite values")
    usage = resp.get("usage")
    if isinstance(usage, dict):
        _int(usage.get("prompt_tokens"), "usage.prompt_tokens")
        _int(usage.get("total_tokens"), "usage.total_tokens")
    return f"dimensions={len(vector)}", resp


def _suite_rerank(ctx: _Context) -> tuple[str, Any]:
    if not ctx.rerank_model:
        raise SkipSuite("no --rerank-model supplied")
    try:
        resp = ctx.client.request_json(
            "POST",
            "/v1/rerank",
            {
                "model": ctx.rerank_model,
                "query": "strixd conformance probe",
                "documents": ["alpha", "beta", "gamma"],
            },
        )
    except ServerError as exc:
        _check_http_error_for_optional(exc, "/v1/rerank")
        raise
    if resp.get("object") != "list":
        raise AssertionError(f"/v1/rerank object={resp.get('object')!r}")
    results = resp.get("results")
    if not isinstance(results, list) or not results:
        raise AssertionError("/v1/rerank results must be a non-empty list")
    for row in results:
        if not isinstance(row, dict):
            raise AssertionError("/v1/rerank result is not an object")
        index = _int(row.get("index"), "rerank.index")
        if index >= 3:
            raise AssertionError(f"/v1/rerank index out of range: {index}")
        score = row.get("relevance_score")
        if isinstance(score, bool) or not isinstance(score, (int, float)) or not math.isfinite(score):
            raise AssertionError(f"/v1/rerank relevance_score invalid: {score!r}")
    usage = resp.get("usage")
    if isinstance(usage, dict):
        _int(usage.get("prompt_tokens"), "usage.prompt_tokens")
        _int(usage.get("total_tokens"), "usage.total_tokens")
    return f"results={len(results)}", resp


SUITES: dict[str, Callable[[_Context], tuple[str, Any]]] = {
    "discovery": _suite_discovery,
    "chat": _suite_chat,
    "stream": _suite_stream,
    "tools": _suite_tools,
    "tool-choice": _suite_tool_choice,
    "cache": _suite_cache,
    "responses": _suite_responses,
    "messages": _suite_messages,
    "embeddings": _suite_embeddings,
    "rerank": _suite_rerank,
}


def run_conformance(
    client: LiveClient,
    model: str,
    *,
    suites: tuple[str, ...] = ALL_SUITES,
    embedding_model: str | None = None,
    rerank_model: str | None = None,
    max_tokens: int = 256,
    max_recompute_ratio: float = 0.25,
    baseline: dict[str, Any] | None = None,
) -> ConformanceReport:
    ctx = _Context(
        client,
        model,
        embedding_model=embedding_model,
        rerank_model=rerank_model,
        max_tokens=max_tokens,
        max_recompute_ratio=max_recompute_ratio,
    )
    report = ConformanceReport(url=client.base_url, model=model)
    for name in suites:
        start = time.monotonic()
        try:
            detail, payload = SUITES[name](ctx)
            report.suites.append(
                SuiteResult(
                    name,
                    "PASS",
                    time.monotonic() - start,
                    detail,
                    signature=shape_signature(payload),
                )
            )
        except SkipSuite as skip:
            report.suites.append(
                SuiteResult(name, "SKIP", time.monotonic() - start, str(skip))
            )
        except Exception as exc:  # noqa: BLE001 - record one failed suite per row
            report.suites.append(
                SuiteResult(name, "FAIL", time.monotonic() - start, str(exc)[:500])
            )
    if baseline is not None:
        report.baseline = compare_baseline(baseline, report)
    return report


def report_to_dict(report: ConformanceReport) -> dict[str, Any]:
    from .report import build_wrapper

    rows = [s.row() for s in report.suites]
    if report.baseline is not None:
        ok = not report.baseline.get("differences")
        rows.append(
            {
                "name": "baseline",
                "status": "pass" if ok else "fail",
                "detail": (
                    f"compared={report.baseline.get('compared', 0)}"
                    if ok
                    else "; ".join(report.baseline.get("differences", []))[:500]
                ),
            }
        )
    return build_wrapper(
        rows,
        schema=CONFORMANCE_SCHEMA,
        extra={
            "url": report.url,
            "model": report.model,
            "passed": report.passed,
            "baseline": report.baseline,
            "results": [
                {
                    "name": s.name,
                    "status": s.status,
                    "elapsed_s": round(s.elapsed_s, 3),
                    "detail": s.detail,
                    "signature": s.signature,
                    "metrics": s.metrics,
                }
                for s in report.suites
            ],
        },
    )
