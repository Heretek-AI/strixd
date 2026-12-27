# Benchmark Artifacts

Retained benchmark numbers live in per-table JSON artifacts under
`docs/benchmarks/artifacts/`; generated Markdown tables live in
[BENCHMARKS.md](../BENCHMARKS.md). Hand-edited numbers in the document are
drift: CI runs `python3 scripts/bench-report.py render --check`.

## Manifest

[bench.json](bench.json) declares each table's row labels, columns, and
formatting. Supported column formats are `number` (with optional `digits`),
`text`, and derived `gain` (requires `source` and `against` column keys and
`better: higher|lower`). Supported table keys are `description`,
`row_header`, `row_labels`, and `columns`; unknown keys fail validation.

## Artifact shape

Each artifact is `docs/benchmarks/artifacts/<table-id>.json`:

```json
{
  "artifactType": "strixd-bench-table",
  "schemaVersion": 1,
  "table": "single-stream",
  "measuredOn": "2026-12-27",
  "source": {"engine": "llama-cpp", "revision": "<commit>"},
  "server": {"command": ["strixd", "serve"]},
  "notes": [],
  "rows": {
    "2048": {"prefill_tok_s": 1200.5, "decode_tok_s": 42.1}
  }
}
```

Rules:

- Record `measuredOn`, source identity, and the server command (basenames
  only; never private paths) in every artifact.
- A missing artifact or missing cell renders `TODO`, never a stale number.
- Mark an unsupported/unmeasurable cell `N/A` with
  `"unavailable": ["column_key"]` or `"unavailable": true` on the row.
- Optional standard deviation uses `<column>_sd` next to a numeric column.
- Keep raw logs and traces out of Git; artifacts are small summaries.
- Update artifacts and run `python3 scripts/bench-report.py render` in the
  same change window; never hand-edit generated table cells.

## Commands

```bash
python3 scripts/bench-report.py tables
python3 scripts/bench-report.py render
python3 scripts/bench-report.py render --check
```

The renderer and schema are adapted from MBufo's model_bench pipeline;
see [THIRD_PARTY_NOTICES.md](../../THIRD_PARTY_NOTICES.md) for attribution.
