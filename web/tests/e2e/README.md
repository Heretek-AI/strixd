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
auto-assert (`guard.disableAutoAssert()`), asserts the collector
captured a deliberate `console.error`, and runs the negative
control inline — `assertGuardClean` on the tripped collection
must throw, so the proof fails if enforcement ever becomes a
no-op. The same file proves an unmatched `/v1/` request is
recorded as unmocked, answered locally (404), and trips the
guard. Unit equivalents live in `helpers/guard.test.ts` and
`fixtures/mockApi.test.ts` (run by `bun test`).

One narrow allowlist exists: Chromium's browser-generated
`Failed to load resource: … status of 500` report for a
deliberately injected failure, bound to the exact message text
**and** a resource URL matching a pattern the spec registered
through `failRoute(..., { handle })` (see `isInjectedFailureConsoleError`
in `helpers/guard.ts`). A pathname-only exemption would also
pass a real proxy/network 500 to an unmocked `/v1/` or
`/api/v1/` path, so no namespace prefix is exempt on its own.
The mock layer answers everything else 200 (404 only for
unmocked paths, caught by the unmocked-list assert); app
`console.error` calls still trip the guard.

Specs are named `*.e2e.ts`, not `*.spec.ts`: `bun test`
discovers `*.spec.*` files, so the Playwright config sets
`testMatch` for the `.e2e.ts` suffix to keep the two runners
from claiming each other's files.

## Mock layer

`fixtures/mockApi.ts` `installMockApi(page, overrides?)` registers:

- `**/api/v1/**` — every management endpoint in the closed
  dispatch of `src/api.ts` (doctor, Slots (+ tombstones envelope),
  Recipes, Runners, Routes, downloads, benchmarks/gate-report,
  keys/tunes/usage, and the playground connect surface), typed via
  the `src/api.ts` response types. Default canned payloads use
  canonical glossary terms (Recipe/Runner/Slot/Route/Channel/Memory
  Budget).
- `**/v1/**` (and bare `**/v1`) — fallback registered **before**
  the completions stub: any other `/v1/...` path is recorded in
  `unmocked` and answered 404 locally, so it can never escape to
  the `vite preview` `/v1` proxy (the configured gateway).
  `/api/v1/...` matches of the glob delegate to the management
  catch-all above.
- `**/v1/chat/completions` — a single-chunk `text/event-stream`
  body of OpenAI-shaped `choices[].delta.content` frames plus
  `[DONE]`, matching `SseDeltaParser`.
- `**/favicon.svg` — 200 `image/svg+xml` with the real shipped
  `web/public/favicon.svg` (linked from `index.html`), not a fake
  204; `**/api/v1/events` answers the S-41 `event: epoch` +
  keep-alive SSE frame; and the gate-report handler validates and
  echoes posted S-38 evidence instead of returning a canned pass.

**Telemetry needs no in-page stub.** Production telemetry is an
authenticated `fetch` stream (`streamTelemetry` in `src/api.ts`),
not `EventSource`; a fulfilled single-chunk event-stream body
(`data: <TelemetrySnapshot JSON>\n\n`) is indistinguishable to the
reader, so no DOM-level shim and no guard allowlist for it exists.

Views poll (Slots 5s, slot logs 2s, downloads 2s/10s), so GET
handlers are stateless and replay the same payload; benchmark and key
DELETE handlers mutate their lists so the deferred-delete toast specs
observe the committed delete.

An unmocked gateway request is recorded and answered `404` with
the `{error:{message,type,code}}` envelope; the teardown guard
then fails the spec with the `METHOD /path` list.

### Failure injection

`failRoute(page, pattern, {status, message, handle})` registers a
stub answering with the management error envelope. Register it
**after** `installMockApi` (the fixture does): Playwright runs
last-registered handlers first, so the failure stub wins. Pass
the spec's `handle` (the `mockApi` fixture) so the pattern is
recorded as an injected failure — only then does the guard exempt
that 500's Chromium resource report.

### Adding a route

1. Add the endpoint to the handler in `installMockApi` (match on
   method + path/segments, return the `src/api.ts`-typed shape).
2. If a view now calls it during an existing spec, no spec change
   is needed — the unmocked guard will tell you if you missed one.
3. To vary a payload per spec, extend the fixture **locally in
   that spec file** so overrides and the auto-guard share ONE
   handle — declare a fixture named `mockApi` that calls
   `installMockApi(page, overrides)` once and provides that
   handle (see the comment in `fixtures/test.ts`). Do **not**
   call `installMockApi` a second time inside a test body: it
   returns a new handle the automatic guard never asserts on, so
   its `unmocked` list is invisible at teardown, and passing it
   to `failRoute(..., { handle })` records the pattern on the
   wrong handle — the guard (watching the fixture handle) then
   collects the injected 500 and fails the spec. Passing the
   fixture's original handle to `failRoute` avoids that 500
   failure but still does not make the guard observe the second
   handle's unmocked requests.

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

## Visual baselines (S-69, issue #85)

`screenshots.e2e.ts` captures all 8 views at both viewports in
their settled loaded state (canonical route-mock data, fixed
timestamps, static telemetry stream, animations disabled, caret
hidden) — 16 committed PNGs under
`screenshots.e2e.ts-snapshots/`. No masks; comparison uses
`threshold: 0` (any per-pixel difference counts, unlike
Playwright's default 0.2 YIQ threshold) with a 32-pixel budget
that only covers the 1-4 antialiased border pixels Skia raster
jitter produces between identical runs: a real token or
typography change fails exactly the views whose rendered output
changed.

Screenshots are font-rendering dependent. The S-69 `--font-sans` /
`--font-mono` stacks lead with **Liberation Sans / Liberation Mono**
(installed on the Ubuntu 24.04 CI runner by `playwright
install-deps` and in the Playwright container below), so Linux
fontconfig never substitutes an arbitrary system default and CI
renders identically to the container. Baselines are generated and
verified in the **Playwright 1.66.1 noble container** (Ubuntu
24.04, the CI runner's OS):

```sh
# Build in the foreground, then serve the production build from
# the host and wait until the port answers.
bun run build
bunx vite preview --port 4173 --host 127.0.0.1 &
until curl -fsS http://127.0.0.1:4173/ >/dev/null; do sleep 0.2; done

# update / verify snapshots in the Ubuntu container
docker run --rm --network host --user "$(id -u):$(id -g)" -e HOME=/tmp \
  -v "$PWD:/work:Z" -w /work \
  mcr.microsoft.com/playwright:v1.66.1-noble \
  node node_modules/@playwright/test/cli.js test \
  tests/e2e/specs/screenshots.e2e.ts [--update-snapshots]
```

The container has Node but not Bun, so it cannot run the
`webServer` command (`bun run build`); the wait loop guarantees
Playwright reuses the host preview instead of falling back to
it.

On a non-Ubuntu host the screenshot spec fails against these
baselines (different font packages); run the other specs locally
(`bun run test:e2e -- --grep-invert "visual baseline"`) or run
the whole suite in the container as above. CI runs the suite on
ubuntu-24.04, matching the baselines.

## CI

The `web` job in `.github/workflows/ci.yml` installs Chromium
with OS dependencies (`bunx playwright@1.66.1 install --with-deps
chromium`, pinned to match `@playwright/test`) and runs
`bun run test:e2e` after the build/fallow
steps. `CI=true` makes the webServer build fresh and never reuse
an existing server.
