# Live verification, conformance & serving-benchmark toolkit (MB-01)

This repo ships a stdlib-only Python toolkit under `scripts/strixd_verify/`
plus thin entry scripts. It is adapted from MBufo (`dardeaw/MBufo`, MIT,
pinned at commit `235c2736e5a3eb2a1a9e14245f09733e7db81d3b`); full attribution
and the license text live in `THIRD_PARTY_NOTICES.md`.

Unit tests use in-memory FakeClient objects or loopback stub servers and
require no GPU, model weights, or running services:

```bash
python3 -m unittest discover -s scripts/tests
```

Live runs require a running `strixd` gateway and an operator-provided token
environment variable (the env var *name* is passed, never the secret value).

## Entry points

| Script | Purpose | Report schema |
| --- | --- | --- |
| `scripts/verify-live.py` | Live gate suites: `discovery`, `text`, `tools`, `cache`, `vision`, `draft`, `admin` | `strixd.live-gate.v1` |
| `scripts/verify-openai-wire.py` | Agent wire contract: SSE frame invariants, tool-call delta assembly, multi-turn cache reuse, concurrent latency | `strixd.openai-wire.v1` |
| `scripts/verify-conformance.py` | Generic HTTP conformance: discovery, chat, stream, tools, tool-choice, cache, responses, messages, embeddings, rerank + `--baseline` diff | `strixd.conformance.v1` |
| `scripts/modality-probes.py` | Live route + `/api/v1/connect` surface probe for all seven modalities (route registration, not model quality) | `strixd.release-gate-report.v1` |
| `scripts/serving-bench.py` | Multi-stream serving benchmark: concurrency sweeps, client/server TTFT/ITL, exactness hashes, speculative acceptance, privacy-safe JSON, atomic writes | `strixd.serving-benchmark.v1` |
| `scripts/bench-probes.py` | `fairness`, `pp-ladder`, and `decode` probes | per-probe JSON / JSONL |
| `scripts/golden-loop.py` | Sequential loop over targets on isolated loopback servers, forbidden-port guard, owned process-group cleanup, skip semantics, dry-run | `strixd.live-gate.v1` per target |

The live-gate, wire, and conformance reports use the S-15 wrapper rows/summary/
`evaluated_at` shape and are accepted by `scripts/check-gate-report.py` with
`--require`:

```bash
export STRIXD_UI_TOKEN=...   # operator env; never commit token material
python3 scripts/verify-live.py --url http://127.0.0.1:8080 \
  --token-env STRIXD_UI_TOKEN --model <route> \
  --suites discovery,text,tools --out /tmp/live-gate.json
python3 scripts/check-gate-report.py /tmp/live-gate.json --require discovery --require text
```

Rows are named by suite (`discovery`, `text`, ...); a multi-model run emits
`<model>:<suite>` row names and a nested `reports` array.

**Pass semantics (#274):** all four verification CLIs (`verify-live.py`,
`verify-conformance.py`, `verify-openai-wire.py`, `golden-loop.py`) report
PASS/exit 0 only when at least one check actually PASSes and none FAILs.
A zero-PASS or all-`SKIP` run is FAIL/exit 1; `SKIP`/`DRY` never counts as a
pass. `scripts/check-gate-report.py` requires wrapper-shaped reports to name
required checks via a non-empty embedded `required` list or `--require`
(rejecting unnamed self-asserted rows), requires `strixd.verified-gate.v1`
reports to carry `sha256`, `version`, and non-null evidence fields, and
requires every named check to have a passing row (a skipped required row
fails).

## CI and release modality/live gates (#273)

### Static modality surface gate

`python3 scripts/check-modality-surface.py` is a blocking CI gate
(`ci.yml` `release-policy` job), a local rehearsal gate
(`scripts/release-check.sh`), and runs in both `release.yml` build (on the
checked-out tag) and `live-verify.yml`. It fails closed and lists every
missing surface among:

- required `POST` gateway routes in `crates/strixd-gateway/src/lib.rs`:
  `/v1/chat/completions`, `/v1/responses`, `/v1/embeddings`,
  `/v1/rerank`, `/v1/audio/speech`, `/v1/audio/transcriptions`,
  `/v1/audio/translations`, `/v1/images/generations`,
  `/v1/images/edits`, `/v1/systemone`, `/v1/classify`
  (`/v2/rerank` is an allowed bonus, never required);
- the seven canonical `RecipeTask::as_str` task strings in
  `crates/strixd-core/src/lib.rs` (`llm`, `embedding`, `rerank`, `tts`,
  `asr`, `image`/`image_generation`, `decision`/`decide`);
- the seven new `/api/v1/connect` endpoint fields in
  `crates/strixd-gateway/src/connect.rs` (`audio_speech`,
  `audio_transcriptions`, `audio_translations`, `images_generations`,
  `images_edits`, `systemone`, `classify`) mapped to their canonical
  paths;
- matching authz route-classification literals in
  `crates/strixd-gateway/src/authz.rs`.

Comments, doc examples, and `#[cfg(test)]` code never satisfy the gate.
On the pre-#252 tree the script intentionally fails (the before-evidence
for #273); it passes once #252 lands the seven-modality surface (or the
central task-alias table in the script is aligned to #252's final
spelling).

### Live hardware verification workflow and release publish gate

`.github/workflows/live-verify.yml` (`workflow_dispatch`, serialized
`live-verify` concurrency, self-hosted `[self-hosted, stx-halo, rocm,
gfx1151]` labels) builds the requested tag, runs the static modality gate,
then starts an isolated `strixd serve` on an ephemeral loopback port in
18100-18999 with `HOME`/`XDG_*` under `$RUNNER_TEMP/live-verify`, inside
`flock -w 3600 /tmp/strixd-gpu.lock -c 'free -h; ...'`, with a teardown
trap that kills and reaps the server. It invokes `scripts/hw-smoke.py`,
`scripts/verify-conformance.py`, `scripts/verify-openai-wire.py`, and
`scripts/modality-probes.py`, aggregates the rows into a tag/commit-bound
`strixd.release-gate-report.v1` `gate-report.json`, validates it with
`scripts/check-gate-report.py --require ...`, and uploads the
`live-verify-gate-report` artifact.

Operator flow for a release:

1. Dispatch `Live verification` from `main` with the release `tag`
   (optionally `model`, plus runner-local `config_file` / disposable
   `seed_db` paths when the isolated server needs a seeded route).
2. Wait for the run to succeed and note its run id.
3. Dispatch `Release` from `main` with `tag`,
   `gate_report_run_id=<run id>`, `dry_run=false`.

`release.yml` publish checks the run id is a successful
`.github/workflows/live-verify.yml` `workflow_dispatch` run, downloads the
`live-verify-gate-report` artifact, verifies its `tag` and `commit` match
the release tag checkout, and runs `scripts/check-gate-report.py` with
`--require` rows for hardware smoke (`install`, `doctor`, `load-chat`,
`unload`), conformance (`discovery`, `chat`, `stream`, `embeddings`,
`rerank`), wire (`chat_plain`, `chat_stream`), and all seven `modality-*`
rows plus `connect-modalities`. Missing, failed, stale, or skipped
required rows fail closed before any asset download or GitHub Release
creation. Tag pushes still build but never publish (`publish` requires
`workflow_dispatch`); `dry_run=true` still works without a gate report
because publish is skipped.

Honest status: this change wires and unit-tests the gates only with
synthetic fixtures, stub HTTP servers, and textual workflow assertions. No
live Strix Halo run of `live-verify.yml` was executed for this change and
no release gate report artifact is claimed here.

## Live gate notes (strixd adaptation)

- Health is checked on the public `GET /healthz` endpoint (`status: ok`,
  `service: strixd`); model discovery uses `GET /v1/models`.
- Vision support is read from `/v1/models` metadata only when present. When
  metadata is absent the gate probes an image request: a clean 4xx is recorded
  as text-only, a 200 is verified against the red/blue split image.
- Speculative counters come from usage (`draft_tokens` /
  `draft_tokens_accepted`); when the mode is unknown and no counters are
  reported the draft suite SKIPs rather than failing the draft check, but a
  run whose only result is that SKIP (zero PASS) is a FAIL/exit 1.
- The `admin` suite uses `GET /api/v1/slots` and optional
  `GET /api/v1/memory` (bearer token with management scope, e.g. the UI token).
  Missing `/api/v1/memory` (404) is tolerated; stalled slots and
  `--max-live-used-mib` violations fail.
- The optional `--server-log` file is checked for Rust `panicked at` markers;
  MBufo-specific log regexes (`reservation_mismatch`/`kv-contract`) were not
  copied.
- Fixes vs MBufo: MBufo's vision fallback called a `get_json` method its own
  client did not define; `LiveClient.get_json` now exists and the vision path
  probes instead of crashing. Missing `strixd diagnose --fingerprint --json`
  was dropped in `serving-bench.py` (see below).

## Serving benchmark & S-37 identity

`scripts/serving-bench.py` defaults to `--endpoint-profile openai` (plain
OpenAI usage; parses llama-server-style `timings` when present). The
`mbufo` profile is retained for MBufo-lineage `usage.mbufo` metrics. Reports
omit endpoint hosts, prompts, generated text, local paths, raw token IDs, and
timestamps; completion text is kept only as SHA-256. Reports are written
atomically.

Fingerprint input is file-based (`--fingerprint FILE` with
`{fingerprintId: <64 hex>, canonical: {...}}`). Without a file (or with an
invalid file) the report records the all-zero fingerprint with the reason in
`canonical.unavailable`; nothing shells out to a non-existent `diagnose`
subcommand.

`--benchmark-out FILE` (and `--post-benchmark`) maps each concurrency level to
S-37 `POST /api/v1/benchmarks` bodies with workload identity keys compatible
with `scripts/bench-suite.py` (`kind`, `prompt_tokens`, `depth`, `sampler`,
`concurrency`, `reps`), exact-token measurements (`heuristic: false`), and the
full report embedded as `report_json`.

## Fairness / PP ladder / decode probes

`bench-probes.py fairness` runs the isolated short request, resident stream,
long prefill, and short-under-prefill threads and reports the degradation ratio
and resident ITL median/max. `pp-ladder` uses unique nonce prompts (defeating
prefix cache) with client wall fallback labeled via `metrics_source`.
`decode` runs the five fixed prose/fib/json/code/repeat scenarios, replacing
generated previews with completion hashes.

Thresholds are **report-only by default** and opt-in via
`--max-short-degradation-ratio` / `--max-resident-itl-ms`; LXC 156 calibration
of numeric thresholds remains pending and must be measured on the target host
profile before enforcement.

## Golden loop

Targets come from a manifest (`{"targets": [...]}` with `id`, `model`,
`suites`, optional `url`, `serve_cmd` argv list with `{port}`, `reason`) or
from `/v1/models` on an isolated loopback URL. Ports `8080`, `8741`, and
`8742` are forbidden production/legacy ports; only loopback hosts are
accepted. `serve_cmd` processes are started in their own process group and
only those owned groups are terminated. Missing targets are recorded as SKIP
reports with a reason (never PASS), and a run with no PASS target (all SKIP)
is FAIL/exit 1; mixed runs pass only with at least one PASS and no failure.
`--dry-run` prints targets without spawning or writing output and is a plan,
not verification evidence.

## Live LXC 156 evidence (2026-12-27, strixd 0.2.1 on `127.0.0.1:8080`)

- `verify-live.py --suites discovery,text` against
  `nemochonk-nano-liberated-q1`: 8/9 checks passed; `stop_sequence` failed
  because the libosmos upstream rejects `stop` strings with HTTP 400 ("stop:
  stop strings are not built").
- Additional live suites: discovery/tools(stream)/tool round-trip/vision
  probe/admin slots passed; `tools_noop` and `tool_choice=none` hit the same
  libosmos "auto only" limitation; `cache` extended-prefix reuse reported 0
  cached tokens on the simple single-message probe (the tool-loop cache probe
  passed with cached 3623/7230). The running build exposes no
  `/api/v1/memory` route (404), handled as degraded evidence; management
  `/api/v1/slots` required the UI token scope (API key returned
  `insufficient_scope`).
- `verify-openai-wire.py` selected checks: 6/7 passed (same `stop` limitation).
- `verify-conformance.py` selected suites: 7/8 passed; `tool-choice` hit the
  same upstream `tool_choice: auto only` limitation. At the audit baseline
  `/v1/responses` returned upstream 404 on libosmos and mapped to SKIP;
  #284 adds a Responses→Chat Completions translator for non-native engines
  and makes conformance report required-endpoint 404s as FAIL (a fresh live
  run post-fix is not claimed in this historical note).
- `serving-bench.py` one-round runs against `nemochonk-nano-liberated-q1`
  produced a `strixd.serving-benchmark.v1` report and an S-37 record body
  (`decode_tok_s=93.79`, `prefill_tok_s=710.70`, client TTFT 346.38ms after
  counting `reasoning_content` deltas as useful events, timings source).
  `bench-probes.py pp-ladder --sizes 32,64` smoke-completed against the live
  route (unique prompts; engine reported actual `prompt_tokens=92` and
  `prefill_tps` ~399-406 for both targets, recorded as server-reported).
- Fairness/PP-ladder/decode thresholds were not calibrated against production
  models; only unit/stub coverage and dry-run/PP-ladder smoke were run. That
  calibration remains an explicit follow-up.
