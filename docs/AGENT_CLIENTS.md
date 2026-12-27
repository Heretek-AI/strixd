# Agent Clients — connecting agents to strixd

This guide documents the client contract for AI coding agents and other
automation using the `strixd` OpenAI/Anthropic-compatible gateway. It
covers endpoint/model discovery, sampling-field hygiene, thinking and
loop-guard guidance based on the behavior implemented in this repository
today.

> **Attribution:** Portions of the structure and rules in this guide are
> adapted from `MBufo` (`dardeaw/MBufo`) `docs/AGENT_CLIENTS.md` at commit
> `235c2736e5a3eb2a1a9e14245f09733e7db81d3b`, which is distributed under the
> MIT License, Copyright (c) 2026 gufo contributors. Behavioral claims
> below were rewritten and verified against strixd; strixd does not copy
> MBufo's engine-specific presets, thinking penalties, or history-washing
> implementation.

## Golden rules

1. **Discover the model id; do not hard-code a model.** Call `GET /v1/models`
   (or open the `Routes & API` view / `GET /api/v1/connect`) and use the
   advertised Assignment name — or a configured Route alias, which resolves
   through the same Assignment. `GET /api/v1/connect` returns the canonical
   base URLs and copyable OpenAI/Anthropic/curl snippets for each Route.
2. **Omit sampling fields you do not need.** strixd forwards the request
   body unchanged to the selected Engine; it does not inject sampling
   defaults. Omitted fields therefore let the Engine/Tune defaults apply.
3. **Explicit values win — including zero.** Because strixd does not
   rewrite request bodies, a field you send (for example
   `"presence_penalty": 0`) reaches the Engine verbatim and overrides any
   Engine-side default or preset. Only send a sampling override when you
   actually want to replace that default.
4. **Keep thinking/effort settings consistent within a conversation.**
   Changing reasoning/thinking parameters mid-thread can invalidate cached
   prompt state or force a full re-prefill depending on the Engine. Pick
   one setting per conversation unless you intend to pay that cost.
   strixd's `enable_thinking` Tune toggle is recorded/persisted as a
   reserved toggle; it is not yet emitted to Engine argv in this release,
   so do not rely on the gateway to toggle thinking for you.
5. **Guard against loops in the client.** strixd has no server-side
   repeated-history collapse or repeat guard today: identical tool-call
   loops are forwarded to the Engine as-is. Add a client-side detector
   (stop/steer after N identical tool calls or repeated assistant
   responses) as the last line of defense.

## Endpoint and authentication discovery

| Purpose | Path |
| --- | --- |
| Liveness | `GET /healthz` (public, no credential) |
| Auth posture | `GET /api/v1/auth/status` (public; reports bind/auth state, never secrets) |
| OpenAI models | `GET /v1/models` |
| Chat completions | `POST /v1/chat/completions` |
| Responses | `POST /v1/responses` |
| Anthropic messages | `POST /v1/messages` |
| Embeddings | `POST /v1/embeddings` |
| Rerank | `POST /v1/rerank` or `POST /v2/rerank` |
| Connect snippets | `GET /api/v1/connect` (management auth) |
| Settings status | `GET /api/v1/settings/status` (management auth; ports + secret booleans only) |

A loopback bind (`127.0.0.1` / `::1`) needs no credential. A non-loopback
bind refuses to start without an API key/UI token and requires
`Authorization: Bearer $STRIXD_API_KEY` (Anthropic clients may also send
`x-api-key`). For management requests from the WebUI, the single bearer
token is stored in the browser's `localStorage` (`strixd-token`).

The OpenAI-compatible base URL is `<origin>/v1`; the Anthropic base URL is
`<origin>` (clients append `/v1/messages`). `GET /api/v1/connect` reports
both for every Route, along with `engine`, `task` and per-capability
snippets. Secrets are never embedded in snippets; they reference
`$STRIXD_API_KEY`.

## Omit-vs-set table

| Field | Recommendation |
| --- | --- |
| `temperature`, `top_p`, `top_k` | Omit unless you need deterministic/creative control; let the Engine/Tune default apply. For repeatable checks, set explicitly per request. |
| `presence_penalty`, `frequency_penalty` | Omit unless testing; an explicit `0` overrides Engine defaults. |
| `max_tokens` / `max_completion_tokens` | Set a sensible cap for agent turns; this is a client budget, not a sampling preset. |
| `reasoning_effort`, thinking blocks | Keep constant per conversation; see rule 4. |
| `tools` / `tool_choice` | Client-owned; strixd forwards them unchanged. |
| `stream` | Supported on completions/messages; no gateway-side sampling mutation. |

## Copyable client recipes

### Generic OpenAI-compatible client

```python
import os
from openai import OpenAI

client = OpenAI(
    base_url="http://127.0.0.1:8080/v1",
    api_key=os.environ["STRIXD_API_KEY"],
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

Set `MODEL` from `GET /v1/models` or the `model` field in
`GET /api/v1/connect`.

### WebUI-adjacent agent tips

- In `Routes & API`, the **Connect snippets** section shows live
  per-Route curl, OpenAI SDK and Anthropic snippets generated by the
  gateway; copy the snippet rather than composing URLs by hand.
- On an error, first check `GET /api/v1/auth/status` (is auth required?)
  and `GET /healthz`; then check `GET /api/v1/settings/status` for port and
  restart state, and the Doctor view for host readiness.

## Troubleshooting checklist

1. **Model not found / 404** — refresh `GET /v1/models`; the advertised
   ids are Assignment names (Route aliases also resolve). The route may
   have been removed or its assignment quarantined; check the Doctor/API
   error envelope (`error.code`) for the actionable cause.
2. **401/403 on management calls** — save the bearer token in the WebUI or
   pass `Authorization: Bearer $STRIXD_API_KEY`; loopback requests need no
   key, non-loopback requests always do.
3. **Repeated tool calls or rambling** — add a client-side repeat guard and
   stop pinning sampling overrides you did not intend; explicit values beat
   Engine defaults.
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

## What strixd does NOT claim to do

- No gateway-injected sampling presets or per-model default sampling
  values (the request body is forwarded unchanged).
- No server-side repeated-history washing/repeat guard.
- No automatic thinking-off presence penalty or model-family sampling
  heuristics; those are Engine/Tune concerns.
- No secret values in `/api/v1/settings/status`, `/api/v1/auth/status` or
  `/api/v1/connect` (booleans and placeholders only).

## Provenance

Adapted from MBufo `docs/AGENT_CLIENTS.md` (`dardeaw/MBufo` commit
`235c2736e5a3eb2a1a9e14245f09733e7db81d3b`, MIT License,
Copyright (c) 2026 gufo contributors). The original project's NOTICE and
THIRD_PARTY_NOTICES carry its upstream provenance; this adaptation rewrites
all behavioral guidance for strixd's gateway and adds no MBufo engine code.
