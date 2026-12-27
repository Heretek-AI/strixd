---
name: benchmark-and-profile
description: Measure, retain, and explain strixd performance with artifact-backed benchmark tables and trace/ISA analysis. Use when refreshing benchmark numbers, adding performance claims to docs, or investigating a runtime/engine regression.
license: MIT
compatibility: opencode claude codex copilot
metadata:
  audience: maintainers-and-agents
  workflow: performance-evidence
  opencode/slash: "true"
---

# Benchmark and Profile

Use this skill whenever a change claims a performance result, refreshes a
benchmark table, or needs a trace explanation. Read
[docs/BENCHMARKS.md](../../../docs/BENCHMARKS.md),
[docs/PROFILING.md](../../../docs/PROFILING.md), and
[docs/TESTING.md](../../../docs/TESTING.md) first.

## Rules

1. **Correctness before speed.** Run the relevant correctness test or
   explicit quality probe first; a failed/miscompiled run is not a result.
2. **Never invent or hand-edit numbers.** Tables in `docs/BENCHMARKS.md`
   are rendered from `docs/benchmarks/artifacts/<table>.json`:
   - missing cell/artifact = keep `TODO`, never copy an old number;
   - unsupported comparison = `N/A` via `"unavailable"` in the artifact;
   - record `measuredOn`, source identity, server command (basenames only),
     host/engine context, and timed scope in the artifact.
3. **Keep raw logs/traces out of Git.** Commit compact artifacts only.
4. **Compare like with like.** Same machine, session, model/Recipe/Tune,
   context depth, sampling, cache state, and load; state any difference.

## Workflow

1. Run `scripts/bench-suite.py` when checking stored S-37 records or
   planning stale cells; it does not render docs.
2. For doc tables, write the artifact under `docs/benchmarks/artifacts/`
   and run:
   ```bash
   python3 scripts/bench-report.py render
   python3 scripts/bench-report.py render --check
   ```
3. For trace analysis on a host with `rocprofv3`:
   ```bash
   python3 scripts/prof.py show trace_results.db --passes 1.0 --gaps 12
   python3 scripts/prof.py diff before.db after.db --stages generic
   python3 scripts/isa_mix.py kernel.s <kernel-substring>
   ```
   Use `--pass N` so warm-up passes do not contaminate timed totals.
4. Report exact commands and trimmed output in the PR evidence section;
   explicitly label anything not run (for example no live route) as not
   verified.

## Gotchas

- Synthetic test fixtures under `scripts/tests/` are parser tests, not
  hardware evidence.
- If the artifact schema or renderer rejects a key, fix the artifact or
  schema deliberately; do not bypass `--check` by editing Markdown.
- Profiles/stage maps need upkeep per engine; an unknown `--stages` map
  fails closed.
