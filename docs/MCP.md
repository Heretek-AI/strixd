# `strixd-admin` MCP contract (`/mcp/admin`)

This page documents the PB-17/MB-07 MCP tool-surface contract, the
operator-owned per-model tool-defaults schema, and the security
checklist. The contract and schema shape are adapted from MBufo
(`tools/mbufo-mcp`, MIT, commit
`235c2736e5a3eb2a1a9e14245f09733e7db81d3b3`); see
[`THIRD_PARTY_NOTICES.md`](../THIRD_PARTY_NOTICES.md).

## Transport and configuration

- Endpoint: `POST /mcp/admin` (JSON-RPC 2.0 `Streamable HTTP`) and
  `GET /mcp/admin` (`SSE` server notifications, currently
  `notifications/tools/list_changed`).
- Authentication and `Origin` defence reuse the existing bind-aware
  gateway middleware (`require_auth` + `origin`): loopback binds pass
  as elsewhere; non-loopback binds require an admin-tier credential
  (UI token or admin-scoped API key; inference keys answer `403`).
  The route is classified in `authz::ROUTE_CLASSES` and covered by
  the S-08 route ratchet.
- `MCP` is **disabled by default** (fail closed). Enable with:

  ```toml
  [mcp]
  enabled = true
  expose_organ_tools = false # second gate for inference capability tools
  ```

- Request bodies are capped at `256 KiB` (`MAX_MCP_BODY_BYTES`,
  router layer + explicit handler check). Tool responses are capped
  at `1 MiB`; backend error text is bounded to 300 characters and
  redacted.
- Config loading is fail-closed: unknown `[mcp]` keys, unknown
  capabilities, unknown/out-of-range/wrong-type tool-default params,
  duplicate `(capability, model_id)` entries and bad model ids fail
  `StrixdConfig::from_toml` / `load_or_default` (refusing to serve in
  `strixd serve`).
- No new listener: the MCP surface is mounted on the gateway router
  with a loopback default bind and never serves without the existing
  auth enforcement. No health/config introspection surface is added
  outside auth.

## Tool catalog and visibility

| Tool | Projection | Gate | Notes |
| --- | --- | --- | --- |
| `strixd_status` | aggregated read-only | `mcp.enabled` | Always listed; call first. Bounded status, capability readiness/reasons, `using_default_params`, route cap 50, no secrets/raw logs/config. |
| `strixd_slots_list` | `GET /api/v1/slots` | `mcp.enabled` | Existing REST shape, redacted. |
| `strixd_memory_status` | `GET /api/v1/memory` | `mcp.enabled` | Existing REST shape. |
| `strixd_routes_list` | `GET /api/v1/routes` | `mcp.enabled` | Existing REST shape. |
| `strixd_recipes_list` | `GET /api/v1/recipes` | `mcp.enabled` | Existing REST shape. |
| `strixd_doctor` | `GET /api/v1/doctor` | `mcp.enabled` | Existing REST shape. |
| `strixd_embed` | `POST /v1/embeddings` | `mcp.enabled` + `mcp.expose_organ_tools` | Task input `input` only; model selected server-side. |
| `strixd_rerank` | `POST /v1/rerank` | `mcp.enabled` + `mcp.expose_organ_tools` | Task inputs `query`, `documents` only; model selected server-side. |

- Every tool has a `route_method`/`route_pattern` projection checked
  against `ROUTE_CLASSES` by a drift test; adding a tool without a
  real route fails the test. Organ tools exist for `embedding` and
  `rerank`; `strixd_status` reports readiness for all seven capabilities
  (`llm`, `embedding`, `rerank`, `tts`, `asr`, `decision`, `image`), with
  TTS/ASR/Decision/Image marked not exposed as MCP tools and pointing at
  their direct HTTP routes (`/v1/audio/speech`,
  `/v1/audio/transcriptions`, `/v1/systemone`, `/v1/images/generations`).
  Chat models are state-only in `strixd_status` and are not exposed as
  tools.
- `tools/list` depends only on policy visibility, never on loaded
  models, slot state or backend health. Inference tools stay listed
  while their model is unloaded; calling one returns an actionable
  `isError` hint (`CapabilityUnavailable`) and never auto-loads or
  calls upstream.
- `tools/list_changed` is advertised in `initialize`
  (`capabilities.tools.listChanged = true`) and emitted at most once
  per actual visible-tool-set change (first listing seeds the
  snapshot; repeated lists emit nothing). The call path also checks
  visibility so a stale client tool cache gets a clear
  `PolicyDenied` result.
- All current tools carry `readOnlyHint: true`,
  `destructiveHint: false`, `idempotentHint: true`,
  `openWorldHint: false`.
- Every `inputSchema` is closed (`additionalProperties: false`) and
  validated server-side before dispatch (`type`, `properties`,
  `required`, `enum`, numeric/string/array bounds, `anyOf`). Unknown
  arguments (including path-like arguments) fail with
  `unsupported argument(s)`.
- Results return a concise text block plus `structuredContent`.
  `ImageContent` blocks (`type: "image"`, base64 data, allowlisted
  MIME, `2 MiB` cap) are implemented in the result builder
  (`mcp::media_result`/`mcp::image_block`) for future media
  capabilities; no local path is ever read from an LLM argument.

## Typed errors

Expected failures are normal `tools/call` results with
`isError: true` and `structuredContent.error = {code, message, hint,
retryable, http_status}`. JSON-RPC protocol errors are reserved for
malformed frames (`-32700` parse, `-32600` invalid request, `-32601`
method not found, `-32602` invalid params shape).

Codes: `invalid_args`, `unknown_tool`, `capability_unavailable`,
`policy_denied`, `backend_error`, `timeout`.

The status→hint mapping (`mcp::hint_for_status`) is actually wired
into `ToolError::from_http` for REST projection and upstream failures
(400 inputSchema, 401 credential, 403 scope, 404 refresh ids, 409
re-read state, 429 retry later, 503 backend/slot unavailable). This
fixes MBufo's observation that its `parse_error_hint` helper was dead
code; tests assert every mapping through real `ToolError` construction
and a 503 projection response.

## Operator per-model tool defaults

Single source of truth: `crates/strixd-core/src/tool_defaults.rs`
(`strixd.tool_defaults.v1`), shared by:

- API validation/schema: `GET /api/v1/tool-defaults`,
  `POST|PUT /api/v1/tool-defaults`,
  `DELETE /api/v1/tool-defaults?capability=...&model_id=...`.
- Config schema:

  ```toml
  [mcp]
  enabled = true
  expose_organ_tools = true

  [[mcp.tool_defaults]]
  capability = "embedding"
  model_id = "embed-assignment" # stable Assignment name from /v1/models
  [mcp.tool_defaults.params]
  dimensions = 512
  encoding_format = "base64"
  ```

- Runtime: MCP handlers resolve defaults per `(capability,
  assignment_name)` with `resolve_tool_params`; `strixd_status`
  reports effective params and `using_default_params` /
  `using_defaults`; edits apply to the next tool call without
  restart, and reset removes the card entry so schema defaults apply.
- LLM/tool callers cannot set operator-owned keys: passing
  `encoding_format`/`dimensions` (or `top_n`/`return_documents`) in
  tool arguments is rejected before any backend call with
  `invalid_args` and a hint pointing to
  `PUT /api/v1/tool-defaults`.
- Capabilities listed are all seven routes strixd serves: `llm`,
  `embedding`, `rerank`, `tts`, `asr`, `decision`, and `image`
  (`embedding` and `rerank` expose operator-tunable parameters for their
  MCP organ tools; `llm`, `tts`, `asr`, `decision`, and `image` are
  present with honest empty tables because chat is state-only and the
  other modalities have no MCP organ tool yet). Unknown capability/model
  ids are rejected on write; stale entries for removed model ids are
  ignored gracefully at resolution.
- `mcp.tool_defaults` is an immediate settings leaf; other `[mcp]`
  switches remain restart-required.

## Security checklist

- [x] Fail-closed config loading (`mcp.enabled=false` default;
      unknown fields/params/capabilities/bad ranges rejected at load;
      disabled endpoint answers `404 mcp_disabled`).
- [x] Double-gating unfinished/inference capabilities
      (`mcp.enabled` + `mcp.expose_organ_tools`; hidden tool calls
      return `policy_denied`, never silently dispatch).
- [x] Re-check auth/scope/policy on every request/call (existing
      middleware; admin-tier route classification; loopback posture
      unchanged; LAN inference keys `403`).
- [x] Constant-time credential compares reused from the gateway
      auth path (no new token comparison implementation).
- [x] Origin/Host rebinding defence reused (cross-origin POST rejected
      `403 origin_forbidden` before MCP dispatch).
- [x] Bounded request body (`256 KiB`), bounded tool inputs (embedding
      `16 KiB`, rerank `32 KiB`, schema string/array/item caps),
      bounded responses (`1 MiB`) and bounded error text (`300` chars).
- [x] No arbitrary local path reads from LLM args; unknown/path
      arguments rejected; temp artifacts/stale sweep are not
      applicable (this surface creates no temp files or media
      artifacts; images are inline bounded blocks when added).
- [x] No secrets/config/raw-log echo in status or errors; redaction
      helpers applied to error text and existing REST projections
      keep their redaction.
- [x] Rejected MBufo anti-patterns: no default `0.0.0.0` MCP bind, no
      optional/blank auth pass, no disabled DNS-rebinding/Origin
      checks, no cleartext auth header in GET, no unpinned Python
      sidecar dependencies (implemented in Rust on the existing
      router).
- [x] Negative regression tests: disabled endpoint, LAN auth matrix,
      origin rejection, oversized body, strict arg rejection (bool as
      int, ranges, enum, unknown/path args), operator-owned arg
      rejection, unloaded capability no-upstream-call, fail-closed
      config validation.
