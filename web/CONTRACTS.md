# Web ↔ gateway contract (S-50, issue #69)

The authoritative route inventory for the web client. The
`shapes.test.ts` suite audits this table against the gateway
routers (`crates/strixd-gateway/src/api.rs` management router +
`crates/strixd-gateway/src/lib.rs` inference routes): every
router path must appear exactly once below, and every row's
client function must exist in `web/src/api.ts`. Response key
shapes live in `web/src/api/shapes.json` (keys-only, generated
from the TS interfaces that mirror the Rust serde structs;
not codegen — the TS interfaces remain hand-owned).

## Envelopes

- Management errors: `{ "error": { "message", "type", "code" } }`
  (optional `details.fields[]` on validation failures).
- Inference errors: OpenAI/Anthropic-shaped envelopes per route.
- `GET /api/v1/slots` wraps: `{ "slots": [...], "tombstones": [...] }`
  (bare-array drift is exactly what `shapes.json` guards).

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
| GET, POST | `/api/v1/chats` | `listChats`, `createChat` |
| GET, PUT, DELETE | `/api/v1/chats/{id}` | `getChat`, `updateChat`, `deleteChat` |
| GET, POST | `/api/v1/chats/{id}/messages` | `listMessages`, `postMessage` |
| GET, POST | `/api/v1/prompts` | `listPrompts`, `createPrompt` |
| GET, PUT, DELETE | `/api/v1/prompts/{id}` | `getPrompt`, `updatePrompt`, `deletePrompt` |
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

Routes marked `—` exist on the gateway with no web client fn
yet (keys/config/audit/events landed server-side first); add
the fn and fill the cell when the UI consumes them.
