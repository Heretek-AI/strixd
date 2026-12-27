# Adapted from MBufo (dardeaw/MBufo, MIT License, Copyright (c) 2026 gufo
# contributors) at commit 235c2736e5a3eb2a1a9e14245f09733e7db81d3b:
# tools/mbufo/verify/checks.py helper functions. See THIRD_PARTY_NOTICES.md.

"""Shared text-quality checks for live verification and wire tests."""

from __future__ import annotations

import base64
import random
import re
import struct
import zlib


class GateFailure(AssertionError):
    """Raised when a verification gate fails an invariant."""


LEAK_PATTERNS = (
    "<|message_model|>",
    "<|message_user|>",
    "<|message_system|>",
    "<|message_tool|>",
    "<|content_thinking|>",
    "<|content_text|>",
    "<|content_invoke_tool_json|>",
    "<|content_model_end_sampling|>",
    "<|content_xml|>",
    "<|end_message|>",
    "<|tool_call>",
    "<tool_call|>",
    "<tool_call>",
    "</tool_call>",
    "<tool_call:opensource>",
    "</tool_call:opensource>",
    "<tool_calls:opensource>",
    "</tool_calls:opensource>",
    "<｜DSML｜",
    "<atem:",
    # Generic chat-template control tokens (llama.cpp / Qwen / Llama 3 /
    # vision templates) that must never leak into user-visible content.
    "<|endoftext|>",
    "<|im_start|>",
    "<|im_end|>",
    "<|vision_start|>",
    "<|vision_end|>",
    "<|start_header_id|>",
    "<|end_header_id|>",
    "<|eot_id|>",
)

GARBLED_PATTERNS = (
    "appears garbled",
    "might have been a bit garbled",
    "mix of random words",
    "random characters",
    "cannot understand your message",
)


def compute_repetition_ratio(text: str, n: int = 4) -> tuple[float, int]:
    """Compute n-gram repetition ratio (0.0..1.0) and total n-gram count."""
    units = re.findall(r"[A-Za-z0-9_]+|[\u4e00-\u9fff]", text)
    if len(units) < n:
        return 0.0, 0
    grams = [tuple(units[i : i + n]) for i in range(len(units) - n + 1)]
    total = len(grams)
    return (total - len(set(grams))) / total, total


def find_text_defect(text: str) -> str | None:
    """Return a defect description if text leaks tags, repeats, or garbles."""
    if not text:
        return None
    for pat in LEAK_PATTERNS:
        if pat in text:
            return f"leaked control tag {pat!r}"
    low = text.lower()
    for pat in GARBLED_PATTERNS:
        if pat in low:
            return f"garbled refusal pattern {pat!r}"
    if "\ufffd" in text:
        return "contains U+FFFD replacement character"
    if re.search(r"[\ue000-\uf8ff]", text):
        return f"contains private-use garbage in {text[:60]!r}"
    if re.search(r"[\U00010000-\U0010ffff]", text.strip()[:8]):
        return f"starts with stray supplementary token garbage {text[:40]!r}"
    if re.search(r"([A-Za-z0-9\u4e00-\u9fff][^,\n]{1,24}?)\1{4,}", text):
        return f"excessive consecutive phrase repetition in {text[:60]!r}"
    rep_ratio, total_grams = compute_repetition_ratio(text)
    if total_grams >= 20 and rep_ratio > 0.45:
        return (
            f"high 4-gram repetition ratio={rep_ratio:.2f} "
            f"(total_4grams={total_grams})"
        )
    return None


def assert_clean_text(text: str, what: str, allow_empty: bool = False) -> None:
    """Assert text is non-empty (unless allowed), readable, and leak-free."""
    if not text.strip():
        if allow_empty:
            return
        raise GateFailure(f"{what} is empty")
    defect = find_text_defect(text)
    if defect:
        raise GateFailure(f"{what}: {defect}")
    if not re.search(r"[A-Za-z0-9\u4e00-\u9fff]", text):
        raise GateFailure(f"{what} has no readable characters: {text[:80]!r}")


def make_split_png_b64(width: int = 128, height: int = 128) -> str:
    """Build a crisp left-red / right-blue RGB PNG as a base64 string."""

    def chunk(kind: bytes, data: bytes) -> bytes:
        return (
            struct.pack(">I", len(data))
            + kind
            + data
            + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF)
        )

    half = width // 2
    row = b"\x00" + (b"\xff\x00\x00" * half) + (b"\x00\x00\xff" * (width - half))
    raw = zlib.compress(row * height)
    png = (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
        + chunk(b"IDAT", raw)
        + chunk(b"IEND", b"")
    )
    return base64.b64encode(png).decode("ascii")


def words(count: int, seed: int) -> str:
    """Deterministic pseudo-word filler for cache/history prompts."""
    rng = random.Random(seed)
    vocab = (
        "alpha bravo charlie delta echo foxtrot golf "
        "hotel india juliet kilo lima mike"
    ).split()
    return " ".join(f"{rng.choice(vocab)}{rng.randint(0, 99)}" for _ in range(count))
