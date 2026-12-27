# Adapted from MBufo (dardeaw/MBufo, MIT License, Copyright (c) 2026 gufo
# contributors) at commit 235c2736e5a3eb2a1a9e14245f09733e7db81d3b:
# tools/bench/serving_bench.py (fairness mode),
# tools/bench/v2fast_bench.py (PP ladder + decode scenarios), and
# tools/bench/verify_suite.py (generic semantic/tools shape ideas).
# Changes for strixd: stdlib SSE metric probe using generic timing fields,
# configurable report-only thresholds (LXC 156 calibration pending),
# prompt hashes instead of generated previews, and atomic JSON/JSONL writes.
# See THIRD_PARTY_NOTICES.md.

"""Fairness, PP-ladder, and decode-scenario probes for strixd."""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import statistics
import sys
import threading
import time
import urllib.error
import urllib.request
import uuid
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable

from .client import LiveClient, extract_cached_tokens, extract_draft_counts
from .report import atomic_write_json

FAIRNESS_SCHEMA = "strixd.bench-probe.fairness.v1"

BASE_LADDER_TEXT = (
    "In distributed systems, consistency models trade latency for guarantees. "
    "Linearizability offers the strongest guarantee, while eventual consistency "
    "relaxes it for availability. Benchmarks must isolate prefill from decode "
    "to attribute cost correctly, because prompt processing is compute bound "
    "and token generation is memory bandwidth bound. "
)

DEFAULT_LADDER_SIZES = [2048, 4096, 8192, 16384, 32768, 65536, 131072, 250000]

DECODE_SCENARIOS = (
    ("prose", None, "Write a short story about a robot learning to paint.", 256),
    ("fib", None, "Write a Python function to compute the nth Fibonacci number.", 256),
    (
        "json",
        None,
        "Output ONLY a JSON object with keys name, age, city, hobbies describing a person.",
        128,
    ),
    (
        "code",
        None,
        "Write a Python function to merge two sorted lists into one sorted list.",
        128,
    ),
    (
        "repeat",
        None,
        "Repeat the following sentence verbatim over and over: the quick brown fox jumps over the lazy dog.",
        256,
    ),
)


def _post_json(
    url: str,
    payload: dict[str, Any],
    token: str | None,
    timeout: float,
) -> tuple[dict[str, Any], float]:
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    request = urllib.request.Request(
        url,
        data=json.dumps(payload).encode("utf-8"),
        headers=headers,
        method="POST",
    )
    started = time.monotonic()
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            body = json.loads(response.read().decode("utf-8", "replace"))
    except urllib.error.HTTPError as exc:
        raw = exc.read(4096).decode("utf-8", "replace")
        raise RuntimeError(f"HTTP {exc.code}: {raw}") from exc
    except urllib.error.URLError as exc:
        raise RuntimeError(f"transport error: {exc.reason}") from exc
    return body, time.monotonic() - started


def _server_rates(payload: dict[str, Any]) -> tuple[float | None, float | None, str]:
    """Extract (prefill_tps, decode_tps, metrics_source) from OpenAI-ish usage."""
    usage = payload.get("usage") if isinstance(payload.get("usage"), dict) else {}
    timings = payload.get("timings") if isinstance(payload.get("timings"), dict) else {}
    prefill = usage.get("prompt_tokens_per_second")
    decode = usage.get("completion_tokens_per_second")
    source = "server_usage"
    if not isinstance(prefill, (int, float)) or isinstance(prefill, bool):
        prefill = timings.get("prompt_per_second")
    if not isinstance(decode, (int, float)) or isinstance(decode, bool):
        decode = timings.get("predicted_per_second")
    if prefill is not None or decode is not None:
        if "prompt_per_second" in timings or "predicted_per_second" in timings:
            if "prompt_tokens_per_second" not in usage or "completion_tokens_per_second" not in usage:
                source = "llama_timings"
    else:
        source = "none"
    def finite_or_none(value: Any) -> float | None:
        if isinstance(value, bool) or not isinstance(value, (int, float)):
            return None
        return float(value) if math.isfinite(value) and value >= 0 else None

    return finite_or_none(prefill), finite_or_none(decode), source


def stream_metrics(
    base_url: str,
    model: str,
    prompt: str,
    max_tokens: int,
    *,
    token: str | None = None,
    timeout: float = 1200.0,
) -> dict[str, Any]:
    """Stream one request and return TTFT/ITL/usage metrics (no text stored)."""
    base = LiveClient(base_url, timeout=int(timeout), token=token)
    body: dict[str, Any] = {
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "max_tokens": max_tokens,
        "temperature": 0,
        "stream": True,
        "stream_options": {"include_usage": True},
    }
    # Reuse LiveClient's URL/auth validation but stream manually for timing.
    headers = {"Content-Type": "application/json", "Accept": "text/event-stream"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    request = urllib.request.Request(
        base.base_url + "/v1/chat/completions",
        data=json.dumps(body).encode("utf-8"),
        headers=headers,
        method="POST",
    )
    started = time.monotonic()
    first_token_at: float | None = None
    token_times: list[float] = []
    content_parts: list[str] = []
    usage: dict[str, Any] | None = None
    chunks = 0
    saw_done = False
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            ctype = response.headers.get("Content-Type", "")
            if not ctype.lower().startswith("text/event-stream"):
                raise ValueError(f"unexpected stream Content-Type: {ctype!r}")
            for raw_line in response:
                line = raw_line.decode("utf-8", "replace").strip()
                if not line or line.startswith(":"):
                    continue
                if not line.startswith("data:"):
                    continue
                data = line[5:].strip()
                if data == "[DONE]":
                    saw_done = True
                    break
                try:
                    chunk = json.loads(data)
                except ValueError as exc:
                    raise ValueError(f"invalid SSE JSON frame: {data[:120]!r}") from exc
                chunks += 1
                if not isinstance(chunk, dict):
                    continue
                if "error" in chunk:
                    raise RuntimeError(
                        f"serving stream failed: {str(chunk['error'])[:200]}"
                    )
                if isinstance(chunk.get("usage"), dict):
                    usage = chunk["usage"]
                choices = chunk.get("choices") or []
                if choices and isinstance(choices[0], dict):
                    delta = choices[0].get("delta") or {}
                    if isinstance(delta, dict):
                        text = delta.get("content")
                        reasoning = delta.get("reasoning_content")
                        has_event = bool(text) or bool(reasoning) or bool(delta.get("tool_calls"))
                        if has_event:
                            now = time.monotonic()
                            if first_token_at is None:
                                first_token_at = now
                            token_times.append(now)
                            if isinstance(text, str):
                                content_parts.append(text)
                            elif isinstance(reasoning, str):
                                content_parts.append(reasoning)
    except urllib.error.HTTPError as exc:
        raw = exc.read(4096).decode("utf-8", "replace")
        raise RuntimeError(f"HTTP {exc.code}: {raw}") from exc
    except urllib.error.URLError as exc:
        raise RuntimeError(f"transport error: {exc.reason}") from exc
    if not saw_done:
        raise RuntimeError("serving stream ended without [DONE]")
    finished = time.monotonic()
    gaps = [
        round((b - a) * 1000.0, 2)
        for a, b in zip(token_times, token_times[1:])
    ]
    prompt_tokens = (usage or {}).get("prompt_tokens")
    completion_tokens = (usage or {}).get("completion_tokens")
    return {
        "ttft_ms": round((first_token_at - started) * 1000.0, 1)
        if first_token_at is not None
        else None,
        "wall_ms": round((finished - started) * 1000.0, 1),
        "chunks": chunks,
        "events": len(token_times),
        "itl_median_ms": round(statistics.median(gaps), 2) if gaps else None,
        "itl_max_ms": round(max(gaps), 2) if gaps else None,
        "itl_min_ms": round(min(gaps), 2) if gaps else None,
        "completion_tokens": completion_tokens if isinstance(completion_tokens, int) else None,
        "prompt_tokens": prompt_tokens if isinstance(prompt_tokens, int) else None,
        "completion_sha256": hashlib.sha256("".join(content_parts).encode("utf-8")).hexdigest(),
    }


@dataclass
class FairnessConfig:
    short_prompt: str = "Say hello in one short sentence."
    resident_prompt: str = (
        "Write a detailed essay about how schedulers work in operating "
        "systems. Keep writing technical detail without stopping."
    )
    long_repeat: int = 6500
    resident_max_tokens: int = 768
    long_max_tokens: int = 16
    short_max_tokens: int = 16
    resident_delay: float = 3.0
    prefill_delay: float = 1.5
    join_timeout: float = 1200.0
    timeout: float = 1200.0


def fairness_config_from_args(args: argparse.Namespace) -> FairnessConfig:
    return FairnessConfig(
        short_prompt=args.short_prompt,
        resident_prompt=args.resident_prompt,
        long_repeat=args.long_repeat,
        resident_max_tokens=args.resident_max_tokens,
        long_max_tokens=args.long_max_tokens,
        short_max_tokens=args.short_max_tokens,
        resident_delay=args.resident_delay,
        prefill_delay=args.prefill_delay,
        join_timeout=args.join_timeout,
        timeout=args.timeout,
    )


def summarize_fairness(
    results: dict[str, dict[str, Any]],
    thresholds: dict[str, float | None] | None = None,
) -> tuple[dict[str, Any], bool]:
    errors = [
        f"{name}: {entry.get('error')}"
        for name, entry in results.items()
        if entry.get("error")
    ]
    iso = double(results.get("isolated_short", {}).get("ttft_ms"))
    under = double(results.get("short_under_prefill", {}).get("ttft_ms"))
    degradation = under / iso if iso and iso > 0 and under is not None else None
    resident = results.get("resident", {})
    summary = {
        "short_ttft_degradation_ratio": round(degradation, 3)
        if degradation is not None
        else None,
        "resident_itl_median_ms": resident.get("itl_median_ms"),
        "resident_itl_max_ms": resident.get("itl_max_ms"),
        "errors": errors,
    }
    threshold = thresholds or {}
    violations: list[str] = []
    max_ratio = threshold.get("max_short_degradation_ratio")
    if max_ratio is not None:
        if degradation is None:
            violations.append(
                "short TTFT degradation ratio unavailable for threshold check"
            )
        elif degradation > max_ratio:
            violations.append(
                f"short TTFT degradation ratio {degradation:.2f} > {max_ratio}"
            )
    max_itl = threshold.get("max_resident_itl_ms")
    if max_itl is not None:
        observed = resident.get("itl_max_ms")
        if not isinstance(observed, (int, float)) or isinstance(observed, bool):
            violations.append(
                "resident ITL max unavailable for threshold check"
            )
        elif observed > max_itl:
            violations.append(f"resident ITL max {observed}ms > {max_itl}ms")
    summary["violations"] = violations
    passed = not errors and not violations
    return summary, passed


def double(value: Any) -> float | None:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    return float(value)


def run_fairness_probe(
    base_url: str,
    model: str,
    config: FairnessConfig,
    *,
    token: str | None = None,
    thresholds: dict[str, float | None] | None = None,
    stream_fn: Callable[..., dict[str, Any]] | None = None,
) -> tuple[dict[str, Any], bool]:
    stream = stream_fn or stream_metrics
    out: dict[str, dict[str, Any]] = {}

    def probe(name: str, prompt: str, max_tokens: int) -> None:
        try:
            out[name] = stream(
                base_url,
                model,
                prompt,
                max_tokens,
                token=token,
                timeout=config.timeout,
            )
        except Exception as exc:  # noqa: BLE001 - probe records errors per phase
            out[name] = {"error": f"{type(exc).__name__}: {exc}"[:300]}

    probe("isolated_short", config.short_prompt, config.short_max_tokens)
    long_prompt = ("The quick brown fox jumps over the lazy dog. " * config.long_repeat).strip()
    thread_specs = [
        ("resident", config.resident_prompt, config.resident_max_tokens),
        ("long_prefill", long_prompt, config.long_max_tokens),
        ("short_under_prefill", config.short_prompt, config.short_max_tokens),
    ]
    threads: list[threading.Thread] = []
    delays = [config.resident_delay, config.prefill_delay, 0.0]
    for (name, prompt, max_tokens), delay in zip(thread_specs, delays):
        thread = threading.Thread(
            target=probe, args=(name, prompt, max_tokens), daemon=True
        )
        thread.start()
        threads.append(thread)
        if delay > 0:
            time.sleep(delay)
    for (name, _, _), thread in zip(thread_specs, threads):
        thread.join(timeout=config.join_timeout)
        if thread.is_alive():
            out.setdefault(
                name, {"error": f"probe timed out after {config.join_timeout}s"}
            )
    for name in ("isolated_short", "short_under_prefill"):
        entry = out.get(name)
        if (
            isinstance(entry, dict)
            and not entry.get("error")
            and entry.get("ttft_ms") is None
        ):
            entry["error"] = "probe produced no first-token timing"
    summary, passed = summarize_fairness(out, thresholds)
    document = {
        "schema": FAIRNESS_SCHEMA,
        "model": model,
        "config": {
            "resident_max_tokens": config.resident_max_tokens,
            "long_max_tokens": config.long_max_tokens,
            "short_max_tokens": config.short_max_tokens,
            "resident_delay": config.resident_delay,
            "prefill_delay": config.prefill_delay,
            "long_prompt_sha256": hashlib.sha256(long_prompt.encode("utf-8")).hexdigest(),
        },
        "isolated_short": out.get("isolated_short", {}),
        "resident": out.get("resident", {}),
        "long_prefill": out.get("long_prefill", {}),
        "short_under_prefill": out.get("short_under_prefill", {}),
        "summary": summary,
        "thresholds": thresholds or {},
        "passed": passed,
    }
    return document, passed


def build_ladder_prompt(size: int, nonce: str, ratio: float | None) -> str:
    est_chars = int(size * 4.2) if ratio is None else int(size / max(ratio, 1e-6))
    head = f"Request {nonce} target {size} tokens. "
    paras = [head]
    nchars = len(head)
    k = 0
    while nchars < est_chars:
        paragraph = f"[{nonce}-{k:05d}] {BASE_LADDER_TEXT}"
        paras.append(paragraph)
        nchars += len(paragraph)
        k += 1
    return "".join(paras)


def _usage_or_timings_draft(payload: dict[str, Any]) -> tuple[int, int]:
    draft, accepted = extract_draft_counts(payload.get("usage"))
    if draft == 0 and isinstance(payload.get("timings"), dict):
        timings = payload["timings"]
        if isinstance(timings.get("draft_n"), int):
            draft = int(timings["draft_n"])
        if isinstance(timings.get("draft_n_accepted"), int):
            accepted = int(timings["draft_n_accepted"])
    return draft, accepted


def _ladder_row(
    payload: dict[str, Any],
    wall: float,
    target: int,
    prompt: str,
    metrics_source_override: str | None = None,
) -> dict[str, Any]:
    usage = payload.get("usage") if isinstance(payload.get("usage"), dict) else {}
    timings = payload.get("timings") if isinstance(payload.get("timings"), dict) else {}
    prompt_tokens = usage.get("prompt_tokens")
    if not isinstance(prompt_tokens, int):
        prompt_tokens = timings.get("prompt_n")
    if not isinstance(prompt_tokens, int):
        prompt_tokens = -1
    server_prefill, _, source = _server_rates(payload)
    if metrics_source_override:
        source = metrics_source_override
    cached = extract_cached_tokens(usage)
    if cached == 0 and isinstance(timings.get("cache_n"), int):
        cached = int(timings["cache_n"])
    draft, accepted = _usage_or_timings_draft(payload)
    completion = usage.get("completion_tokens")
    row: dict[str, Any] = {
        "target": target,
        "prompt_tokens": prompt_tokens,
        "prompt_chars": len(prompt),
        "prompt_sha256": hashlib.sha256(prompt.encode("utf-8")).hexdigest(),
        "prefill_tps": server_prefill,
        "metrics_source": source,
        "wall_s": round(wall, 3),
        "wall_tps": round(prompt_tokens / wall, 2) if prompt_tokens > 0 and wall > 0 else None,
        "cached_tokens": cached,
        "draft_tokens": draft,
        "draft_tokens_accepted": accepted,
        "completion_tokens": completion if isinstance(completion, int) else None,
        "finish_reason": ((payload.get("choices") or [{}])[0] or {}).get("finish_reason"),
    }
    return row


def run_pp_ladder(
    base_url: str,
    model: str,
    out_path: Path,
    sizes: list[int],
    context: int,
    *,
    token: str | None = None,
    timeout: float = 1500.0,
    settle: float = 3.0,
    nonce: str | None = None,
    dry_run: bool = False,
) -> tuple[list[dict[str, Any]], bool]:
    nonce = nonce or uuid.uuid4().hex[:12]
    ratio: float | None = None
    rows: list[dict[str, Any]] = []
    ok = True
    url = base_url.rstrip("/") + "/v1/chat/completions"
    for size in sizes:
        if size >= context - 512:
            rows.append({"target": size, "skipped": True, "reason": "target >= context-512"})
            continue
        prompt = build_ladder_prompt(size, nonce, ratio)
        if dry_run:
            rows.append(
                {
                    "target": size,
                    "prompt_chars": len(prompt),
                    "prompt_sha256": hashlib.sha256(prompt.encode("utf-8")).hexdigest(),
                    "dry_run": True,
                }
            )
            continue
        try:
            payload, wall = _post_json(
                url,
                {
                    "model": model,
                    "messages": [{"role": "user", "content": prompt}],
                    "max_tokens": 1,
                    "temperature": 0,
                    "stream": False,
                },
                token,
                timeout,
            )
            row = _ladder_row(payload, wall, size, prompt)
            pt = row["prompt_tokens"]
            if isinstance(pt, int) and pt > 0:
                ratio = pt / len(prompt)
            rows.append(row)
        except Exception as exc:  # noqa: BLE001 - record error row and continue
            ok = False
            rows.append(
                {
                    "target": size,
                    "prompt_sha256": hashlib.sha256(prompt.encode("utf-8")).hexdigest(),
                    "error": f"{type(exc).__name__}: {exc}"[:300],
                }
            )
        if settle > 0:
            time.sleep(settle)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    temporary = out_path.with_name(f".{out_path.name}.tmp")
    with temporary.open("w", encoding="utf-8") as handle:
        for row in rows:
            handle.write(json.dumps(row, sort_keys=True) + "\n")
    os.replace(temporary, out_path)
    return rows, ok


def run_decode_probe(
    base_url: str,
    model: str,
    out_path: Path,
    *,
    token: str | None = None,
    timeout: float = 1500.0,
    settle: float = 3.0,
    nonce: str | None = None,
    max_tokens_limit: int | None = None,
    dry_run: bool = False,
) -> tuple[list[dict[str, Any]], bool]:
    nonce = nonce or uuid.uuid4().hex[:12]
    url = base_url.rstrip("/") + "/v1/chat/completions"
    rows: list[dict[str, Any]] = []
    ok = True
    for name, temperature, prompt_base, max_tokens in DECODE_SCENARIOS:
        if max_tokens_limit is not None:
            max_tokens = min(max_tokens, max_tokens_limit)
        prompt = prompt_base + f"\n[session {nonce}]"
        if dry_run:
            rows.append(
                {
                    "scen": name,
                    "max_tokens": max_tokens,
                    "prompt_sha256": hashlib.sha256(prompt.encode("utf-8")).hexdigest(),
                    "dry_run": True,
                }
            )
            continue
        body: dict[str, Any] = {
            "model": model,
            "messages": [{"role": "user", "content": prompt}],
            "max_tokens": max_tokens,
            "stream": False,
        }
        if temperature is not None:
            body["temperature"] = temperature
        try:
            payload, wall = _post_json(url, body, token, timeout)
            usage = payload.get("usage") if isinstance(payload.get("usage"), dict) else {}
            timings = payload.get("timings") if isinstance(payload.get("timings"), dict) else {}
            _, server_decode, source = _server_rates(payload)
            completion = usage.get("completion_tokens")
            if not isinstance(completion, int):
                completion = timings.get("predicted_n")
            if not isinstance(completion, int):
                completion = 0
            draft, accepted = _usage_or_timings_draft(payload)
            content = (
                ((payload.get("choices") or [{}])[0].get("message") or {}).get("content") or ""
            )
            rows.append(
                {
                    "scen": name,
                    "temp": "default" if temperature is None else temperature,
                    "prompt_tokens": usage.get("prompt_tokens"),
                    "completion_tokens": completion,
                    "decode_tps": server_decode,
                    "metrics_source": source,
                    "wall_s": round(wall, 3),
                    "wall_tps": round(completion / wall, 2) if completion > 0 and wall > 0 else None,
                    "draft_tokens": draft,
                    "draft_tokens_accepted": accepted,
                    "finish_reason": ((payload.get("choices") or [{}])[0] or {}).get("finish_reason"),
                    "completion_sha256": hashlib.sha256(content.encode("utf-8")).hexdigest(),
                    "prompt_sha256": hashlib.sha256(prompt.encode("utf-8")).hexdigest(),
                }
            )
        except Exception as exc:  # noqa: BLE001 - record error row and continue
            ok = False
            rows.append(
                {
                    "scen": name,
                    "prompt_sha256": hashlib.sha256(prompt.encode("utf-8")).hexdigest(),
                    "error": f"{type(exc).__name__}: {exc}"[:300],
                }
            )
        if settle > 0:
            time.sleep(settle)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    temporary = out_path.with_name(f".{out_path.name}.tmp")
    with temporary.open("w", encoding="utf-8") as handle:
        for row in rows:
            handle.write(json.dumps(row, sort_keys=True) + "\n")
    os.replace(temporary, out_path)
    return rows, ok


def _resolve_token(token_env: str | None) -> str | None:
    if token_env is None:
        return None
    if not token_env:
        raise ValueError("--token-env must name an environment variable")
    value = os.environ.get(token_env)
    if not value:
        raise ValueError(f"token environment variable {token_env!r} is not set or empty")
    return value


def _validate_url(raw: str) -> str:
    return LiveClient(raw, timeout=1).base_url


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="bench-probes.py",
        description="Fairness, PP-ladder, and decode-scenario probes for strixd.",
    )
    sub = parser.add_subparsers(dest="mode", required=True)

    fairness = sub.add_parser("fairness", help="Short-request TTFT / resident ITL fairness probe")
    fairness.add_argument("--url", default="http://127.0.0.1:8080")
    fairness.add_argument("--model", required=True)
    fairness.add_argument("--token-env", default=None)
    fairness.add_argument("--out", type=Path, default=Path("fairness-probe.json"))
    fairness.add_argument("--short-prompt", default=FairnessConfig.short_prompt)
    fairness.add_argument("--resident-prompt", default=FairnessConfig.resident_prompt)
    fairness.add_argument("--long-repeat", type=int, default=6500)
    fairness.add_argument("--resident-max-tokens", type=int, default=768)
    fairness.add_argument("--long-max-tokens", type=int, default=16)
    fairness.add_argument("--short-max-tokens", type=int, default=16)
    fairness.add_argument("--resident-delay", type=float, default=3.0)
    fairness.add_argument("--prefill-delay", type=float, default=1.5)
    fairness.add_argument("--join-timeout", type=float, default=1200.0)
    fairness.add_argument("--timeout", type=float, default=1200.0)
    fairness.add_argument(
        "--max-short-degradation-ratio",
        type=float,
        default=None,
        help="Optional enforcement threshold; report-only when omitted (LXC 156 calibration pending)",
    )
    fairness.add_argument(
        "--max-resident-itl-ms",
        type=float,
        default=None,
        help="Optional enforcement threshold; report-only when omitted",
    )

    ladder = sub.add_parser("pp-ladder", help="Cold prefill ladder with unique nonce prompts")
    ladder.add_argument("--base-url", "--url", dest="base_url", default="http://127.0.0.1:8080")
    ladder.add_argument("--model", required=True)
    ladder.add_argument("--token-env", default=None)
    ladder.add_argument("--out", type=Path, required=True, help="Output prefix (writes <out>-ladder.jsonl)")
    ladder.add_argument("--sizes", default=",".join(map(str, DEFAULT_LADDER_SIZES)))
    ladder.add_argument("--context", type=int, default=262144)
    ladder.add_argument("--timeout", type=float, default=1500.0)
    ladder.add_argument("--settle", type=float, default=3.0)
    ladder.add_argument("--nonce", default=None)
    ladder.add_argument("--dry-run", action="store_true")

    decode = sub.add_parser("decode", help="Five fixed decode scenarios")
    decode.add_argument("--base-url", "--url", dest="base_url", default="http://127.0.0.1:8080")
    decode.add_argument("--model", required=True)
    decode.add_argument("--token-env", default=None)
    decode.add_argument("--out", type=Path, required=True, help="Output prefix (writes <out>-decode.jsonl)")
    decode.add_argument("--timeout", type=float, default=1500.0)
    decode.add_argument("--settle", type=float, default=3.0)
    decode.add_argument("--nonce", default=None)
    decode.add_argument("--max-tokens-limit", type=int, default=None)
    decode.add_argument("--dry-run", action="store_true")
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    try:
        token = _resolve_token(args.token_env)
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2
    if args.mode == "fairness":
        try:
            base_url = _validate_url(args.url)
        except ValueError as exc:
            print(f"error: {exc}", file=sys.stderr)
            return 2
        thresholds = {
            "max_short_degradation_ratio": args.max_short_degradation_ratio,
            "max_resident_itl_ms": args.max_resident_itl_ms,
        }
        document, passed = run_fairness_probe(
            base_url,
            args.model,
            fairness_config_from_args(args),
            token=token,
            thresholds=thresholds,
        )
        atomic_write_json(args.out, document)
        print(
            f"FAIRNESS ratio={document['summary']['short_ttft_degradation_ratio']} "
            f"resident_itl_median={document['summary']['resident_itl_median_ms']} "
            f"resident_itl_max={document['summary']['resident_itl_max_ms']}"
        )
        for error in document["summary"]["errors"]:
            print(f"ERROR: {error}", file=sys.stderr)
        for violation in document["summary"]["violations"]:
            print(f"THRESHOLD: {violation}", file=sys.stderr)
        print(f"saved {args.out}")
        return 0 if passed else 1
    try:
        base_url = _validate_url(args.base_url)
        sizes = [int(part) for part in args.sizes.split(",") if part.strip()]
        if not sizes or any(size <= 0 for size in sizes):
            raise ValueError("--sizes must be positive integers")
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2
    if args.mode == "pp-ladder":
        out_path = Path(str(args.out) + "-ladder.jsonl")
        rows, ok = run_pp_ladder(
            base_url,
            args.model,
            out_path,
            sizes,
            args.context,
            token=token,
            timeout=args.timeout,
            settle=args.settle,
            nonce=args.nonce,
            dry_run=args.dry_run,
        )
        for row in rows:
            if row.get("error"):
                print(f"LADDER target={row['target']} ERROR {row['error']}", file=sys.stderr)
            elif row.get("skipped"):
                print(f"SKIP target={row['target']}: {row['reason']}")
            elif row.get("dry_run"):
                print(f"DRY target={row['target']} chars={row['prompt_chars']} sha={row['prompt_sha256'][:12]}")
            else:
                print(
                    f"LADDER target={row['target']} actual={row['prompt_tokens']} "
                    f"prefill_tps={row['prefill_tps']} wall={row['wall_s']}s"
                )
        print(f"saved {out_path}")
        return 0 if ok else 1
    out_path = Path(str(args.out) + "-decode.jsonl")
    rows, ok = run_decode_probe(
        base_url,
        args.model,
        out_path,
        token=token,
        timeout=args.timeout,
        settle=args.settle,
        nonce=args.nonce,
        max_tokens_limit=args.max_tokens_limit,
        dry_run=args.dry_run,
    )
    for row in rows:
        if row.get("error"):
            print(f"DECODE {row['scen']} ERROR {row['error']}", file=sys.stderr)
        elif row.get("dry_run"):
            print(f"DRY {row['scen']} max_tokens={row['max_tokens']}")
        else:
            print(
                f"DECODE {row['scen']} gen={row['completion_tokens']} "
                f"decode_tps={row['decode_tps']} wall={row['wall_s']}s finish={row['finish_reason']}"
            )
    print(f"saved {out_path}")
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
