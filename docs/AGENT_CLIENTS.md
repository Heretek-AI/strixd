# Configuring Agent Clients

Adapted from MBufo `docs/AGENT_CLIENTS.md` at commit
`235c2736e5a3eb2a1a9e14245f09733e7db81d3b` (Copyright (c) 2026 gufo
contributors, MIT License). See `THIRD_PARTY_NOTICES.md`. Strixd sections
reflect the current gateway contract (raw-body pass-through by default).

Coding-agent harnesses — OpenCode, Codex, Claude Code-style clients, and
custom agents — all talk to the same `/v1` endpoint. Most agent quality
problems (looping tool calls, rambling until the token limit) trace back to
the client, not the model: a client that pins its own sampling values can
override the model's recommended preset, and repeated tool-call history can
attract loops.

## Golden rules

1. **Discover model capabilities from `GET /v1/models`.** Strixd emits
   additive `reasoning` / `reasoning_options` metadata (models.dev shape)
   and `sampling_defaults` metadata per model. Unmapped model families
   advertise `reasoning.support: "unknown"` and pass reasoning controls
   through unchanged; mapped families advertise their native effort steps,
   disable/budget support, and defaults.
2. **Omit sampling fields you do not specifically need.** Do not pin
   `temperature`, `top_p`, `top_k`, `min_p`, `presence_penalty`,
   `frequency_penalty`, or `repeat_penalty` unless you deliberately want to
   override the recommended preset. On native OpenAI/Anthropic paths the
   gateway's default request body is byte-exact pass-through; per-model
   preset injection is opt-in (`STRIXD_SAMPLING_PRESETS=1`). Engines without
   native Anthropic support translate `/v1/messages` to Chat Completions
   (see the translation note below).
3. **Explicit values always win, including zero.** A client that sends
   `presence_penalty: 0` on every request disables the non-thinking
   anti-repetition preset (`presence_penalty: 1.5` for Qwen non-thinking)
   when presets are enabled. This is a common cause of "the model loops
   forever when thinking is off".
4. **Keep thinking effort consistent within a conversation.** Changing
   effort mid-conversation changes the rendered prompt prefix and forces a
   full re-prefill; pick the effort per session, not per turn.
5. **Guard loops at the client too.** Opt-in sampling presets and the
   opt-in repeated-history washing (`STRIXD_LOOP_GUARD=1`) reduce loops, but a
   harness-level repeat guard (block or warn when the same tool call repeats)
   is the reliable last line of defense.

## Endpoint, authentication, and model discovery

- Base URL: `http://<host>:<port>/v1`; Anthropic base URL is
  `http://<host>:<port>` (clients append `/v1/messages`).
- Authentication follows the listener **bind**, not the client address: a
  loopback bind (`127.0.0.1`/`::1`) passes through; a non-loopback bind
  refuses to start without an API key/UI token and requires
  `Authorization: Bearer $STRIXD_API_KEY` on every request, including
  requests from `127.0.0.1`. The gateway currently reads only the
  `Authorization: Bearer` header (not `x-api-key`), so Anthropic SDK clients
  should send that header explicitly (the generated Anthropic SDK snippet
  includes `default_headers`). Management requests from the WebUI store the
  bearer token in browser `localStorage` under `strixd-token`. Per-key
  scopes are enforced when configured.
- Discover served model ids with `GET /v1/models`; the `id` is the
  Assignment name (aliases remain callable for compatibility but are not
  advertised). Use the exact `id` strings in client configuration.

| Purpose | Path |
| --- | --- |
| Liveness | `GET /healthz` (public, no credential) |
| Auth posture | `GET /api/v1/auth/status` (public; bind/auth state, no secrets) |
| OpenAI models | `GET /v1/models` |
| Chat completions | `POST /v1/chat/completions` |
| Responses | `POST /v1/responses` |
| Anthropic messages | `POST /v1/messages` |
| Token count | `POST /v1/messages/count_tokens` (zero side effects) |
| Embeddings | `POST /v1/embeddings` |
| Rerank | `POST /v1/rerank` or `POST /v2/rerank` |
| TTS | `POST /v1/audio/speech` (JSON: `model`, `input`, `voice`, optional `response_format`) |
| ASR transcription | `POST /v1/audio/transcriptions` (multipart passthrough, `model` field required) |
| ASR translation | `POST /v1/audio/translations` (multipart passthrough, `model` field required) |
| Image generation | `POST /v1/images/generations` (JSON `model`, `prompt`, ...) |
| Image edits | `POST /v1/images/edits` (multipart passthrough; JSON also accepted when the engine supports it) |
| Decision (systemone) | `POST /v1/systemone` (`strixd.decision.v1`, see [DECISION_CONTRACT.md](./DECISION_CONTRACT.md)) |
| Decision (classify) | `POST /v1/classify` (`strixd.decision.v1`, required `labels`) |
| Connect snippets | `GET /api/v1/connect` (management auth) |
| Settings status | `GET /api/v1/settings/status` (management auth; ports + secret booleans only) |

`GET /api/v1/connect` reports canonical OpenAI/Anthropic base URLs plus
per-Route curl, OpenAI SDK, and Anthropic SDK snippets generated from the
live Route → Assignment → Recipe task/engine. Its `endpoints` object lists
all modality paths with stable snake_case fields: `models`,
`chat_completions`, `responses`, `messages`, `embeddings`, `rerank`,
`audio_speech`, `audio_transcriptions`, `audio_translations`,
`images_generations`, `images_edits`, `systemone`, and `classify`.
Snippets reference `$STRIXD_API_KEY` only and never embed credentials; the
endpoint validates caller-supplied origins and rejects non-URL/shell-unsafe
values. In the WebUI `Routes & API` view, the **Connect snippets** section
renders these per-Route cards and its Copy button falls back to legacy
clipboard support for insecure origins.

## Modalities (TTS, ASR, Image, Decision)

All seven modalities are first-class `Inference` routes. TTS and image
generation take JSON; ASR transcription/translation and image edits are
multipart/form-data passthroughs whose original bytes, `Content-Type`, and
`Accept` are forwarded untouched after the gateway extracts and validates
the `model` form field (bounded parser; binary payloads are never decoded or
logged; 32 MiB body ceiling returns structured JSON `413
request_too_large`). The `RecipeTask` and `ToolCapability` wire names are
`llm`, `embedding`, `rerank`, `tts`, `asr`, `decision`, and `image`.

Decision requests are always validated against the documented
`strixd.decision.v1` contract (not only under `STRIXD_PREFLIGHT=1`), and a
successful upstream response is validated fail-closed (`502
invalid_decision_response` on violation). Upstream `4xx`/`5xx` errors stay
verbatim. See [DECISION_CONTRACT.md](./DECISION_CONTRACT.md) for the
request/response schema, labels rules, documented output-schema subset and
curl examples.

```sh
curl -sS http://127.0.0.1:8080/v1/audio/speech \
  -H "Authorization: Bearer $STRIXD_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"model":"tts-model","input":"Hello","voice":"alloy","response_format":"wav"}' \
  --output speech.wav

curl -sS http://127.0.0.1:8080/v1/audio/transcriptions \
  -H "Authorization: Bearer $STRIXD_API_KEY" \
  --form-string 'model=asr-model' -F 'file=@speech.wav'

curl -sS http://127.0.0.1:8080/v1/images/generations \
  -H "Authorization: Bearer $STRIXD_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"model":"image-model","prompt":"a cat"}'

curl -sS http://127.0.0.1:8080/v1/systemone \
  -H "Authorization: Bearer $STRIXD_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"model":"decision-model","input":"Is this safe?","labels":["safe","unsafe"]}'
```

## Thinking control

Chat/Responses clients can send any of:

| Field | Values |
| --- | --- |
| `reasoning_effort` (Chat/Responses) | `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max` |
| `reasoning.effort` (Responses) | same values |
| `chat_template_kwargs.enable_thinking` | `true` / `false` |
| `thinking.type` (Messages-style) | `enabled` / `adaptive` / `disabled` |
| `output_config.effort` (Anthropic Messages) | `low`, `medium`, `high`, `xhigh`, `max` |
| `reasoning_budget_tokens` (Chat/Responses) | canonical budget; `thinking_budget_tokens` legacy alias, `-1` = default |

`none`, `enable_thinking: false`, and `disabled` are equivalent where the
model family allows disabling thinking. Reasoning-only families (for
example GPT-OSS, Inkling, NemoChonk) reject an explicit disable with `400
invalid_reasoning` instead of silently ignoring it; Qwen4 always thinks, so
its off/none/zero-budget controls raise to the lowest native effort. On
mapped families the gateway resolves effort to the nearest native step at or
below the request, clamps budgets, and echoes what was
applied in the `X-Strixd-Reasoning-Applied` response header
(`on effort=<level> [effort_mapped] [budget_clamped]` or `off`). The
translated Anthropic `/v1/messages` path maps `thinking`, `budget_tokens`,
and `output_config.effort` onto upstream Chat controls instead of dropping
them.

Clients that omit reasoning fields get engine defaults; unmapped families
always pass through untouched.

strixd's Tune `enable_thinking` field is recorded/persisted as a reserved
toggle and is not emitted to Engine argv in this release; use the wire-level
reasoning controls above rather than relying on the Tune toggle to flip
engine thinking.

## Sampling presets (when opt-in injection is enabled)

| Model / mode | Temperature | Top-p | Top-k | Presence penalty |
| --- | --- | --- | --- | --- |
| Qwen (incl. Flash-Next), thinking | 1.0 | 0.95 | 20 | 0 |
| Qwen (incl. Flash-Next), thinking off | 0.7 | 0.95 | 40 | **1.5** (min_p 0.05) |
| DeepSeek (agentic) | 1.0 | 0.95 | 0 | 0 |
| Gemma 4 / Glimmer | 1.0 | 0.95 | 64 | 0 |
| Inkling | 1.0 | 1.0 | 0 | 0 |
| GPT-OSS | 1.0 | 1.0 | 0 | 0 |
| LFM3 | 0.1 | 1.0 | 50 | 0 (repeat 1.1) |
| Mistral Nano | 1.0 | 1.0 | 0 | min_p 0.005 |

Filter order is deterministic: **penalties → temperature → top-k → top-p →
min-p**. Presets never touch output grammar / `response_format`. Precedence
when injection is enabled: explicit request value (including explicit zero)
> preset. Null request values inherit. `GET /v1/models` reports each model's
`sampling_defaults` (`preset`, `filter_order`, resolved `defaults`) so
tooling and benchmarks can inspect defaults without mutating request bytes.

## Repeated-history washing

When enabled (`STRIXD_LOOP_GUARD=1`), the gateway collapses each consecutive
run of identical history units (such as an assistant tool-call plus its
following tool-result messages), keeping the first unit with an appended
counter note (a verbatim two-step A-B-A-B
cycle collapses the same way). Signatures ignore per-call ids, argument key
order, `description` labels, and trailing whitespace. Only *consecutive*
exact repeats collapse; system/developer turns and image-bearing messages
are never collapsed; a run reaching the end of history keeps its first and
last unit. The default gateway path is byte-exact pass-through, so this
transform never runs unless explicitly enabled. The client's stored history
is untouched; only the upstream prompt copy is washed.

> **Anthropic route translation:** `/v1/messages` passes through byte-exact
> only for Engines with native Anthropic support. For Engines that speak only
> Chat Completions, the gateway translates the request: `tools` and
> `tool_choice` are mapped/transformed and some content blocks (including
> thinking blocks) may be dropped. Account for this when using `/v1/messages`
> with non-native engines.

## Preflight validation and constrained decoding

`STRIXD_PREFLIGHT=1` enables one strict request-contract layer:

- per-endpoint token field spelling (`max_tokens`/`max_completion_tokens`
  on Chat, `max_output_tokens` on Responses, `max_tokens` on Messages),
- stop limits (`stop` up to 4 on Chat; `stop_sequences` up to 64 on
  Messages; each 1–4096 UTF-8 bytes, total ≤ 16384),
- sampling range checks and neutral sampler handling (`mirostat: 0`,
  `typical_p: 1.0` accepted; active `mirostat` / `typical_p` rejected
  `unsupported_sampling`),
- `response_format` / Responses `text.format` envelope and bounded
  JSON-schema keyword/depth/size checks (`invalid_response_format`),
- reasoning parsing + capability resolution (`invalid_reasoning`),
- TTS JSON shape (`model`, non-empty `input`, optional `voice`,
  `response_format` enum, `speed` range) and image-generation JSON shape
  (`model`, non-empty `prompt`, `n`, `response_format`),
- stable error codes/statuses (`unsupported_parameter`, `invalid_stop`,
  `invalid_sampling`, `tool_choice_unsatisfied`, `invalid_decision_response`,
  `device_lost`, etc.).

Decision request/response validation (`strixd.decision.v1`) is always on
for `/v1/systemone` and `/v1/classify`, independent of `STRIXD_PREFLIGHT`.

Constrained decoding itself remains engine-owned: grammar/JSON-schema
compilation is advertised/validated as a capability-gated contract, never
emulated by copying MBufo's C++ constraint engine.

## Client recipes

### OpenCode

Point a provider at the gateway and declare the model id exactly as
`/v1/models` reports it. Leave sampling out of the model `options`; expose
reasoning efforts from `/v1/models` `reasoning.efforts` so the UI thinking
toggle maps onto `reasoning_effort`:

```jsonc
{
  "provider": {
    "strixd": {
      "npm": "@ai-sdk/openai-compatible",
      "name": "strixd",
      "options": {
        "baseURL": "http://<host>:<port>/v1",
        "apiKey": "<key-if-non-loopback>"
      },
      "models": {
        "qwen4-35b-a3b": {
          "id": "qwen4-35b-a3b",
          "tool_call": true,
          "reasoning": true,
          "capabilities": {
            "reasoning": {
              "supported": true,
              "effort": ["low", "medium", "xhigh"]
            }
          }
        }
      }
    }
  }
}
```

### Context measurement

`POST /v1/messages/count_tokens` validates the same Messages request shape
as `/v1/messages` (rejecting `stream: true`) and has zero side effects: it
never loads a Slot, touches LRU, admits a request, or writes a usage row.
It forwards to an already-loaded native Anthropic engine when available and
returns `501` when the model/engine cannot count tokens.

### Generic OpenAI-compatible client

```python
import os
from openai import OpenAI

client = OpenAI(
    base_url="http://127.0.0.1:8080/v1",
    # Loopback binds do not require auth; any placeholder works if unset.
    api_key=os.environ.get("STRIXD_API_KEY", "loopback-placeholder"),
)
models = [m.id for m in client.models.list()]
resp = client.chat.completions.create(
    model=models[0],
    messages=[{"role": "user", "content": "Hello"}],
    # Omit sampling fields; add max_tokens only when you need a bound.
)
print(resp.choices[0].message.content)
```

### curl conformance probe

```sh
curl -sS http://127.0.0.1:8080/v1/chat/completions \
  -H "Authorization: Bearer $STRIXD_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"model":"'"$MODEL"'","messages":[{"role":"user","content":"Hello"}]}'
```

Set `MODEL` from `GET /v1/models` or the `routes[].alias` (or
`assignment_name`) field in `GET /api/v1/connect`.

### Omit-vs-set quick table

| Field | Recommendation |
| --- | --- |
| `temperature`, `top_p`, `top_k` | Omit unless you need deterministic/creative control; let the Engine/Tune default apply (or the opt-in preset). For repeatable checks, set explicitly per request. |
| `presence_penalty`, `frequency_penalty` | Omit unless testing; an explicit `0` overrides Engine defaults and opt-in presets. |
| `max_tokens` / `max_completion_tokens` | Set a sensible cap for agent turns; this is a client budget, not a sampling preset. |
| `reasoning_effort`, thinking blocks | Keep constant per conversation; see Thinking control. |
| `tools` / `tool_choice` | Client-owned; forwarded unchanged on native OpenAI paths and native-Anthropic `/v1/messages`; translated for `/v1/messages` when the Engine lacks native Anthropic support. |
| `stream` | Supported on completions/messages; no gateway-side sampling mutation by default. |

## Troubleshooting checklist

1. **Model not found / 404** — refresh `GET /v1/models`; the advertised
   ids are Assignment names (Route aliases also resolve). The route may
   have been removed or its assignment quarantined; check the Doctor/API
   error envelope (`error.code`) for the actionable cause.
2. **401/403 on management calls** — save the bearer token in the WebUI or
   pass `Authorization: Bearer $STRIXD_API_KEY`; a loopback **bind** needs no
   key, while a non-loopback bind requires it for every request (even from
   `127.0.0.1`).
3. **Repeated tool calls or rambling** — add a client-side repeat guard,
   consider enabling `STRIXD_LOOP_GUARD=1`, and stop pinning sampling
   overrides you did not intend; explicit values beat Engine defaults and
   opt-in presets.
4. **Sudden long latency after changing thinking settings** — re-prefill
   cost; keep thinking/effort settings stable within a conversation.
5. **Settings edit did not take effect** — `GET /api/v1/settings/status`
   reports `running_port` vs `configured_port` and `restart_required`;
   config edits are validated and written atomically, then applied on the
   next `strixd serve` restart.
6. **Cold load takes minutes** — `GET /api/v1/slots` shows Slot state;
   `GET /api/v1/events` streams lifecycle events. The gateway refuses
   unloading an in-use Slot (`409 slot_in_use`) until in-flight requests
   drain.
7. **Unexpected request rejection** — with `STRIXD_PREFLIGHT=1`, check the
   stable error codes (`unsupported_parameter`, `invalid_stop`,
   `invalid_sampling`, `invalid_reasoning`, `invalid_response_format`,
   `tool_choice_unsatisfied`); without preflight, requests are passed
   through (invalid reasoning on a mapped family still fails fast).
   Decision routes always enforce `strixd.decision.v1` (`400` request
   contract errors; `502 invalid_decision_response` for invalid upstream
   success responses).

## What strixd does NOT claim to do

- Native OpenAI and native-Anthropic request paths are byte-exact
  pass-through by default: no gateway-injected sampling presets or
  repeated-history washing unless explicitly enabled
  (`STRIXD_SAMPLING_PRESETS=1`, `STRIXD_LOOP_GUARD=1`); preflight validation
  is likewise opt-in (`STRIXD_PREFLIGHT=1`). Engines without native Anthropic
  support receive a translated Chat Completions request for `/v1/messages`
  (tool mapping and content-block drops can apply).
- No automatic thinking-off presence penalty or model-family sampling
  heuristics outside the documented opt-in presets; those are Engine/Tune
  concerns by default.
- No secret values in `/api/v1/settings/status`, `/api/v1/auth/status` or
  `/api/v1/connect` (booleans and placeholders only).

## Provenance

Adapted from MBufo `docs/AGENT_CLIENTS.md` (`dardeaw/MBufo` commit
`235c2736e5a3eb2a1a9e14245f09733e7db81d3b`, MIT License,
Copyright (c) 2026 gufo contributors). The original project's NOTICE and
`THIRD_PARTY_NOTICES.md` carry its upstream provenance; this adaptation
rewrites all behavioral guidance for strixd's gateway and adds no MBufo
engine code or model weights.
