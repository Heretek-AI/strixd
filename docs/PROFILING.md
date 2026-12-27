# Profiling and ISA Mix

These stdlib tools are adapted from MBufo's `tools/prof/` utilities
(MIT; see [THIRD_PARTY_NOTICES.md](../THIRD_PARTY_NOTICES.md)) and work on
existing captures without a build or GPU requirement for analysis.

## Trace profile: stage rollup and idle gaps

Capture with `rocprofv3` on a host that has it:

```bash
python3 scripts/prof.py run -o /tmp/strixd-prof -- \
  <profiled command and arguments>
```

Analyze an existing rocprofv3 SQLite database:

```bash
python3 scripts/prof.py show trace_results.db --stages generic --gaps 12
python3 scripts/prof.py show trace_results.db --passes 1.0 --json
python3 scripts/prof.py show trace_results.db --passes 1.0 --pass 1
python3 scripts/prof.py diff before.db after.db --stages generic
```

- `--passes GAP_MS` splits the timeline at GPU idle gaps longer than the
  threshold; use `--pass N` so warm-up passes do not get averaged into
  timed results.
- `--stages` selects a stage map; `generic` is the default, and the
  model-specific maps retained from MBufo are available by name. An
  unknown stage map fails closed.
- `--json` emits `strixd.trace-profile.v1` with totals, kernels, stages,
  gaps, and passes for scripts or review notes.

## ISA instruction mix

```bash
python3 scripts/isa_mix.py kernel.s _kernel_alpha
python3 scripts/isa_mix.py kernel.s --all
python3 scripts/isa_mix.py kernel.s _kernel_alpha --json
```

The classifier groups AMDGPU instructions into matrix (`v_wmma`), global
load/store, LDS, VALU, SALU, waitcnt, barrier, and branch categories and
lists top opcodes. Use it alongside timing to explain why a kernel is off
its roofline; it is not a correctness oracle.

## Evidence rules

- Record the exact capture command and artifact provenance before
  retaining numbers in [BENCHMARKS.md](BENCHMARKS.md).
- Do not compare traces from different cache states, power profiles, or
  context depths without naming the difference.
- Trace fixtures in `scripts/tests/` are synthetic parser tests, not
  hardware measurements.
