import { defineConfig, devices } from "@playwright/test";
import { VIEWPORTS } from "./tests/e2e/helpers/viewports";

// S-21 Playwright smoke harness (issue #46).
//
// Chromium-only, route-mocks only: every gateway request is stubbed
// at the network layer (see tests/e2e/fixtures/mockApi.ts); there is
// no in-page application mock layer. The suite serves the PRODUCTION
// build via `vite preview` so specs exercise the shipped artefact,
// not the dev server (rationale in tests/e2e/README.md).
//
// Flake policy: workers 1, fullyParallel false, retries 0 — a flake
// must fail loudly rather than be hidden by a retry.
export default defineConfig({
  testDir: "./tests/e2e/specs",
  // `*.e2e.ts`, not Playwright's default `*.spec.ts`: `bun test`
  // discovers `*.spec.*` files and would try to run these specs as
  // unit tests (see tests/e2e/README.md).
  testMatch: "**/*.e2e.ts",
  fullyParallel: false,
  workers: 1,
  retries: 0,
  reporter: [["list"], ["html", { open: "never" }]],
  use: {
    baseURL: "http://127.0.0.1:4173",
    screenshot: "only-on-failure",
    trace: "retain-on-failure",
    video: "off",
  },
  projects: [
    {
      name: "chromium-1440",
      use: { ...devices["Desktop Chrome"], viewport: VIEWPORTS.desktop },
    },
    {
      name: "chromium-390",
      use: { ...devices["Desktop Chrome"], viewport: VIEWPORTS.mobile },
    },
  ],
  webServer: {
    command: "bun run build && bunx vite preview --port 4173 --host 127.0.0.1",
    url: "http://127.0.0.1:4173",
    // Never reuse a stale local server in CI; locally, reuse speeds
    // up re-runs (kill any server on 4173 for a guaranteed fresh build).
    reuseExistingServer: !process.env.CI,
    timeout: 120_000,
  },
});
