import type { Page } from "@playwright/test";
import { expect, test } from "../fixtures/test";

/// S-69 (issue #85): per-view visual baselines.
///
/// 8 views × 2 viewports = 16 committed PNGs under
/// `screenshots.e2e.ts-snapshots/`. Every view is captured in its
/// settled loaded state against the canonical route-mock data
/// (fixed timestamps, static telemetry stream) with animations
/// disabled and caret hidden — no masks, no threshold loosening:
/// a token change fails exactly the views whose rendered output
/// changed.
///
/// Baselines are generated in the Playwright 1.66.1 noble container
/// (Ubuntu 24.04, same fonts/deps as CI) so local Fedora renderings
/// never enter the snapshots:
///
///   bun run build && bunx vite preview --port 4173 --host 127.0.0.1 &
///   docker run --rm --network host \
///     -v "$PWD:/work" -w /work mcr.microsoft.com/playwright:v1.66.1-noble \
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
    name: "benchmarks",
    hash: "/#/benchmarks",
    ready: async (page) => {
      await expect(
        page.getByRole("heading", { name: "Benchmark Suite", exact: true }),
      ).toBeVisible();
      await expect(page.getByRole("cell", { name: "smoke-route" })).toBeVisible();
    },
  },
];

for (const view of VIEWS) {
  test(`${view.name} matches its visual baseline`, async ({ page }) => {
    await page.goto(view.hash);
    await view.ready(page);
    // Screenshot the fixed viewport (not fullPage): a 1440×900 or
    // 390×844 frame per viewport, deterministic by construction.
    await expect(page).toHaveScreenshot(`${view.name}.png`, {
      animations: "disabled",
      caret: "hide",
      fullPage: false,
    });
  });
}
