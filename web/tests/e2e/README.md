# Playwright smoke harness (S-21, issue #46)

Chromium-only smoke tests over **route mocks only**: every gateway
request is stubbed with `page.route` (see `fixtures/mockApi.ts`).
There is no in-page application mock layer and no production code
path keyed to tests. Specs live in `specs/`, helpers in `helpers/`,
the extended `test`/`expect` fixture in `fixtures/test.ts`.

## Why `vite preview` of the production build

The `webServer` block in `playwright.config.ts` runs
`bun run build && bunx vite preview --port 4173 --host 127.0.0.1`,
so specs exercise the shipped artefact (hashed assets, production
React) rather than the dev server. `reuseExistingServer` is
`!process.env.CI`: locally you may reuse a preview server you
started yourself (kill anything on port 4173 for a guaranteed
fresh build); CI always builds and serves its own.

## Viewports

Two Playwright projects run every spec: `chromium-1440`
(1440×900) and `chromium-390` (390×844), from
`devices["Desktop Chrome"]` with a viewport override. Workers 1,
`fullyParallel: false`, `retries: 0` — flakes must fail loudly,
never be hidden by a retry. Target: whole suite < 2 min locally.

## Guard (auto, every spec)

`fixtures/test.ts` attaches, before the test body runs:

- `console` errors, uncaught `pageerror`s, and requests whose
  origin differs from the preview origin (`data:`/`blob:` exempt)
  are collected (`helpers/guard.ts`);
- at teardown the collections **and** the mock layer's
  unmocked-request list must be empty, or the spec fails.

`specs/guard.e2e.ts` proves the wiring: it disables the
auto-assert (`guard.disableAutoAssert()`) and asserts the collector
captured a deliberate `console.error`.

One narrow allowlist exists: Chromium's browser-generated
`Failed to load resource: … status of 500` report for a
deliberately injected failure (`failRoute`), bound to both the
exact message text **and** an `/api/v1/` or `/v1/` pathname on
the resource URL (so a preview-server 500 on a static asset
cannot hide behind it). The mock layer answers everything
else 200 (404 only for unmocked paths, caught by the
unmocked-list assert); app `console.error` calls still trip
the guard.

Specs are named `*.e2e.ts`, not `*.spec.ts`: `bun test`
discovers `*.spec.*` files, so the Playwright config sets
`testMatch` for the `.e2e.ts` suffix to keep the two runners
from claiming each other's files.

## Mock layer

`fixtures/mockApi.ts` `installMockApi(page, overrides?)` registers:

- `**/api/v1/**` — every management endpoint in the closed
  dispatch of `src/api.ts` (doctor, Slots (+ tombstones envelope),
  Recipes, Runners, Routes, downloads, chats/messages, prompts,
  benchmarks/gate-report), typed via the `src/api.ts` response
  types. Default canned payloads use canonical glossary terms
  (Recipe/Runner/Slot/Route/Channel/Memory Budget).
- `**/v1/chat/completions` — a single-chunk `text/event-stream`
  body of OpenAI-shaped `choices[].delta.content` frames plus
  `[DONE]`, matching `SseDeltaParser`.
- `**/favicon.ico` — 204, so a favicon probe cannot trip the guard.

**Telemetry needs no in-page stub.** Production telemetry is an
authenticated `fetch` stream (`streamTelemetry` in `src/api.ts`),
not `EventSource`; a fulfilled single-chunk event-stream body
(`data: <TelemetrySnapshot JSON>\n\n`) is indistinguishable to the
reader, so no DOM-level shim and no guard allowlist for it exists.

Views poll (Slots 5s, slot logs 2s, downloads 2s/10s), so GET
handlers are stateless and replay the same payload; chat messages
are stateful (POST appends, GET-after-invalidate returns them).

An unmocked gateway request is recorded and answered `404` with
the `{error:{message,type,code}}` envelope; the teardown guard
then fails the spec with the `METHOD /path` list.

### Failure injection

`failRoute(page, pattern, {status, message})` registers a stub
answering with the management error envelope. Register it **after**
`installMockApi` (the fixture does): Playwright runs
last-registered handlers first, so the failure stub wins.

### Adding a route

1. Add the endpoint to the handler in `installMockApi` (match on
   method + path/segments, return the `src/api.ts`-typed shape).
2. If a view now calls it during an existing spec, no spec change
   is needed — the unmocked guard will tell you if you missed one.
3. To vary a payload per spec, pass `overrides` when calling
   `installMockApi` directly instead of using the fixture.

## Local setup

The browser binary is machine-local (~150 MB in
`~/.cache/ms-playwright`) and never committed:

```sh
bun install
bunx playwright install chromium
bun run test:e2e
```

Version is pinned exactly (`@playwright/test` in
`package.json` devDependencies); upgrade deliberately, then
reinstall the browser build it selects.

## Artifacts

Screenshots and traces are kept **only on failure**
(`screenshot: "only-on-failure"`, `trace: "retain-on-failure"`,
`video: "off"`). `test-results/` and `playwright-report/` are
gitignored (`web/.gitignore`) — delete them freely; they are
regenerated per run.

## CI

The `web` job in `.github/workflows/ci.yml` installs Chromium
with OS dependencies (`bunx playwright install --with-deps
chromium`) and runs `bun run test:e2e` after the build/fallow
steps. `CI=true` makes the webServer build fresh and never reuse
an existing server.
