#!/usr/bin/env python3
"""Stage-rollup / idle-gap profiler for rocprofv3 SQLite traces (MB-10).

Adapted from MBufo tools/prof/prof.py (Copyright (c) 2026 gufo
contributors, MIT License; pinned MBufo commit
235c2736e5a3eb2a1a9e14245f09733e7db81d3b, stage map at prof.py:44).
See THIRD_PARTY_NOTICES.md for provenance and license terms.

Reports three things that drive optimization decisions on gfx1151:

* pipeline stage rollup -- kernels grouped into pipeline stages, so a
  change is scored against the stage it targets rather than a kernel
  name;
* occupancy of the timeline -- GPU busy time versus wall span, plus the
  largest idle gaps and the dispatch preceding each gap, making launch-
  bound and host-bound phases visible;
* A/B comparison -- two traces diffed per kernel and per stage.

``--passes GAP_MS`` splits the timeline wherever the GPU idles longer
than GAP_MS and lists every pass (for example a warm-up prefill and the
timed pass). ``--pass N`` restricts tables to one pass: a first pass over
freshly uploaded weights can be several times slower than the timed one.

Usage:
  python3 scripts/prof.py run [-o DIR] [--stages generic] -- <command> [args...]
  python3 scripts/prof.py show DB [--stages generic] [--top N] [--gaps N]
                                 [--json] [--passes GAP_MS] [--pass N]
  python3 scripts/prof.py diff BEFORE_DB AFTER_DB [--stages generic] [--top N]

``run`` requires rocprofv3 on PATH; ``show`` and ``diff`` only need
Python and an existing rocprofv3 SQLite database.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile
from collections import defaultdict
from dataclasses import dataclass, field

PROFILE_SCHEMA = "strixd.trace-profile.v1"

# Kernel-name substring -> pipeline stage. First match wins, so order matters.
# The model-specific maps are retained from MBufo; "generic" is the strixd
# default for engine traces that do not match a dedicated map.
STAGE_MAPS: dict[str, list[tuple[str, str]]] = {
    "generic": [
        ("Attention", "attention"),
        ("attention", "attention"),
        ("FlashAttn", "attention"),
        ("flash_attn", "attention"),
        ("Cijk", "gemm"),
        ("gemm", "gemm"),
        ("matmul", "gemm"),
        ("GEMM", "gemm"),
        ("Quant", "quantize"),
        ("quantize", "quantize"),
        ("RMSNorm", "norm"),
        ("RmsNorm", "norm"),
        ("Norm", "norm"),
        ("RoPE", "rope"),
        ("Rope", "rope"),
        ("SwiGLU", "activation"),
        ("SwiGlu", "activation"),
        ("Argmax", "sample"),
        ("Embedding", "embed"),
        ("Embed", "embed"),
        ("fillBuffer", "runtime: fill"),
        ("copyBuffer", "runtime: copy"),
    ],
    "h3": [
        ("WmmaAttention", "attention"),
        ("ShortAttention", "attention"),
        ("h3_attention_forward", "attention"),
        ("gemm_softmax_gemm", "attention"),
        ("PackValues", "attention: packing"),
        ("QkvProjection", "projections/norm/rope"),
        ("HiddenProjection", "projections"),
        ("FfnUpProjection", "projections/activation"),
        ("PackDense", "projections: packing"),
        ("Cijk", "projections"),
        ("GroupedQkv", "norm/rope"),
        ("AdaLn", "modulation"),
        ("Gate", "residual/norm"),
        ("SwiGlu", "activation"),
        ("Rms", "normalization"),
        ("fillBuffer", "runtime: fill"),
        ("copyBuffer", "runtime: copy"),
    ],
    "qwen-image": [
        ("PackDense", "projections: packing"),
        ("DenseProjection", "projections: native bf16"),
        ("GatedProjection", "projections: fused feed-forward"),
        ("Cijk", "projections/attention: blas"),
        ("gemm", "projections/attention: blas"),
        ("NormKernel", "normalization"),
        ("WaveNorm", "normalization"),
        ("NormModulation", "normalization/modulation"),
        ("RmsRotary", "normalization/rotary"),
        ("Softmax", "attention: softmax"),
        ("FusedAttention", "attention: fused"),
        ("HeadLayout", "attention: layout"),
        ("Rotary", "rotary embeddings"),
        ("Im2col", "vae: convolution layout"),
        ("ImplicitConvolution3", "vae: convolution"),
        ("Shortcut", "vae: residual shuffle"),
        ("Modulation", "dit: modulation"),
        ("Elementwise", "activation/residual"),
        ("Bias", "projection bias"),
        ("Bf16ToFloat", "attention/observer: conversion"),
        ("FloatToBf16", "conversion"),
        ("CopyColumns", "projection layout"),
        ("Embedding", "text: embedding"),
        ("copyBuffer", "runtime: copy"),
        ("fillBuffer", "runtime: fill"),
    ],
    "qwen-asr": [
        ("TextDecodeGemv", "text: projections"),
        ("TextRowGemv", "text: projections"),
        ("TextDecodeAttention", "text: attention"),
        ("TextBatchedAttention", "text: attention"),
        ("TextArgmax", "text: greedy selection"),
        ("TextQkNorm", "text: norm/rope"),
        ("ResidualAddRMSNorm", "text: norm"),
        ("TextRMSNorm", "text: norm"),
        ("Cijk", "blas: audio/prefill"),
        ("Attention", "audio: attention"),
        ("Conv", "audio: convolution"),
        ("LayerNorm", "audio: norm"),
        ("SwiGLU", "text: swiglu"),
        ("Embedding", "text: embed"),
        ("Bfloat16", "convert/support"),
        ("fillBuffer", "runtime: fill"),
        ("copyBuffer", "runtime: copy"),
    ],
    "qwen-tts": [
        ("Bfloat16Gemv", "talker/predictor: projections"),
        ("Bfloat16Attention", "talker/predictor: attention"),
        ("Bfloat16QkNorm", "talker/predictor: norm/rope"),
        ("Bfloat16ResidualAddRMSNorm", "talker/predictor: norm"),
        ("Bfloat16SwiGlu", "talker/predictor: swiglu"),
        ("Bfloat16Bias", "projection epilogues"),
        ("Cijk", "blas: prefill/waveform"),
        ("TransposeConvWeight", "loading: weight transpose"),
        ("CausalConv", "waveform: convolution layout"),
        ("SnakeBeta", "waveform: activation"),
        ("Attention", "waveform: attention"),
        ("Embedding", "embed"),
        ("Bfloat16", "convert/support"),
        ("Argmax", "sample"),
        ("fillBuffer", "runtime: fill"),
        ("copyBuffer", "runtime: copy"),
    ],
    "qwen-flash": [
        ("mul_mat_q8_decode_batch", "dense: quantized vectors"),
        ("RoutedF16", "moe: f16 projections"),
        ("mul_mat_vec_moe_batch", "moe: grouped gate/up"),
        ("mul_mat_vec_moe_grouped", "moe: grouped gate/up"),
        ("mul_mat_vec_q_moe", "moe: quantized vectors"),
        ("mul_mat_q", "moe/dense: mmq"),
        ("qfn_q8_hc_down", "hyperconnections: down projection"),
        ("mul_mat_vec_q8", "dense: quantized vectors"),
        ("DenseF16", "dense: f16 projections"),
        ("WKQuantA8", "dense: int8 projections"),
        ("W8A8", "dense: int8 projections"),
        ("SmallGemm", "dense: small projections"),
        ("SelectScore", "attention: indexer scores"),
        ("SelectMark", "attention: exact selection"),
        ("PoolIndexer", "attention: indexer pooling"),
        ("Attention", "attention"),
        ("HcMix", "hyperconnections: mixing"),
        ("HcCombine", "hyperconnections: residual"),
        ("Gdn", "ssm: deltanet"),
        ("Ssm", "ssm: convolution/prologue"),
        ("Quantize", "quantize"),
        ("quantize", "quantize"),
        ("Norm", "norm"),
        ("Rope", "rope"),
        ("Argmax", "sample"),
        ("Mtp", "mtp: support"),
        ("Embed", "embed"),
        ("Ngram", "ngram"),
        ("Moe", "moe: routing/layout"),
        ("Router", "moe: routing/layout"),
        ("Expert", "moe: routing/layout"),
        ("fillBuffer", "runtime: fill"),
        ("copyBuffer", "runtime: copy"),
    ],
    "ds4": [
        ("moe_gate_up", "moe: gate+up"),
        ("moe_down", "moe: down"),
        ("moe_sum", "moe: reduce"),
        ("moe_", "moe: routing/layout"),
        ("mul_mat_q", "moe/dense: mmq"),
        ("dspark", "support: markov/fusion"),
        ("indexer", "attention: indexer"),
        ("compress", "attention: compressor"),
        ("attention", "attention"),
        ("attn_", "attention"),
        ("flash_attn", "attention"),
        ("hc_", "hyperconnections"),
        ("matmul", "dense projections"),
        ("Cijk", "dense: hipblaslt"),
        ("gemm", "dense: gemm"),
        ("rms", "norm"),
        ("rope", "rope"),
        ("quantize", "quantize"),
        ("f16", "convert/dense"),
        ("argmax", "sample"),
        ("fillBuffer", "runtime: fill"),
        ("copyBuffer", "runtime: copy"),
    ],
    "qwen": [
        ("SmallBatchKQuantExact", "gemm: exact k-quant verification"),
        ("SmallBatchQ8_0Exact", "gemm: exact q8 verification"),
        ("BatchedExactBf16", "gemm: exact bf16 verification"),
        ("WKQuantA8Blocked", "gemm: k-quant prefill"),
        ("HalfPrefillGemmKernel", "gemm: quant x fp16 prefill"),
        ("HalfNorm", "norm+fp16"),
        ("HalfCast", "convert"),
        ("dflash_selector", "draft: selector"),
        ("dflash_noncausal_attention", "draft: attention"),
        ("dflash_grouped_dynamic_conv", "draft: convolution"),
        ("W8A8Dual", "gemm: ffn gate+up"),
        ("W8A8Blocked", "gemm: blocked w8a8"),
        ("W8A8Wmma", "gemm: w8a8 16-row"),
        ("Cijk", "gemm: hipblaslt bf16"),
        ("TiledBatchedQ8_0GEMM", "gemm: tiled q8"),
        ("QuantGEMV", "gemm: quant gemv"),
        ("GEMVKernel", "gemm: gemv"),
        ("hipblas", "gemm: hipblas"),
        ("DeltaNetPrep", "ssm: deltanet prologue"),
        ("DeltaNet", "ssm: deltanet recurrence"),
        ("SSMConv", "ssm: conv1d"),
        ("SSMPostNormGate", "ssm: post-norm gate"),
        ("SSM", "ssm: other"),
        ("Attention", "attention"),
        ("QKNormRoPE", "attention: qk-norm+rope+kv"),
        ("RoPE", "attention: rope"),
        ("PackTiledAttentionKv", "attention: kv pack"),
        ("FusedRMSNormQuantize", "norm+quantize (fused)"),
        ("SwiGLU", "ffn: swiglu"),
        ("Quantize", "quantize: activations"),
        ("RMSNorm", "norm"),
        ("ResidualAdd", "residual"),
        ("FloatToBfloat16", "convert"),
        ("Embedding", "embed"),
        ("UnpackQG", "unpack"),
        ("Argmax", "sample"),
        ("Dequantize", "dequant"),
        ("fillBuffer", "runtime: fill"),
        ("copyBuffer", "runtime: copy"),
    ],
}


def stage_of(name: str, stages: list[tuple[str, str]]) -> str:
    for needle, stage in stages:
        if needle in name:
            return stage
    return "other"


def short(name: str) -> str:
    """Shorten a mangled kernel name while keeping shape-distinct templates."""
    if not name or not name.strip():
        return "<unnamed: internal-linkage kernel>"
    name = name.replace("(anonymous namespace)::", "")
    # Enum template arguments contain casts such as "(GgmlType)12";
    # cutting at that parenthesis merges different quantizations/widths.
    depth = 0
    for index, character in enumerate(name):
        if character == "<":
            depth += 1
        elif character == ">":
            depth = max(0, depth - 1)
        elif character == "(" and depth == 0:
            name = name[:index]
            break
    for prefix in ("void ", "mbufo::hip::", "mbufo::", "gufo::", "strixd::"):
        name = name.replace(prefix, "")
    return name


@dataclass
class KernelStat:
    calls: int = 0
    ns: float = 0.0
    max_ns: float = 0.0
    shape: str = ""
    grids: set[str] = field(default_factory=set)


@dataclass
class Pass:
    start_ns: float
    dispatches: int
    kernel_ns: float
    span_ns: float
    busy_ns: float = 0.0


@dataclass
class Profile:
    kernels: dict[str, KernelStat]
    busy_ns: float
    wall_ns: float
    gaps: list[tuple[float, str, str]]  # (ns, before, after)
    invalid_dispatches: int = 0
    passes: list[Pass] = field(default_factory=list)

    @property
    def total_ns(self) -> float:
        return sum(stat.ns for stat in self.kernels.values())

    @property
    def dispatches(self) -> int:
        return sum(stat.calls for stat in self.kernels.values())


def union_busy_ns(intervals: list[tuple[float, float]]) -> float:
    """Return total covered time for half-open kernel intervals."""
    if not intervals:
        return 0.0
    ordered = sorted((start, end) for start, end in intervals if end > start)
    if not ordered:
        return 0.0
    total = 0.0
    current_start, current_end = ordered[0]
    for start, end in ordered[1:]:
        if start > current_end:
            total += current_end - current_start
            current_start, current_end = start, end
        elif end > current_end:
            current_end = end
    total += current_end - current_start
    return total


def split_passes(rows: list[tuple], gap_ns: float) -> list[list[tuple]]:
    """Group dispatches (sorted by start) wherever the GPU idles > gap_ns."""
    passes: list[list[tuple]] = []
    current: list[tuple] = []
    last_end: float | None = None
    for row in rows:
        start, end = row[1], row[2]
        if end <= start:
            continue
        if last_end is not None and start - last_end > gap_ns:
            if current:
                passes.append(current)
            current = []
        current.append(row)
        last_end = end if last_end is None else max(last_end, end)
    if current:
        passes.append(current)
    return passes


def load(
    db_path: str,
    pass_gap_ms: float | None = None,
    pass_index: int | None = None,
) -> Profile:
    if not os.path.exists(db_path):
        raise SystemExit(f"{db_path}: database not found")
    try:
        conn = sqlite3.connect(db_path)
        try:
            rows = conn.execute(
                """
                SELECT ks.display_name, kd.start, kd.end,
                       kd.grid_size_x, kd.grid_size_y, kd.grid_size_z,
                       kd.workgroup_size_x, kd.workgroup_size_y, kd.workgroup_size_z
                FROM rocpd_kernel_dispatch kd
                JOIN rocpd_info_kernel_symbol ks ON ks.id = kd.kernel_id
                ORDER BY kd.start
                """
            ).fetchall()
        finally:
            conn.close()
    except sqlite3.Error as error:
        raise SystemExit(
            f"{db_path}: cannot read rocprofv3 tables "
            "(rocpd_kernel_dispatch / rocpd_info_kernel_symbol): "
            f"{error}"
        ) from error
    if not rows:
        raise SystemExit(f"{db_path}: no kernel dispatches recorded")

    passes: list[Pass] = []
    if pass_index is not None and pass_gap_ms is None:
        raise SystemExit("--pass requires --passes GAP_MS")
    if pass_gap_ms is not None:
        groups = split_passes(rows, pass_gap_ms * 1e6)
        if not groups:
            raise SystemExit(f"{db_path}: no valid dispatches for pass splitting")
        for group in groups:
            kernel_ns = sum(float(row[2] - row[1]) for row in group)
            span_ns = float(max(row[2] for row in group) - group[0][1])
            busy_ns = union_busy_ns(
                [(float(row[1]), float(row[2])) for row in group]
            )
            passes.append(
                Pass(
                    float(group[0][1] - rows[0][1]),
                    len(group),
                    kernel_ns,
                    span_ns,
                    busy_ns,
                )
            )
        if pass_index is not None:
            if not 0 <= pass_index < len(groups):
                raise SystemExit(
                    f"{db_path}: pass {pass_index} out of range "
                    f"(0..{len(groups) - 1})"
                )
            rows = groups[pass_index]

    kernels: dict[str, KernelStat] = defaultdict(KernelStat)
    intervals: list[tuple[float, float, str]] = []
    invalid_dispatches = 0
    for name, start, end, gx, gy, gz, wx, wy, wz in rows:
        if end <= start:
            invalid_dispatches += 1
            continue
        key = short(name)
        dur = float(end - start)
        stat = kernels[key]
        stat.calls += 1
        stat.ns += dur
        wg = wx * wy * wz or 1
        blocks = (
            gx // wx if wx else gx,
            gy // wy if wy else gy,
            gz // wz if wz else gz,
        )
        stat.grids.add(f"{blocks[0]}x{blocks[1]}x{blocks[2]}/{wg}")
        if dur > stat.max_ns:
            stat.max_ns = dur
            stat.shape = f"blocks={blocks[0]}x{blocks[1]}x{blocks[2]} wg={wg}"
        intervals.append((float(start), float(end), key))

    if not intervals:
        raise SystemExit(f"{db_path}: no valid kernel dispatches recorded")

    # Union of busy intervals plus the biggest idle gaps between them.
    intervals.sort()
    busy = 0.0
    gaps: list[tuple[float, str, str]] = []
    cur_start, cur_end, cur_name = intervals[0]
    prev_name = cur_name
    for start, end, name in intervals[1:]:
        if start > cur_end:
            busy += cur_end - cur_start
            gaps.append((start - cur_end, prev_name, name))
            cur_start, cur_end = start, end
            prev_name = name
        elif end > cur_end:
            cur_end = end
            prev_name = name
    busy += cur_end - cur_start
    wall = cur_end - intervals[0][0]
    gaps.sort(reverse=True)
    return Profile(
        dict(kernels), busy, wall, gaps, invalid_dispatches, passes
    )


def rollup(
    prof: Profile, stages: list[tuple[str, str]]
) -> dict[str, tuple[int, float]]:
    out: dict[str, list[float]] = defaultdict(lambda: [0, 0.0])
    for name, stat in prof.kernels.items():
        entry = out[stage_of(name, stages)]
        entry[0] += stat.calls
        entry[1] += stat.ns
    return {key: (int(value[0]), value[1]) for key, value in out.items()}


def _stage_list(name: str) -> list[tuple[str, str]]:
    if not name:
        return []
    if name not in STAGE_MAPS:
        raise SystemExit(
            f"unknown stage map {name!r}; available: "
            + ", ".join(sorted(STAGE_MAPS))
        )
    return STAGE_MAPS[name]


def cmd_show(args: argparse.Namespace) -> int:
    prof = load(args.db, args.passes, getattr(args, "pass_index", None))
    stages = _stage_list(args.stages)
    total = prof.total_ns

    if prof.passes and not args.json:
        print(
            f"-- passes (idle gaps > {args.passes:g} ms; passes under 5 ms "
            "of kernel time omitted) --"
        )
        print(
            f"{'pass':>5} {'start ms':>10} {'dispatches':>10} "
            f"{'kernel ms':>10} {'span ms':>9} {'idle ms':>8}"
        )
        for index, entry in enumerate(prof.passes):
            if entry.kernel_ns < 5e6:
                continue
            print(
                f"{index:>5} {entry.start_ns / 1e6:>10.1f} "
                f"{entry.dispatches:>10} {entry.kernel_ns / 1e6:>10.1f} "
                f"{entry.span_ns / 1e6:>9.1f} "
                f"{(entry.span_ns - entry.busy_ns) / 1e6:>8.1f}"
            )
        selected = getattr(args, "pass_index", None)
        print(
            "\ntables below cover "
            + (f"pass {selected}" if selected is not None else "the whole trace")
        )

    if args.json:
        document = {
            "schema": PROFILE_SCHEMA,
            "total_ms": total / 1e6,
            "busy_ms": prof.busy_ns / 1e6,
            "wall_ms": prof.wall_ns / 1e6,
            "idle_ms": (prof.wall_ns - prof.busy_ns) / 1e6,
            "dispatches": prof.dispatches,
            "invalid_dispatches": prof.invalid_dispatches,
            "kernels": {
                name: {
                    "calls": stat.calls,
                    "ms": stat.ns / 1e6,
                    "shape": stat.shape,
                }
                for name, stat in prof.kernels.items()
            },
            "stages": {
                key: {"calls": calls, "ms": ns / 1e6}
                for key, (calls, ns) in rollup(prof, stages).items()
            },
            "gaps": [
                {"ms": ns / 1e6, "before": before, "after": after}
                for ns, before, after in prof.gaps[: args.gaps]
            ],
            "passes": [
                {
                    "index": index,
                    "start_ms": entry.start_ns / 1e6,
                    "dispatches": entry.dispatches,
                    "kernel_ms": entry.kernel_ns / 1e6,
                    "busy_ms": entry.busy_ns / 1e6,
                    "span_ms": entry.span_ns / 1e6,
                    "idle_ms": (entry.span_ns - entry.busy_ns) / 1e6,
                }
                for index, entry in enumerate(prof.passes)
            ],
        }
        print(json.dumps(document, indent=2, sort_keys=True))
        return 0

    idle = prof.wall_ns - prof.busy_ns
    print(f"dispatches      : {prof.dispatches}")
    if prof.invalid_dispatches:
        print(f"invalid records : {prof.invalid_dispatches} (ignored)")
    print(f"kernel time sum : {total / 1e6:10.2f} ms")
    print(f"gpu busy (union): {prof.busy_ns / 1e6:10.2f} ms")
    print(f"wall span       : {prof.wall_ns / 1e6:10.2f} ms")
    print(
        f"idle in span    : {idle / 1e6:10.2f} ms  "
        f"({100.0 * idle / prof.wall_ns:.1f}% of span -- "
        "launch or host bound if large)"
    )
    overlap = total - prof.busy_ns
    if overlap > 0.01 * total:
        print(
            f"concurrent exec : {overlap / 1e6:10.2f} ms of kernel time overlapped"
        )

    if stages:
        print("\n-- pipeline stages --")
        print(f"{'stage':<28} {'calls':>7} {'total ms':>10} {'%':>7}")
        for stage, (calls, ns) in sorted(
            rollup(prof, stages).items(), key=lambda kv: (-kv[1][1], kv[0])
        ):
            print(
                f"{stage:<28} {calls:>7} {ns / 1e6:>10.2f} "
                f"{100.0 * ns / total:>6.1f}%"
            )

    print(f"\n-- kernels (top {args.top}) --")
    print(
        f"{'kernel':<52} {'calls':>6} {'total ms':>10} "
        f"{'mean us':>9} {'%':>7}  shape"
    )
    for name, stat in sorted(
        prof.kernels.items(), key=lambda kv: (-kv[1].ns, kv[0])
    )[: args.top]:
        extra = stat.shape
        if len(stat.grids) > 1:
            extra += f"  (+{len(stat.grids) - 1} other shapes)"
        print(
            f"{name[:52]:<52} {stat.calls:>6} {stat.ns / 1e6:>10.2f} "
            f"{stat.ns / stat.calls / 1e3:>9.2f} "
            f"{100.0 * stat.ns / total:>6.1f}%  {extra}"
        )

    if args.gaps and prof.gaps:
        print(f"\n-- largest idle gaps (top {args.gaps}) --")
        print(f"{'gap us':>10}  after -> before")
        for ns, before, after in prof.gaps[: args.gaps]:
            print(f"{ns / 1e3:>10.1f}  {before[:34]} -> {after[:34]}")
    return 0


def cmd_diff(args: argparse.Namespace) -> int:
    before_prof = load(args.before)
    after_prof = load(args.after)
    stages = _stage_list(args.stages)
    if before_prof.invalid_dispatches or after_prof.invalid_dispatches:
        print(
            "invalid records ignored: "
            f"before={before_prof.invalid_dispatches} "
            f"after={after_prof.invalid_dispatches}"
        )
    print(
        f"kernel time  {before_prof.total_ns / 1e6:.2f} ms -> "
        f"{after_prof.total_ns / 1e6:.2f} ms "
        f"({100.0 * (after_prof.total_ns - before_prof.total_ns) / before_prof.total_ns:+.1f}%)"
    )
    print(
        f"gpu busy     {before_prof.busy_ns / 1e6:.2f} ms -> "
        f"{after_prof.busy_ns / 1e6:.2f} ms   "
        f"wall {before_prof.wall_ns / 1e6:.2f} -> {after_prof.wall_ns / 1e6:.2f} ms"
    )

    if stages:
        before_rollup = rollup(before_prof, stages)
        after_rollup = rollup(after_prof, stages)
        print("\n-- stage delta (ms, sorted by absolute change) --")
        print(f"{'stage':<28} {'before':>10} {'after':>10} {'delta':>10} {'%':>8}")
        keys = set(before_rollup) | set(after_rollup)
        deltas = []
        for key in keys:
            before = before_rollup.get(key, (0, 0.0))[1] / 1e6
            after = after_rollup.get(key, (0, 0.0))[1] / 1e6
            deltas.append((abs(after - before), key, before, after))
        for _, key, before, after in sorted(
            deltas, key=lambda row: (-row[0], row[1])
        ):
            percent = (
                (100.0 * (after - before) / before) if before else float("inf")
            )
            print(
                f"{key:<28} {before:>10.2f} {after:>10.2f} "
                f"{after - before:>+10.2f} {percent:>+7.1f}%"
            )

    print(f"\n-- kernel delta (top {args.top} by absolute change) --")
    print(f"{'kernel':<52} {'before':>10} {'after':>10} {'delta':>10}")
    keys = set(before_prof.kernels) | set(after_prof.kernels)
    rows = []
    for key in keys:
        before = before_prof.kernels[key].ns / 1e6 if key in before_prof.kernels else 0.0
        after = after_prof.kernels[key].ns / 1e6 if key in after_prof.kernels else 0.0
        rows.append((abs(after - before), key, before, after))
    for _, key, before, after in sorted(
        rows, key=lambda row: (-row[0], row[1])
    )[: args.top]:
        print(f"{key[:52]:<52} {before:>10.2f} {after:>10.2f} {after - before:>+10.2f}")
    return 0


def cmd_run(args: argparse.Namespace) -> int:
    if not args.command:
        raise SystemExit("run: expected a command after --")
    if shutil.which("rocprofv3") is None:
        raise SystemExit("rocprofv3 not on PATH; install rocprofv3 to use `run`")
    out_dir = args.out or tempfile.mkdtemp(prefix="strixprof-")
    os.makedirs(out_dir, exist_ok=True)
    tag = args.tag
    proc = subprocess.run(
        ["rocprofv3", "--kernel-trace", "-d", out_dir, "-o", tag, "--", *args.command],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        check=False,
    )
    if proc.returncode:
        sys.stdout.write(proc.stdout)
        raise SystemExit(proc.returncode)
    db = os.path.join(out_dir, f"{tag}_results.db")
    if not os.path.exists(db):
        sys.stdout.write(proc.stdout)
        raise SystemExit(f"rocprofv3 produced no database at {db}")
    stream = sys.stderr if args.json else sys.stdout
    if args.show_output:
        stream.write(proc.stdout)
    print(f"database: {db}\n", file=stream)
    args.db = db
    return cmd_show(args)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    sub = parser.add_subparsers(dest="cmd", required=True)

    def common(command_parser: argparse.ArgumentParser) -> None:
        command_parser.add_argument(
            "--stages",
            default="generic",
            help="stage map name, or '' to disable",
        )
        command_parser.add_argument("--top", type=int, default=25)

    def show_options(command_parser: argparse.ArgumentParser) -> None:
        command_parser.add_argument("--gaps", type=int, default=8)
        command_parser.add_argument("--json", action="store_true")
        command_parser.add_argument(
            "--passes",
            type=float,
            default=None,
            metavar="GAP_MS",
            help="split the timeline at idle gaps longer than GAP_MS and list passes",
        )
        command_parser.add_argument(
            "--pass",
            dest="pass_index",
            type=int,
            default=None,
            metavar="N",
            help="restrict the tables to pass N of the --passes split",
        )

    show_parser = sub.add_parser("show", help="analyze an existing rocprofv3 database")
    show_parser.add_argument("db")
    show_options(show_parser)
    common(show_parser)
    show_parser.set_defaults(func=cmd_show)

    run_parser = sub.add_parser("run", help="profile a command and analyze the result")
    run_parser.add_argument("-o", "--out", default=None, help="output directory")
    run_parser.add_argument("--tag", default="prof")
    show_options(run_parser)
    run_parser.add_argument("--show-output", action="store_true")
    common(run_parser)
    run_parser.add_argument("command", nargs=argparse.REMAINDER)
    run_parser.set_defaults(func=cmd_run)

    diff_parser = sub.add_parser("diff", help="compare two profiles")
    diff_parser.add_argument("before")
    diff_parser.add_argument("after")
    common(diff_parser)
    diff_parser.set_defaults(func=cmd_diff)

    args = parser.parse_args(argv)
    if getattr(args, "command", None) and args.command and args.command[0] == "--":
        args.command = args.command[1:]
    return args.func(args)


if __name__ == "__main__":
    raise SystemExit(main())
