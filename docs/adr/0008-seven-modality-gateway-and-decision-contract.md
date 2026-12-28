# Seven-modality gateway endpoints and the `strixd.decision.v1` contract

Status: Accepted (2026-12-28, remediation cycle #252)
Amends: ADR-0006
Supersedes: —

## Context

`strixd` is required to expose all seven inference modalities as
first-class standards-compatible endpoints: LLM, Embedding, Rerank, TTS,
ASR, Decision, and Image Generation. The gateway previously routed only
LLM, Embedding, and Rerank; `RecipeTask`/`ToolCapability` had only three
values, `/api/v1/connect` advertised six endpoint fields, the proxy body
parser accepted JSON only (blocking multipart ASR/image uploads), and no
Decision endpoint or contract existed despite Decision being one of the
seven required modalities. The upstream engines strixd integrates or
references (gufo, Lemonade, MBufo-style decision backends) serve
`/v1/systemone` and `/v1/classify` with model-specific JSON shapes, so a
documented gateway contract is needed before the routes can be tested or
used by clients.

## Decision

1. **Seven canonical modality tasks.** `RecipeTask` and `ToolCapability`
   carry the same canonical lowercase wire names: `llm`, `embedding`,
   `rerank`, `tts`, `asr`, `decision`, `image`. The generated recipe JSON
   Schema (`crates/strixd-core/schemas/recipe.schema.json`) and the
   `strixd-recipes` mirror/validator move in lockstep.
2. **Gateway routes and engine paths.** Add first-class `Inference`-class
   routes that proxy to the same upstream path:
   - `POST /v1/audio/speech` (TTS, JSON);
   - `POST /v1/audio/transcriptions` and `POST /v1/audio/translations`
     (ASR, multipart passthrough);
   - `POST /v1/images/generations` (JSON) and `POST /v1/images/edits`
     (multipart passthrough, JSON also accepted when the engine supports
     it);
   - `POST /v1/systemone` and `POST /v1/classify` (Decision).
3. **Multipart passthrough without reserialization.** A bounded gateway
   multipart parser extracts the `model` (and optional `stream`) form
   field while validating boundaries and the closing delimiter. The
   original request bytes, `Content-Type`, and `Accept` are forwarded
   untouched; binary payload bytes are never decoded/logged. The
   existing 32 MiB body ceiling applies and returns a structured JSON
   `413 request_too_large`.
4. **Decision contract (`strixd.decision.v1`).** Both Decision endpoints
   validate requests on every call (`model`, `input`, classify `labels`,
   optional `output_schema`/`response_format`, `stream=false` or null).
   Upstream `2xx` responses must be JSON objects. When no schema is
   declared, the default documented result shapes apply; when
   `output_schema` and/or `response_format.json_schema` is declared, the
   response must validate against each declared schema (bounded supported
   keyword subset), with label membership still checked for any
   recognized result field present. Violations return a structured `502
   invalid_decision_response`. Upstream `4xx`/`5xx` responses remain
   verbatim. The full contract lives in
   `docs/DECISION_CONTRACT.md` and
   `crates/strixd-core/schemas/decision.schema.json`.
5. **Operator surfaces.** All new endpoints are classified `Inference`
   in `authz::ROUTE_CLASSES`, included in `/api/v1/connect` endpoints
   fields and per-task snippets, recorded in the usage ledger with
   dedicated labels (migration `0011_usage_events_modalities.sql`), and
   listed in the seven-capability tool-defaults/MCP status surface.
   Operator tool defaults remain empty for capabilities that have no MCP
   organ tool yet.

## Consequences

- Clients can discover all seven modalities from `/api/v1/connect` and
  call standards-compatible routes; `strixd` remains pass-through for
  engine-specific request fields.
- The recipes repository must mirror the regenerated recipe schema and
  accept the four new task strings in `validate-recipes.py`; until that
  mirror lands, `check-drift.py` reports sibling recipe-schema drift
  outside `--ci`.
- Decision is schema-constrained by a documented subset rather than a
  full JSON Schema compiler; unsupported schema keywords fail explicitly
  at request time instead of being ignored.
- Cross-modality dispatch validation (rejecting an endpoint whose task
  does not match the resolved Recipe) landed in the P2 follow-up #283:
  gateway dispatch compares every resolved Recipe task with the endpoint
  matrix and fails closed before Slot load, and non-gufo adapters reject
  non-llm launches until verified task flags exist.
