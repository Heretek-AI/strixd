# Testing and Verification Policy

This repository uses executable checks tied to each change class. When
in doubt run the broader check; a skipped check is not a pass. Record exact
commands and trimmed output in the PR evidence section.

## Change-to-check matrix

| Change | Relevant checks |
| --- | --- |
| Documentation, skills, notices | `python3 scripts/check-docs.py`, `python3 scripts/check-notices.py`, `python3 -m unittest discover -s scripts/tests` |
| Scripts or CI policy | `python3 -m unittest discover -s scripts/tests`, relevant script `--help`/summary mode, `actionlint` on workflow edits |
| Core schemas/config | `cargo test -p strixd-core`, `python3 scripts/check-drift.py --all --ci` |
| Store migrations/queries | `cargo test -p strixd-store`, `scripts/release-check.sh` schema-floor check |
| Sysfs/doctor | `cargo test -p strixd-sysfs` |
| Runtime/supervisor/scheduler | `cargo test -p strixd-runtime`; check ratchet changes if adding spawn/env sites |
| Gateway routes/auth/streaming | `cargo test -p strixd-gateway`; live checks via `scripts/hw-smoke.py` / gate report when a route is loaded. Run `hw-smoke.py` only against a disposable slot: after a successful doctor check it unloads the selected slot even if the chat probe fails. |
| CLI | `cargo test -p strixd-cli`; `cargo run -p strixd-cli -- --help` |
| WebUI | `cd web && bun install --frozen-lockfile --ignore-scripts && bun run lint && bun test && bun run build && bun run dead-code` (fallow 3.53.0 and Playwright 1.66.1 are exact devDependencies pinned by `bun.lock`), plus `bun run test:e2e` for route/UI changes after `bun run e2e:install` (stop any server already listening on port 4173 first so Playwright builds the current checkout instead of reusing a stale server) |
| Packaging/release | `bash scripts/release-check.sh` (local rehearsal only; never publishes) |
| Performance claim | Correctness probe first, then `scripts/bench-report.py` artifact + `scripts/prof.py`/`scripts/isa_mix.py` analysis; no hand-edited table numbers |

## Guard scripts

```bash
python3 scripts/check-docs.py
python3 scripts/check-notices.py
python3 scripts/check-pr-title.py 'feat(gateway): describe change'
python3 scripts/ratchet-audit.py --check
python3 scripts/bench-report.py render --check
python3 scripts/check-drift.py --all --ci
python3 scripts/check-modality-surface.py
python3 -m unittest discover -s scripts/tests
```

`scripts/check-pr-title.py` validates the Conventional Commit title shape
(`<type>(scope)!: description`) and reports an advisory release effect;
release tags and pointers remain governed only by `scripts/release-policy.py`.
CI passes the PR title through an environment variable
(`--title-env PR_TITLE`) so untrusted text is not interpolated into shell
commands.

`scripts/check-drift.py` is self-contained and carries the pinned
GLOSSARY/schema hashes plus the Engine and RecipeTask sets, so the same
script copy can run in `strixd-recipes` and `strixd-runners` CI. Every
selected check must verify at least one local pinned contract owner even
under `--ci` (missing owners or drifted local copies fail closed; sibling
checkouts are additionally cross-compared when present). strixd CI checks
out the two public sibling repos beside strixd for that cross-check; the
sibling CI copies run `python3 scripts/check-drift.py --glossary --engines
--tasks --recipe-schema --lineup-schema --ci` (recipes) and
`python3 scripts/check-drift.py --glossary --engines --ci` (runners).

## Golden fixtures and differential parity

Golden fixtures and reviewed-reason divergences follow
[GOLDEN-FIXTURES.md](GOLDEN-FIXTURES.md). The portable validator is
`scripts/golden-parity.py`; an example fixture lives at
`scripts/tests/fixtures/golden_parity_example.json`.

## Live verification scaffolds

- `scripts/hw-smoke.py` produces `strixd.hw-smoke.v1` evidence accepted by
  `scripts/check-gate-report.py`.
- `scripts/tool-ladder.py` runs a context-length tool-call ladder against a
  loaded OpenAI-compatible route; unit tests use a local fake only.
- `scripts/golden-parity.py` gates reviewed fixture divergences; it does
  not call a model.
- A missing model route or absent live environment is `SKIP`/not run, never
  a reported pass. Verification CLIs exit non-zero when a run has zero PASS
  results (all-SKIP or empty selection), and `scripts/check-gate-report.py`
  rejects unnamed wrapper rows and incomplete sibling reports.

## Impact-manifest planner (#91 delta)

`scripts/test-impact.py` + `scripts/tests/impact.json` map changed paths to
behavior tags and suites with `pr`/`full` tiers. It is advisory and
read-only; issue #91 is trigger-gated (PR median > 8 minutes or > 2 000
tests) and no CI workflow job is attached until that trigger fires. Run it
manually with `python3 scripts/test-impact.py --repo . --base origin/main
--head HEAD --tier pr`.

## Attribution

Several scripts and document structures in this policy were adapted from
MBufo (MIT); see [THIRD_PARTY_NOTICES.md](../THIRD_PARTY_NOTICES.md).
