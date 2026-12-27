#!/usr/bin/env python3
"""Entry point for the strixd serving benchmark.

Adapted from MBufo tools/mbufo/serving_bench.py (MIT, see
THIRD_PARTY_NOTICES.md). Defaults to the mixed copy/prose prompt used by
MBufo's serving_bench.py throughput wrapper.
"""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

MIXED_PROMPT = """First repeat this code exactly, with no comments and no code fence:

def order_total(prices, tax_rate, discount):
    total = 0
    for price in prices:
        total = total + price
    total = total - discount
    total = total * (1 + tax_rate)
    return round(total, 2)

def order_summary(names, prices, tax_rate, discount):
    lines = []
    for name, price in zip(names, prices):
        lines.append(f"{name}: {price:.2f}")
    total = order_total(prices, tax_rate, discount)
    lines.append(f"Total: {total:.2f}")
    return lines

Then write a long article, in plain paragraphs, explaining how rainbows form."""


def main(argv: list[str] | None = None) -> int:
    from strixd_verify.serving_bench import main as engine_main

    arguments = list(sys.argv[1:] if argv is None else argv)
    if not any(arg in ("-h", "--help") for arg in arguments):
        custom = ("--prompt", "--prompt-file", "--suite")
        if not any(arg.split("=", 1)[0] in custom for arg in arguments):
            arguments = [
                "--prompt",
                MIXED_PROMPT,
                "--prompt-repeat",
                "1",
                "--workload-id",
                "mixed-copy-prose-v1",
                *arguments,
            ]
    return engine_main(arguments)


if __name__ == "__main__":
    raise SystemExit(main())
