# Benchmarks and Reporting Rules

This document owns maintained benchmark tables rendered from retained
JSON artifacts. See [docs/benchmarks/README.md](benchmarks/README.md) for
the artifact schema and [PROFILING.md](PROFILING.md) for trace analysis.

## Reporting rules

- **Artifacts first, prose second.** Every number in a generated table
  comes from `docs/benchmarks/artifacts/<table>.json`; run
  `python3 scripts/bench-report.py render` to update the document and
  `python3 scripts/bench-report.py render --check` in CI to prevent drift.
- **Missing is `TODO`, unsupported is `N/A`.** Never leave a stale number
  in place of a current measurement, and never invent a number to fill a
  cell.
- **Separate execution path, mode, cache state, and host.** Record the
  engine/Recipe/Tune identity, host snapshot, and exact timed scope in the
  artifact provenance; compare baseline and candidate on the same machine
  and session.
- **Correctness accompanies speed.** A benchmark result without a
  correctness probe (or an explicit reference to one) is not publishable
  evidence; failed or miscompiled runs are failures, not samples.
- **Keep raw logs and traces outside Git.** Retain compact summaries in
  `docs/benchmarks/artifacts/`; raw captures stay in ignored scratch
  directories.

## Retained tables

No measured artifact is committed yet; cells remain `TODO` until a
qualifying run writes `docs/benchmarks/artifacts/single-stream.json`.

<!-- bench:single-stream -->
| Context tokens | Prefill tok/s | Decode tok/s |
| --- | ---: | ---: |
| 2048 | TODO | TODO |
| 8192 | TODO | TODO |
| 32768 | TODO | TODO |
| 131072 | TODO | TODO |
<!-- /bench -->

## Measurement notes

- Use `scripts/bench-suite.py` for planning/regression checks over
  stored S-37 benchmark records from a running daemon.
- Use `scripts/bench-report.py` for artifact-backed documentation tables.
- Use `scripts/prof.py` and `scripts/isa_mix.py` to explain performance
  changes before retaining them.
- Do not claim live numbers from unit tests; live measurements require an
  actual loaded route and executed command output.

The table/marker/TODO/N/A reporting model is adapted from MBufo's
benchmark pipeline (MIT; see [THIRD_PARTY_NOTICES.md](../THIRD_PARTY_NOTICES.md)).
