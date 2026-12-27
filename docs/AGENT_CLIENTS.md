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
   override the recommended preset. The gateway's default request path is
   byte-exact pass-through; per-model preset injection is opt-in
   (`STRIXD_SAMPLING_PRESETS=1`).
3. **Explicit values always win, including zero.** A client that sends
   `presence_penalty: 0` on every request disables the non-thinking
   anti-repetition preset (`presence_penalty: 1.5` for Qwen non-thinking)
   when presets are enabled. This is a common cause of "the model loops
   forever when thinking is off".
4. **Keep thinking effort consistent within a conversation.** Changing
   effort mid-conversation changes the rendered prompt prefix and forces a
   full re-prefill; pick the effort per session, not per turn.
5. **Guard loops at the client too.** Sampling presets and the engine's
   repeated-history washing reduce loops, but a harness-level repeat guard
   (block or warn when the same tool call repeats) is the reliable last line
   of defense.

## Endpoint, authentication, and model discovery

- Base URL: `http://<host>:<port>/v1`.
- Authentication follows the gateway bind policy: loopback binds pass
  through; non-loopback binds require `Authorization: Bearer <key>` (API key
  or UI token) and enforce per-key scopes.
- Discover served model ids with `GET /v1/models`; the `id` is the
  Assignment name (aliases remain callable for compatibility but are not
  advertised). Use the exact `id` strings in client configuration.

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
- stable error codes/statuses (`unsupported_parameter`, `invalid_stop`,
  `invalid_sampling`, `tool_choice_unsatisfied`, `device_lost`, etc.).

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
