import type { Page } from "@playwright/test";
import { expect, test } from "../fixtures/test";

/// S-69 (issue #85): per-view visual baselines.
///
/// 10 views × 2 viewports = 20 committed PNGs under
/// `screenshots.e2e.ts-snapshots/`. Every view is captured in its
/// settled loaded state against the canonical route-mock data
/// (fixed timestamps, static telemetry stream) with animations
/// disabled and caret hidden — no masks, `threshold: 0` (any
/// per-pixel difference counts; the default 0.2 YIQ threshold could
/// let a subtle token change pass). `maxDiffPixels: 32` only
/// tolerates the 1-4 antialiased border pixels Skia raster jitter
/// produces between identical runs; any real token or typography
/// change affects far more pixels and fails exactly the views whose
/// rendered output changed.
///
/// Baselines are generated in the Playwright 1.66.1 noble container
/// (Ubuntu 24.04, same fonts/deps as CI) so local Fedora renderings
/// never enter the snapshots. Build in the foreground, start the
/// preview in the background, and wait for its HTTP endpoint
/// before starting Docker (the container has Node but not Bun, so
/// Playwright's own webServer fallback must never be needed):
///
///   bun run build
///   bunx vite preview --port 4173 --host 127.0.0.1 &
///   until curl -fsS http://127.0.0.1:4173/ >/dev/null; do sleep 0.2; done
///   docker run --rm --network host \
///     -v "$PWD:/work:Z" -w /work mcr.microsoft.com/playwright:v1.66.1-noble \
///     node node_modules/@playwright/test/cli.js test \
///     tests/e2e/specs/screenshots.e2e.ts --update-snapshots
///
/// Verify in the same container without --update-snapshots.

interface ViewShot {
  name: string;
  hash: string;
  ready: (page: Page) => Promise<void>;
}

const VIEWS: readonly ViewShot[] = [
  {
    name: "dashboard",
    hash: "/#/dashboard",
    ready: async (page) => {
      await expect(page.getByRole("heading", { name: "Dashboard", exact: true })).toBeVisible();
      await expect(page.getByText("Doctor checks pass")).toBeVisible();
      await expect(page.getByText("12%", { exact: true })).toBeVisible();
      await expect(page.getByRole("heading", { name: "slot-smoke-1" })).toBeVisible();
      await expect(page.getByText(/estimated across 1 Slot\./)).toBeVisible();
      // W2-06: usage panel settled (KPI row + chart table visible).
      await expect(
        page.getByText("Partial data: 2 requests reported no token usage"),
      ).toBeVisible();
      await expect(page.getByText("800")).toBeVisible();
    },
  },
  {
    name: "models",
    hash: "/#/models",
    ready: async (page) => {
      await expect(
        page.getByRole("heading", { name: "Models & Recipes", exact: true }),
      ).toBeVisible();
      await expect(page.getByText("Smoke Recipe")).toBeVisible();
      // Independent downloads query settled (canonical empty state).
      await expect(page.getByText("No downloads yet.")).toBeVisible();
    },
  },
  {
    name: "playground",
    hash: "/#/playground",
    ready: async (page) => {
      await expect(
        page.getByRole("heading", { name: "Endpoint Playground", exact: true }),
      ).toBeVisible();
      await expect(page.getByLabel("Model or Route alias")).toHaveValue("smoke-route");
      await expect(page.getByRole("button", { name: "LLM", exact: true })).toBeVisible();
    },
  },
  {
    name: "runners",
    hash: "/#/runners",
    ready: async (page) => {
      await expect(page.getByRole("heading", { name: "Runners", exact: true })).toBeVisible();
      await expect(page.getByText("runner-smoke")).toBeVisible();
    },
  },
  {
    name: "routes",
    hash: "/#/routes",
    ready: async (page) => {
      await expect(page.getByRole("heading", { name: "Routes & API", exact: true })).toBeVisible();
      await expect(page.getByRole("cell", { name: "smoke-route" }).first()).toBeVisible();
    },
  },
  {
    name: "logs",
    hash: "/#/logs",
    ready: async (page) => {
      await expect(page.getByRole("heading", { name: "Logs", exact: true })).toBeVisible();
      await expect(page.locator("pre")).toContainText("smoke Slot log line");
    },
  },
  {
    name: "chat",
    hash: "/#/chat",
    ready: async (page) => {
      await expect(page.getByRole("heading", { name: "Chat", exact: true })).toBeVisible();
      await expect(page.getByText("Smoke chat").first()).toBeVisible();
      await expect(page.getByPlaceholder("Message via the selected Route…")).toBeVisible();
      // Independent routes/prompts queries and the auto-selected
      // chat's messages query have all settled.
      await expect(page.getByLabel("Route")).toHaveValue("smoke-route");
      await expect(page.getByLabel("System prompt")).toContainText("Smoke prompt");
      await expect(page.getByText("No messages in this chat yet.")).toBeVisible();
    },
  },
  {
    name: "prompts",
    hash: "/#/prompts",
    ready: async (page) => {
      await expect(
        page.getByRole("heading", { name: "Prompt Library", exact: true }),
      ).toBeVisible();
      await expect(page.getByText("Smoke prompt").first()).toBeVisible();
    },
  },
  {
    name: "tunes",
    hash: "/#/tunes",
    ready: async (page) => {
      await expect(page.getByRole("heading", { name: "Tunes", exact: true })).toBeVisible();
      await expect(page.getByText("smoke-tune").first()).toBeVisible();
      await expect(page.getByText(/Seed stamp/)).toBeVisible();
    },
  },
  {
    name: "benchmarks",
    hash: "/#/benchmarks",
    ready: async (page) => {
      await expect(
        page.getByRole("heading", { name: "Benchmark Suite", exact: true }),
      ).toBeVisible();
      await expect(page.getByRole("cell", { name: "smoke-route" })).toBeVisible();
      // Independent routes/runners queries settled (run form and
      // gate-report panel read them separately from benchmarks).
      await expect(page.getByLabel("Benchmark Route")).toHaveValue("smoke-route");
      await expect(page.getByText("No Runner has a populated nightly release yet.")).toBeVisible();
    },
  },
];

for (const view of VIEWS) {
  test(`${view.name} matches its visual baseline`, async ({ page }) => {
    await page.goto(view.hash);
    // Shared shell doctor query settled before any capture.
    await expect(page.getByText("Gateway · checks pass", { exact: true })).toBeVisible();
    await view.ready(page);
    // Screenshot the fixed viewport (not fullPage): a 1440×900 or
    // 390×844 frame per viewport, deterministic by construction.
    // threshold 0: Playwright's default 0.2 per-pixel YIQ threshold
    // could let a subtle token change pass. The 32-pixel budget
    // covers only the measured 1-4 antialiased border pixels that
    // Skia raster jitter produces between identical runs.
    await expect(page).toHaveScreenshot(`${view.name}.png`, {
      animations: "disabled",
      caret: "hide",
      fullPage: false,
      threshold: 0,
      maxDiffPixels: 32,
    });
  });
}
