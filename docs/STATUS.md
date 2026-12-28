# Living Status

Snapshot reviewed 2026-12-27 (MB-10). This page is a maintainer index of
implemented surfaces, enforced guards, and revisit triggers — not a
substitute for executed test output. Update it in the same PR whenever a
crate, CI gate, or guard baseline changes.

## Implemented surface

| Area | Location | Status |
| --- | --- | --- |
| Domain/config/recipes/runners schemas | `crates/strixd-core` | Implemented; schema JSON generators under `src/bin/` |
| SQLite WAL persistence and migrations | `crates/strixd-store` | Implemented; schema floor checked by `scripts/release-check.sh` |
| AMD sysfs telemetry, doctor, setup | `crates/strixd-sysfs` | Implemented; injectable sysfs fixtures in crate tests |
| Tier Store, downloads, adapters, scheduler | `crates/strixd-runtime` | Implemented; supervisor owns engine process spawns |
| OpenAI/Anthropic `/v1/*` gateway and API | `crates/strixd-gateway` | Implemented; 7-modality endpoints (`chat`, `responses`, `messages`, `embeddings`, `rerank`, `audio/speech`, `audio/transcriptions`, `audio/translations`, `images/generations`, `images/edits`, `systemone`, `classify`), loopback-only default, bearer auth on non-loopback binds, `strixd.decision.v1` contract |
| CLI (`serve`, `doctor`, `setup`, `models`, `runners`, `slots`, `routes`, `bench`) | `crates/strixd-cli` | Implemented |
| Embedded React/TypeScript WebUI | `web/` | Implemented; lean 7-modality Endpoint Playground and management views (out-of-scope Chat / Prompt Library CMS pruned, #255); Bun/Biome/build/fallow/Playwright gates in CI |
| Packaging and release | `packaging/`, `.github/workflows/release.yml`, `scripts/release-*.py` | Implemented; tag policy/gate report/signed release flow |

## Enforced local and CI guards

| Guard | Command | Owner |
| --- | --- | --- |
| Cross-repo drift (glossary, Engine/Task sets, ADR refs, schema pins, portable sibling script) | `python3 scripts/check-drift.py --all --ci` | `scripts/check-drift.py` |
| Python guard/unit tests | `python3 -m unittest discover -s scripts/tests` | `scripts/tests/` |
| Documentation links, anchors, JSON examples, required docs/skills | `python3 scripts/check-docs.py` | MB-10 |
| Notice/dependency policy presence and MBufo attribution | `python3 scripts/check-notices.py` | MB-10 |
| Conventional Commit PR title (advisory classification; tags stay in `release-policy.py`) | `python3 scripts/check-pr-title.py --title-env PR_TITLE` | MB-10 |
| Ratchet caps with expiring exemptions | `python3 scripts/ratchet-audit.py --check` | MB-10 |
| Benchmark table drift gate | `python3 scripts/bench-report.py render --check` | MB-10 |
| Release policy / gate report / package contents | `python3 scripts/release-policy.py --check <tag>`, `scripts/check-gate-report.py`, `bash scripts/release-check.sh` | S-15/S-17 |
| Seven-modality surface gate (routes, `RecipeTask`, connect fields, authz) | `python3 scripts/check-modality-surface.py` | #273 |
| Live hardware verification + release publish gate (tag/commit-bound report artifact) | `.github/workflows/live-verify.yml`, `release.yml` `gate_report_run_id`, `python3 scripts/check-gate-report.py --require ...`, `scripts/modality-probes.py` | #273 |
| Rust formatting, clippy, tests, cargo-deny | `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, `cargo deny check` | `.github/workflows/ci.yml` |
| Web lint/test/build/fallow/Playwright | `cd web && bun install --frozen-lockfile --ignore-scripts && bun run lint && bun test && bun run build && bun run dead-code`; `bun run e2e:install` | `.github/workflows/ci.yml` |

Dependency licenses/advisories/bans/sources are owned by `cargo deny
check` and `deny.toml`; `scripts/check-notices.py` only checks that the
policy sections and adapted-code notices remain present.

## Accepted decisions with revisit triggers

- **Loopback default and fail-closed auth**: keep; revisit only with an
  explicit authentication design change (ADR-0002/0006 boundary).
- **Oversized modules frozen by ratchet**: 10 files exempt until
  2027-06-30; split when touched, or earlier if a rule's cap is reduced.
- **Impact-manifest planner (#91 delta)**: planner, manifest, and tests
  live in `scripts/test-impact.py` + `scripts/tests/impact.json`; no CI
  workflow job is added until issue #91's trigger fires (PR median > 8
  minutes or > 2 000 tests). Keep advisory and head-pinned when wired.
- **Live verification**: `scripts/hw-smoke.py`,
  `scripts/verify-conformance.py`, `scripts/verify-openai-wire.py`,
  `scripts/modality-probes.py`, and `scripts/check-gate-report.py` are the
  evidence path; `.github/workflows/live-verify.yml` produces the
  `live-verify-gate-report` artifact required by `release.yml` publish
  (`gate_report_run_id`). `scripts/tool-ladder.py` and
  `scripts/golden-parity.py` are portable scaffolds that need a real
  loaded route for live results. Never claim live evidence from unit
  tests or stub servers.

## Follow-ups tracked elsewhere

- [TESTING.md](TESTING.md) documents the change-to-check matrix and
  golden fixture/parity policy.
- [DECISION_CONTRACT.md](DECISION_CONTRACT.md) documents the
  `strixd.decision.v1` request/response contract for `/v1/systemone` and
  `/v1/classify`.
- [BENCHMARKS.md](BENCHMARKS.md) and [PROFILING.md](PROFILING.md)
  document retained measurement workflow.
- Remaining MB-10 items after this slice (live gate/benchmark suites,
  golden corpus execution, and workflow wiring for #91) stay with their
  tracking issues instead of adding a parallel backlog.
