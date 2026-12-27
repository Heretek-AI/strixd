# Golden Fixtures and Differential Parity Policy

Adapted from the golden-artifact and reviewed-reason policy in MBufo
`docs/TESTING.md` and `tools/llama_parity/golden.py` (MIT; see
[THIRD_PARTY_NOTICES.md](../THIRD_PARTY_NOTICES.md)).

## Principles

1. **Goldens are explicit and versioned.** A fixture records its schema,
   generator identity (name and pinned revision), inputs, and expected
   verdicts/outputs. Never silently replace a golden to make a change
   pass; update the fixture in the same reviewed change with provenance.
2. **Every disagreement needs a reviewed reason.** When comparing two
   engines, configs, or versions, any case where reference and candidate
   verdicts differ must carry an entry in `reviewed_reasons` with an
   `owner` and a specific `rationale`. Optional `expires` dates fail once
   past `--today`.
3. **No stale allowances.** A reviewed reason that names an unknown case,
   or a case where reference and candidate now agree, fails validation.
   Delete obsolete reasons rather than letting them hide future drift.
4. **Keep fixtures small.** Small JSON fixtures live in Git; large token,
   logit, or trace dumps stay outside Git and are referenced by hash.

## Fixture shape (`strixd.golden-parity.v1`)

```json
{
  "schema": "strixd.golden-parity.v1",
  "generator": {"name": "tool-call-fixture", "revision": "<pinned commit>"},
  "cases": [
    {"id": "weather/valid-json", "input": {}, "reference": "valid", "candidate": "valid"},
    {"id": "weather/missing-unit", "input": {}, "reference": "valid", "candidate": "invalid"}
  ],
  "reviewed_reasons": {
    "weather/missing-unit": {
      "owner": "strixd-maintainers",
      "rationale": "Explain the intentional difference and revisit trigger.",
      "expires": "2027-06-30"
    }
  }
}
```

Verdict values are arbitrary JSON values compared by canonical JSON
equality. Validate a fixture with:

```bash
python3 scripts/golden-parity.py validate scripts/tests/fixtures/golden_parity_example.json
python3 scripts/golden-parity.py validate path/to/fixture.json --format json
```

## Matched-token numerical comparisons

For numerical parity (for example engine/speculative-path changes), feed
reference and candidate the same predetermined token history and compare
next-token distributions position by position before appending the next
token. Free-running text diverges after one different choice and cannot
isolate numerical error. Useful metrics: non-finite counts, normalized
logit error, KL divergence, teacher-token NLL/perplexity, top-1 agreement,
and top-k overlap. Do not average away mismatches or classify a device
failure as a pass.

## Corpus parity scaffold

A corpus-parity runner compares two endpoints/configs on a fixed
deterministic prompt suite with greedy sampling, checking exact content or
tool-call equality and reporting usage/acceptance counters when present.
It is a scaffold for engine/slot/speculative changes and requires a live
loaded route; it is not claimed by unit tests. Keep prompts versioned and
avoid model-specific corpus claims in shared tests.

The portable unit-tested pieces in this slice are fixture validation,
reviewed-reason gating, and `scripts/tool-ladder.py` argument/HTTP
behavior against a local fake.
