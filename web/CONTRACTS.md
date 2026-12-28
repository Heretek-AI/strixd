# Web ↔ gateway contract (S-50, issue #69)

The authoritative route inventory for the web client. The
`shapes.test.ts` suite audits this table against the gateway
routers (`crates/strixd-gateway/src/api.rs` management router +
`crates/strixd-gateway/src/lib.rs` inference routes): every
router path must appear exactly once below, and every row's
client function must exist in `web/src/api.ts`. Response key
shapes live in `web/src/api/shapes.json` (keys-only, mirroring
the TS interfaces and the Rust serde structs; not codegen — the
TS interfaces remain hand-owned). Representative live-shaped
bodies live in `web/src/api/real-bodies.json`; the suite diffs
every nested path of those fixtures against `shapes.json`, so
nested leaf drift (not only top-level key drift) fails the test.

## Envelopes

- Management errors: `{ "error": { "message", "type", "code" } }`
  (optional `details.fields[]` on validation failures).
- Inference errors: OpenAI/Anthropic-shaped envelopes per route.
- `GET /api/v1/slots` wraps: `{ "slots": [...], "tombstones": [...] }`
  (bare-array drift is exactly what `shapes.json` guards).

## Slot logs (`GET /api/v1/slots/{id}/logs`)

The route carries two explicit representations (issue #251):

- Default (no `format` query, or `format=sse`): open-ended SSE stream
  (`Content-Type: text/event-stream`), one frame per line
  `data: {"slot_id":"…","line":"…"}` plus `: keep-alive` heartbeats
  while polling. Existing streaming API clients keep this contract.
- Snapshot (`?format=json`): finite one-shot JSON
  (`Content-Type: application/json`) with shape
  `{ "slot_id": "...", "lines": ["..."] }`. `getSlotLogs` in
  `web/src/api.ts` requests this mode so `useQuery` (Logs view,
  2 s poll) and Dashboard diagnostics resolve without reading a live
  SSE stream as JSON.
- Unknown `format` values answer `400` with error code
  `invalid_format`.
- Unknown slots answer `404` before either representation starts, and
  log lines are redacted on read in both modes (S-11).

## 503 conditions

| Code | Where | Meaning |
|---|---|---|
| `store_not_configured` | store-backed `/api/v1` handlers (`require_store`) | No data directory resolved on the gateway; store-backed views are unavailable (web maps this via `reasonFor`, S-48). |
| `backend_unavailable` | management handlers over a failed backend call | Gateway backend failure, message redacted. |
| `slot_not_ready` | `/v1/*` dispatch | Slot still warming; retry shortly. |
| `slot_crash_looping` | `/v1/*` dispatch | Slot parked after repeated load failures; `Retry-After` header present. |

## Routes

| Method(s) | Path | Client fn (`web/src/api.ts`) |
|---|---|---|
| GET | `/healthz` | — (liveness probe) |
| GET | `/v1/models` | — |
| GET | `/v1/slots` | — |
| GET | `/slots` | — |
| GET | `/props` | — |
| GET | `/metrics` | — |
| POST | `/v1/chat/completions` | `streamChatCompletion` |
| POST | `/v1/responses` | — |
| POST | `/v1/embeddings` | — |
| POST | `/v1/rerank` | — |
| POST | `/v2/rerank` | — |
| POST | `/v1/audio/speech` | — |
| POST | `/v1/audio/transcriptions` | — |
| POST | `/v1/audio/translations` | — |
| POST | `/v1/images/generations` | — |
| POST | `/v1/images/edits` | — |
| POST | `/v1/systemone` | — |
| POST | `/v1/classify` | — |
| POST | `/v1/messages` | — |
| POST | `/v1/messages/count_tokens` | — |
| GET | `/api/v1/health` | — |
| GET | `/api/v1/auth/status` | — |
| GET | `/api/v1/doctor` | `getDoctor` |
| GET | `/api/v1/telemetry/stream` | `streamTelemetry` |
| GET | `/api/v1/slots` | `getSlots` |
| POST | `/api/v1/slots/{id}/pin` | `pinSlot` |
| DELETE | `/api/v1/slots/{id}` | `unloadSlot` |
| GET | `/api/v1/slots/{id}/logs` | `getSlotLogs` |
| GET | `/api/v1/recipes` | `getRecipes` |
| GET | `/api/v1/recipes/{id}/fit` | `getRecipeFit` |
| GET | `/api/v1/memory` | `getMemoryStatus` |
| GET | `/api/v1/connect` | `getConnect` |
| GET | `/api/v1/settings/status` | `getSettingsStatus` |
| GET, PUT | `/api/v1/startup-models` | `getStartupModels`, `updateStartupModels` |
| GET | `/api/v1/models/scan` | `getLocalModelScan` |
| GET | `/api/v1/runners` | `getRunners` |
| GET, POST | `/api/v1/routes` | `getRoutes`, `createRoute` |
| GET | `/api/v1/routes/{alias}` | — |
| GET | `/api/v1/assignments` | — |
| GET | `/api/v1/assignments/{name}/effective-tune` | — |
| GET, POST | `/api/v1/downloads` | `getDownloads`, `createDownload` |
| POST | `/api/v1/benchmarks/gate-report` | `createGateReport` |
| GET, POST | `/api/v1/benchmarks` | `listBenchmarks`, `createBenchmark` |
| GET, DELETE | `/api/v1/benchmarks/{id}` | `deleteBenchmark` |
| GET | `/api/v1/audit` | — |
| GET | `/api/v1/usage` | `getUsage` |
| GET | `/api/v1/tunes` | `getTunes` |
| GET, PUT | `/api/v1/tunes/{id}` | `getTune`, `updateTune` |
| POST | `/api/v1/tunes/{id}/restore` | `restoreTune` |
| GET | `/api/v1/events` | — |
| GET, POST | `/api/v1/keys` | `listKeys` |
| DELETE | `/api/v1/keys/{id}` | `deleteKey` |
| POST | `/api/v1/keys/{id}/rotate` | — |
| POST | `/api/v1/config/preview` | — |
| PUT | `/api/v1/config` | — |
| GET | `/api/v1/lineups/export` | — |
| POST | `/api/v1/lineups/plan` | — |
| POST | `/api/v1/lineups/converge` | — |
| GET, POST, PUT, DELETE | `/api/v1/tool-defaults` | — |
| GET, POST | `/mcp/admin` | — |

MB-08 additive endpoints: `GET /api/v1/recipes/{id}/fit?sessions=N` adds `session_fit` (`fit_sessions` shared-KV-cap accounting); `GET /api/v1/memory` adds `outstanding_promised_bytes` and `host_guard` (promised-vs-mapped bytes and host memory guard status). Both are optional additive fields; existing consumers are unchanged.

7-modality additive endpoints (#252): the seven routes above are `Inference`
class and proxy to the same upstream path. `GET /api/v1/connect`'s
`endpoints` object is extended with stable snake_case fields (matching the
existing path-segment convention) for all seven modalities:
`audio_speech` (`/v1/audio/speech`), `audio_transcriptions`
(`/v1/audio/transcriptions`), `audio_translations` (`/v1/audio/translations`),
`images_generations` (`/v1/images/generations`), `images_edits`
(`/v1/images/edits`), `systemone` (`/v1/systemone`), and `classify`
(`/v1/classify`), alongside the original `models`, `chat_completions`,
`responses`, `messages`, `embeddings`, and `rerank` fields. Decision routes
validate requests/responses per [docs/DECISION_CONTRACT.md](../docs/DECISION_CONTRACT.md)
and return structured `400`/`502` errors with codes `invalid_request`,
`invalid_response_format`, `unsupported_parameter`, or
`invalid_decision_response`. Multipart ASR/image-edit routes accept
`multipart/form-data` and forward the original bytes; the gateway's 32 MiB
body ceiling returns structured JSON `413` with code `request_too_large`.

Routes marked `—` exist on the gateway with no web client fn
yet (keys/config/audit/events landed server-side first); add
the fn and fill the cell when the UI consumes them.

Pruned (#255): the out-of-scope Chat and Prompt Library CMS routes
(`/api/v1/chats`, `/api/v1/chats/{id}`, `/api/v1/chats/{id}/messages`,
`/api/v1/prompts`, `/api/v1/prompts/{id}`) are removed; requests fall
through to the gateway's structured JSON `404` (`error.code = "not_found"`).
The lean built-in 7-modality Endpoint Playground (`PlaygroundView`)
covers the inference surface directly via `/v1/*`.
