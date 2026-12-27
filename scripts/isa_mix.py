#!/usr/bin/env python3
"""Summarize the instruction mix of AMDGPU assembly listings (MB-10).

Adapted from MBufo tools/prof/isa_mix.py (Copyright (c) 2026 gufo
contributors, MIT License; pinned MBufo commit
235c2736e5a3eb2a1a9e14245f09733e7db81d3b). See
THIRD_PARTY_NOTICES.md for provenance and license terms.

Groups emitted instructions of a kernel into the categories that matter
on RDNA3 -- matrix (WMMA/VALU), LDS, global memory, waits/barriers --
and reports counts so a design change can be predicted before it is
measured.

Usage:
  python3 scripts/isa_mix.py out.s [kernel-name-substring] [--all] [--json]

With no substring every kernel in the file is listed by instruction count.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from collections import Counter
from pathlib import Path

def resolve_listing_path(raw: str | Path) -> Path:
    """Resolve a listing path and keep relative arguments inside the cwd."""
    candidate = Path(raw).expanduser()
    if not candidate.is_absolute():
        cwd = Path.cwd().resolve()
        resolved = (cwd / candidate).resolve()
        if not resolved.is_relative_to(cwd):
            raise ValueError(f"listing path escapes current directory: {raw!r}")
    else:
        resolved = candidate.resolve()
    if not resolved.exists():
        raise ValueError(f"listing not found: {raw!r}")
    return resolved


CATEGORIES = (
    ("matrix (wmma)", ("v_wmma",)),
    ("global load", ("global_load", "buffer_load", "flat_load")),
    ("global store", ("global_store", "buffer_store", "flat_store")),
    ("lds read", ("ds_read", "ds_load")),
    ("lds write", ("ds_write", "ds_store")),
    ("valu fp32 fma/mul/add", ("v_fma_f32", "v_fmac_f32", "v_mul_f32", "v_add_f32")),
    ("valu convert", ("v_cvt",)),
    ("valu packed", ("v_pk_", "v_dual", "v_dot")),
    ("valu other", ("v_",)),
    (
        "salu",
        (
            "s_add",
            "s_sub",
            "s_mul",
            "s_lshl",
            "s_lshr",
            "s_ashr",
            "s_and",
            "s_andn2",
            "s_or",
            "s_orn2",
            "s_xor",
            "s_xnor",
            "s_nand",
            "s_nor",
            "s_not",
            "s_cmp",
            "s_mov",
            "s_load",
            "s_store",
            "s_abs",
            "s_ff1",
            "s_flbit",
            "s_bfe",
            "s_bfm",
            "s_bitset",
            "s_sext",
            "s_cselect",
            "s_pack",
        ),
    ),
    ("waitcnt", ("s_waitcnt", "s_wait")),
    ("barrier", ("s_barrier",)),
    ("branch", ("s_branch", "s_cbranch")),
)


def kernels(text: str) -> dict[str, str]:
    """Return kernel label -> assembly body text."""
    out: dict[str, str] = {}
    # A kernel body runs from its label to the matching .Lfunc_end.
    # Labels carry a trailing "; @name" comment in clang output.
    for match in re.finditer(
        r"^([A-Za-z_][\w$.]*):[ \t]*(?:;[^\n]*)?\n", text, re.MULTILINE
    ):
        name = match.group(1)
        if name.startswith(".L"):
            continue
        end = text.find(".Lfunc_end", match.end())
        if end == -1:
            continue
        body = text[match.end() : end]
        if "v_" not in body and "s_endpgm" not in body:
            continue
        out[name] = body
    return out


def mix(body: str) -> Counter:
    counts: Counter = Counter()
    for raw in body.splitlines():
        line = raw.strip()
        if not line or line.startswith((".", ";", "//")) or line.endswith(":"):
            continue
        op = line.split()[0]
        # Strip trailing scheduling annotations/operands if attached.
        op = op.split(";", 1)[0]
        counts[op] += 1
    return counts


def summarize(name: str, counts: Counter) -> dict:
    total = sum(counts.values())
    claimed: set[str] = set()
    categories: list[dict] = []
    for label, prefixes in CATEGORIES:
        count = 0
        for op, occurrences in counts.items():
            if op in claimed:
                continue
            if op.startswith(prefixes):
                count += occurrences
                claimed.add(op)
        if count:
            categories.append(
                {
                    "label": label,
                    "count": count,
                    "percent": (100.0 * count / total) if total else 0.0,
                }
            )
    return {
        "kernel": name,
        "total": total,
        "categories": categories,
        "top_opcodes": [
            {"opcode": op, "count": count}
            for op, count in sorted(counts.items(), key=lambda kv: (-kv[1], kv[0]))[:12]
        ],
    }


def report(name: str, counts: Counter) -> None:
    total = sum(counts.values())
    summary = summarize(name, counts)
    print(f"\n{name}")
    print(f"  {'total instructions':<26} {total:>7}")
    for category in summary["categories"]:
        print(
            f"  {category['label']:<26} {category['count']:>7}  "
            f"{category['percent']:>5.1f}%"
        )
    print("  top opcodes:")
    for entry in summary["top_opcodes"]:
        print(f"    {entry['opcode']:<28} {entry['count']:>7}")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("listing", nargs="?", help="AMDGPU assembly listing (.s)")
    parser.add_argument("kernel", nargs="?", help="kernel-name substring")
    parser.add_argument(
        "--all", action="store_true", help="list all kernels instead of top 20"
    )
    parser.add_argument("--json", action="store_true", help="emit JSON summary")
    args = parser.parse_args(argv)
    if not args.listing:
        parser.print_help()
        return 2
    try:
        listing_path = resolve_listing_path(args.listing)
    except ValueError as error:
        print(f"error: {error}", file=sys.stderr)
        return 2
    text = listing_path.read_text(encoding="utf-8")
    found = kernels(text)
    if not found:
        print("no kernels found")
        return 1

    if args.kernel is None:
        counted = [
            (sum(mix(body).values()), name)
            for name, body in found.items()
        ]
        counted.sort(key=lambda item: (-item[0], item[1]))
        if not args.all:
            counted = counted[:20]
        if args.json:
            print(
                json.dumps(
                    [
                        {"kernel": name, "instructions": count}
                        for count, name in counted
                    ],
                    indent=2,
                )
            )
        else:
            for count, name in counted:
                print(f"{count:>8}  {name}")
        return 0

    hits = [(name, body) for name, body in sorted(found.items()) if args.kernel in name]
    if not hits:
        print(f"no kernel matching {args.kernel!r}; available:")
        for name in sorted(found):
            print(f"  {name}")
        return 1
    if args.json:
        print(
            json.dumps(
                [summarize(name, mix(body)) for name, body in hits],
                indent=2,
                sort_keys=True,
            )
        )
    else:
        for name, body in hits:
            report(name, mix(body))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
