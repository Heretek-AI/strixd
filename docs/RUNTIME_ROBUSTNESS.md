# Gateway Runtime Robustness Contract (MB-05)

This document records the gateway admission, stream-lifecycle,
liveness, and observability behavior added in issue #216. Adapted
from MBufo (`235c2736e5a3eb2a1a9e14245f09733e7db81d3b`, MIT,
Copyright (c) 2026 gufo contributors); see `THIRD_PARTY_NOTICES.md`.

## Fair bounded admission (S-30 extension)

- Per-Slot `max_inflight` (Assignment `max_inflight`) still caps
  concurrent admitted requests; `None`/0 is unlimited and never
  queues.
- Over-cap requests queue in per-client round-robin buckets.
  Client identity is derived from the authenticated actor
  (store key id, otherwise key fingerprint, UI token, loopback,
  or unauthenticated) — never a caller-supplied header.
- Defaults: `--max-pending 16` global pending waiters and
  `--max-pending-per-client` defaults to `--max-pending` (16),
  matching MBufo's serve defaults. `0` disables the corresponding
  cap.
- Stable rejections (pre-engine, before any upstream call):
  - global queue full → `429 queue_full` + `Retry-After: 1`
  - client bucket full → `429 client_queue_full` + `Retry-After: 1`
  - S-30 admission wait timeout (`gateway` admission wait budget,
    default 45 s) → `503 admission_timeout` + `Retry-After: 1`
  - per-request deadline → `408 deadline_exceeded`, no
    `Retry-After` (non-retryable). A deadline can come from
    `X-Strixd-Request-Timeout-Ms` (request header, relative to
    dispatch start) and/or `--request-timeout-ms` (`0` disables);
    the earlier deadline wins and is checked before enqueue,
    while queued, and before upstream dispatch.
- Cancellation-safe waiter cleanup and unlimited permits are
  preserved from S-30. Queue depth/running/admitted/queued/shed
  counters are exposed on `/metrics`.

## Stream lifecycle

- SSE responses emit `: ping\n\n` heartbeat comments every
  `--sse-heartbeat-ms` (default 15000, `0` disables) while the
  upstream is idle; heartbeats do not reset the liveness
  progress clock.
- OpenAI and native-Anthropic stream requests commit deferred
  `200 text/event-stream` headers after `--stream-headers-timeout-ms`
  (default 5000, `0` disables) if upstream headers have not
  arrived, so long queue/prefill waits do not look like dead
  connections. If the upstream later fails, the gateway emits one
  dialect-appropriate SSE error frame (`data: {"error":...}` for
  OpenAI, `event: error` for Anthropic) and ends without a clean
  terminal marker (`[DONE]`/`message_stop`). Non-stream requests
  and the translated Anthropic path (OpenAI upstream translated to
  Anthropic events) keep normal pre-header HTTP status/error
  behavior.
- Streamed responses are bounded by `--stream-max-output-bytes`
  (default 1 MiB, `0` disables); exceeding the ceiling terminates
  the stream with one transport error, drops the upstream body
  (cancelling the engine request), releases the slot mark and
  admission permit, and increments
  `strixd_stream_backpressure_events_total`.
- The gateway does not buffer whole streams: chunks are forwarded
  as they arrive; the deferred-header forwarding task uses a
  bounded 8-item channel so a slow client backpressures the
  upstream reader.
- Client disconnect drops the response body, which cancels the
  upstream request and records outcome `cancelled` once (usage
  ledger + `strixd_requests_cancelled_total`) while releasing the
  admission permit and slot in-use mark.
- `Server-Timing` carries `admission;dur=...` and
  `upstream;dur=...` on proxied inference responses. Upstream
  bytes and JSON bodies remain byte-for-byte verbatim (no
  `timings` injection into proxied documents).

## Engine liveness policy

The runtime `Slot.stalled` flag remains observational only: it is
set after repeated HTTP watchdog probe failures and never kills
or dispatch-gates a Slot by itself. The gateway adds:

- Sticky `device_lost`: an upstream `503` body indicating
  `device_lost` / `device lost` / `GPU context lost` marks the
  Slot sticky `device_lost`. Subsequent dispatch is refused
  pre-engine with `503 device_lost` and **no** `Retry-After`.
  State is visible in `/api/v1/slots` (additive when true),
  `/v1/slots`, and `strixd_slot_device_lost_total`. Explicit
  Slot unload (`DELETE /api/v1/slots/{id}`) clears liveness state
  after a successful unload. Supervisor/process death still uses
  the existing scheduler prune → tombstone → crash-loop breaker
  lifecycle (an engine exiting 75 follows that same restart
  path); no automatic kill is introduced for a stalled slot.
- No-progress stall watchdog: `--stall-timeout-ms` (default `0`
  disabled; non-zero must be at least 60000 ms) arms a gateway
  watchdog over dispatched requests. Progress is observed bytes
  from upstream (heartbeats excluded). While at least one request
  is active and no progress has arrived for the window, the Slot
  is `wedged`: dispatch is refused pre-engine with
  `503 slot_unresponsive` + `Retry-After: 1`,
  `strixd_slot_stall_events_total` increments (logged once per
  episode), and `/api/v1/slots` gains additive `wedged: true`.
  Existing S-33 stream idle/total bounds still terminate the
  wedged stream itself; dropping it releases the permit and
  clears active progress state.

## Observability contract

- `GET /props` (llama-compatible shape: `model_alias`,
  `model_path`, `build_info`, `total_slots`,
  `default_generation_settings`, `modalities`) — `model_path`
  is admin-only (loopback, UI token, admin key) and `null` with
  `model_path_redacted: true` for inference-scoped keys.
- `GET /slots` and `GET /v1/slots` return an array of live Slot
  objects with `id`, `state`, `is_processing`, `users`,
  `stalled`, `wedged`, `device_lost`, `active_requests`, and
  admission counters; diagnostic prompt/token counters are
  present as zero placeholders (strixd does not inspect engine
  prompt state).
- `GET /metrics` is Prometheus text (`text/plain; version=0.0.4`)
  and admin-classified on non-loopback binds. It exposes slot
  state, liveness gauges, admission depth/counters/shed reasons,
  request outcome counters, stream heartbeat/backpressure/deferred
  counters, and stall/device-lost counters.
- Route classification: `/props`, `/slots`, `/v1/slots` are
  `Inference`; `/metrics` is `Management` (admin-only on
  non-loopback).

## Scheduling policy mapping (future engine adapter/scheduler)

MBufo's intra-engine scheduling ideas are not gateway queue
features; they belong in the engine adapter/future token
scheduler contract:

- prefill chunking bounded by a token budget between decode
  rounds (protect ITL of resident streams);
- shortest-remaining-time-first with aging (`waited >= 2x
  remaining` first) and unit-finishing priority for prefill;
- mixed-batch capability metadata (`mixed_prefill_decode`,
  `batched_multi_token_decode`, max concurrent sessions/progress
  events) on runners so `/props`/models metadata can advertise
  what an engine actually guarantees.

No engine adapter behavior is changed in this package; the
gateway admission layer is per-request/slot lifecycle only.

## Deferred follow-ups

- Mutating unload drain/409 in-use guard (`allow_evict=false`
  `409 insufficient_memory`, graceful unload drain) is left for
  the PB-09/#206 delta package; strixd still stops a Slot
  immediately on unload and relies on the gateway's in-use mark
  for eviction protection.
- `usage.strixd` namespaced scheduler telemetry and `timings`
  body fields are not injected to keep proxied responses
  byte-exact; only `Server-Timing` headers are added here.
- Reasoning model metadata on `/v1/models` remains MB-04 scope.
- Docs drift guard for ported doc claims remains a CI follow-up;
  this document is pinned to the implemented defaults above.
