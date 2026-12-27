# Adapted from MBufo (dardeaw/MBufo, MIT License, Copyright (c) 2026 gufo
# contributors) at commit 235c2736e5a3eb2a1a9e14245f09733e7db81d3b:
# tools/mbufo/verify/client.py. Changes for strixd: bearer-token auth,
# URL validation, /healthz + management endpoints, fixed get_json helper
# (MBufo's checks.py called a method the client did not implement), and
# optional SSE comment handling. See THIRD_PARTY_NOTICES.md.

"""Stdlib HTTP and SSE client for strixd's OpenAI-compatible API."""

from __future__ import annotations

import json
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass
from typing import Any


class ServerError(RuntimeError):
    """HTTP or transport failure returned by a strixd endpoint."""

    def __init__(self, status: int, message: str, body: Any = None) -> None:
        super().__init__(f"HTTP {status}: {message}")
        self.status = status
        self.body = body


@dataclass
class StreamResult:
    """Assembled OpenAI-compatible streaming chat completion response."""

    content: str
    reasoning: str
    tool_calls: list[dict[str, Any]]
    finish_reason: str | None
    usage: dict[str, Any] | None
    saw_done: bool


def validate_base_url(raw: str) -> str:
    """Normalize an operator-supplied base URL or raise ValueError."""
    parsed = urllib.parse.urlsplit(raw)
    if parsed.scheme not in ("http", "https"):
        raise ValueError(f"base URL scheme must be http or https: {raw!r}")
    if not parsed.hostname:
        raise ValueError(f"base URL must carry a host: {raw!r}")
    if parsed.username or parsed.password:
        raise ValueError("base URL must not carry embedded credentials")
    if parsed.query or parsed.fragment:
        raise ValueError("base URL must not carry a query or fragment")
    host = parsed.hostname
    if ":" in host:
        host = f"[{host}]"
    netloc = host
    if parsed.port:
        netloc = f"{host}:{parsed.port}"
    path = parsed.path.rstrip("/")
    return urllib.parse.urlunsplit((parsed.scheme, netloc, path, "", ""))


def extract_cached_tokens(usage: dict[str, Any] | None) -> int:
    """Return cached prompt token count across OpenAI-compatible shapes."""
    if not usage:
        return 0
    details = usage.get("prompt_tokens_details") or usage.get("input_tokens_details") or {}
    if isinstance(details, dict) and isinstance(details.get("cached_tokens"), int):
        return int(details["cached_tokens"])
    val = usage.get("cached_tokens")
    return int(val) if isinstance(val, int) else 0


def reports_cached_tokens(usage: dict[str, Any] | None) -> bool:
    """True when the usage object carries an explicit cached-token field."""
    if not isinstance(usage, dict):
        return False
    for key in ("prompt_tokens_details", "input_tokens_details"):
        details = usage.get(key)
        if isinstance(details, dict) and "cached_tokens" in details:
            return True
    return "cached_tokens" in usage


def extract_draft_counts(usage: dict[str, Any] | None) -> tuple[int, int]:
    """Return (draft_tokens, draft_tokens_accepted) from a usage object."""
    if not usage:
        return 0, 0
    proposed = usage.get("draft_tokens")
    accepted = usage.get("draft_tokens_accepted")
    return (
        int(proposed) if isinstance(proposed, int) else 0,
        int(accepted) if isinstance(accepted, int) else 0,
    )


def assemble_stream(frames: list[Any]) -> StreamResult:
    """Validate SSE frame sequence and assemble content, reasoning, calls, usage."""
    if not frames or frames[-1] != "[DONE]":
        raise ValueError("SSE stream does not end with [DONE]")
    chunks = frames[:-1]
    if not chunks:
        raise ValueError("SSE stream has no JSON data frames")
    if any(not isinstance(chunk, dict) for chunk in chunks):
        raise ValueError("SSE stream contains a non-object data frame")

    ids = {c.get("id") for c in chunks if c.get("id") is not None}
    if len(ids) > 1:
        raise ValueError(f"chunk ids differ within one stream: {sorted(ids)!r}")

    first_choices = chunks[0].get("choices") or []
    if not first_choices or not isinstance(first_choices, list):
        raise ValueError("first SSE chunk has no choices")
    first_choice = first_choices[0]
    if not isinstance(first_choice, dict):
        raise ValueError("first SSE choice is not an object")
    first_delta = first_choice.get("delta") or {}
    if not isinstance(first_delta, dict) or first_delta.get("role") != "assistant":
        raise ValueError(f"first SSE chunk lacks assistant role: {first_delta!r}")

    content_parts: list[str] = []
    reasoning_parts: list[str] = []
    calls: dict[int, dict[str, Any]] = {}
    finishes: list[str] = []
    usage: dict[str, Any] | None = None

    for chunk in chunks:
        if "error" in chunk:
            raise ValueError(f"error frame inside SSE stream: {chunk['error']!r}")
        if chunk.get("usage") is not None:
            usage = chunk["usage"]
            if not isinstance(usage, dict):
                raise ValueError("SSE usage frame is not an object")
            if chunk.get("choices"):
                raise ValueError("final usage frame must have empty choices")
            continue
        choices = chunk.get("choices") or []
        if not isinstance(choices, list):
            raise ValueError("SSE choices must be a list")
        for choice in choices:
            if not isinstance(choice, dict):
                raise ValueError("SSE choice is not an object")
            delta = choice.get("delta") or {}
            if not isinstance(delta, dict):
                raise ValueError("SSE delta is not an object")
            content = delta.get("content")
            if isinstance(content, str) and content:
                content_parts.append(content)
            reasoning = delta.get("reasoning_content")
            if isinstance(reasoning, str) and reasoning:
                reasoning_parts.append(reasoning)
            for tc in delta.get("tool_calls") or []:
                if not isinstance(tc, dict):
                    raise ValueError("SSE tool_call delta is not an object")
                idx = tc.get("index", 0)
                if isinstance(idx, bool) or not isinstance(idx, int) or idx < 0:
                    raise ValueError(f"invalid tool_call index: {idx!r}")
                slot = calls.setdefault(
                    idx,
                    {
                        "id": None,
                        "type": tc.get("type") or "function",
                        "function": {"name": "", "arguments": ""},
                        "_named": 0,
                    },
                )
                if tc.get("id"):
                    if slot["id"] is not None and slot["id"] != tc["id"]:
                        raise ValueError(f"conflicting tool_call id for index {idx}")
                    slot["id"] = tc["id"]
                fn = tc.get("function") or {}
                if not isinstance(fn, dict):
                    raise ValueError(f"tool_call {idx} function is not an object")
                if fn.get("name"):
                    slot["function"]["name"] += str(fn["name"])
                    slot["_named"] += 1
                if fn.get("arguments"):
                    slot["function"]["arguments"] += str(fn["arguments"])
            if choice.get("finish_reason"):
                finishes.append(choice["finish_reason"])

    if len(finishes) != 1:
        raise ValueError(f"expected exactly one finish_reason, got {finishes!r}")
    if usage is None:
        raise ValueError("missing final usage frame despite include_usage=true")

    ordered_calls: list[dict[str, Any]] = []
    for idx in sorted(calls):
        entry = calls[idx]
        if not entry["id"] or not entry["function"]["name"] or entry["_named"] != 1:
            raise ValueError(f"tool_call {idx} missing unique id/name: {entry!r}")
        ordered_calls.append(
            {
                "id": entry["id"],
                "type": entry["type"],
                "function": entry["function"],
            }
        )

    return StreamResult(
        content="".join(content_parts),
        reasoning="".join(reasoning_parts),
        tool_calls=ordered_calls,
        finish_reason=finishes[0],
        usage=usage,
        saw_done=True,
    )


class LiveClient:
    """Thin urllib client for a running strixd gateway."""

    def __init__(self, base_url: str, timeout: int = 180, token: str | None = None) -> None:
        self.base_url = validate_base_url(base_url)
        self.timeout = timeout
        self._token = token

    def _auth_headers(self) -> dict[str, str]:
        if self._token:
            return {"Authorization": f"Bearer {self._token}"}
        return {}

    def request_json(
        self,
        method: str,
        path: str,
        payload: dict[str, Any] | None = None,
        timeout: int | float | None = None,
    ) -> dict[str, Any]:
        body = json.dumps(payload).encode("utf-8") if payload is not None else None
        headers = self._auth_headers()
        if payload is not None:
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(
            self.base_url + path, data=body, headers=headers, method=method
        )
        try:
            with urllib.request.urlopen(req, timeout=timeout or self.timeout) as resp:
                raw = resp.read().decode("utf-8", errors="replace")
                parsed = json.loads(raw) if raw else {}
                if not isinstance(parsed, dict):
                    raise ValueError("response JSON is not an object")
                return parsed
        except urllib.error.HTTPError as exc:
            raw = exc.read().decode("utf-8", errors="replace")
            try:
                parsed = json.loads(raw)
            except ValueError:
                parsed = raw
            raise ServerError(exc.code, raw[:300], parsed) from exc
        except urllib.error.URLError as exc:
            raise ServerError(0, f"transport error: {exc.reason}") from exc

    def get_json(self, path: str, timeout: int | None = None) -> dict[str, Any]:
        return self.request_json("GET", path, timeout=timeout)

    def healthz(self) -> dict[str, Any]:
        return self.request_json("GET", "/healthz", timeout=15)

    # MBufo name; strixd exposes /healthz (public) and /api/v1/health.
    def health(self) -> dict[str, Any]:
        return self.healthz()

    def models(self) -> dict[str, Any]:
        return self.request_json("GET", "/v1/models", timeout=20)

    def slots(self) -> dict[str, Any]:
        return self.request_json("GET", "/api/v1/slots", timeout=20)

    def memory(self) -> dict[str, Any]:
        return self.request_json("GET", "/api/v1/memory", timeout=20)

    def chat(
        self, payload: dict[str, Any], timeout: int | None = None
    ) -> dict[str, Any]:
        body = dict(payload, stream=False)
        body.pop("stream_options", None)
        return self.request_json("POST", "/v1/chat/completions", body, timeout=timeout)

    def chat_stream_frames(
        self, payload: dict[str, Any], timeout: int | None = None
    ) -> list[Any]:
        body = dict(payload)
        body["stream"] = True
        options = dict(body.get("stream_options") or {})
        options["include_usage"] = True
        body["stream_options"] = options
        headers = {**self._auth_headers(), "Content-Type": "application/json", "Accept": "text/event-stream"}
        req = urllib.request.Request(
            self.base_url + "/v1/chat/completions",
            data=json.dumps(body).encode("utf-8"),
            headers=headers,
            method="POST",
        )
        frames: list[Any] = []
        try:
            with urllib.request.urlopen(req, timeout=timeout or self.timeout) as resp:
                ctype = resp.headers.get("Content-Type", "")
                if not ctype.lower().startswith("text/event-stream"):
                    raise ValueError(f"unexpected stream Content-Type: {ctype!r}")
                for raw_line in resp:
                    line = raw_line.decode("utf-8", errors="replace").strip()
                    if not line or line.startswith(":"):
                        continue
                    if not line.startswith("data:"):
                        continue
                    data = line[5:].strip()
                    if data == "[DONE]":
                        frames.append("[DONE]")
                        break
                    try:
                        frames.append(json.loads(data))
                    except ValueError as exc:
                        raise ValueError(f"invalid SSE JSON frame: {data[:120]!r}") from exc
        except urllib.error.HTTPError as exc:
            raw = exc.read().decode("utf-8", errors="replace")
            try:
                parsed = json.loads(raw)
            except ValueError:
                parsed = raw
            raise ServerError(exc.code, raw[:300], parsed) from exc
        except urllib.error.URLError as exc:
            raise ServerError(0, f"transport error: {exc.reason}") from exc
        return frames

    def chat_stream(
        self, payload: dict[str, Any], timeout: int | None = None
    ) -> StreamResult:
        frames = self.chat_stream_frames(payload, timeout=timeout)
        return assemble_stream(frames)
