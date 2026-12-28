import type { Page } from "@playwright/test";
import { expect, test } from "../fixtures/test";
import { isPhoneViewport, openNavView } from "../helpers/nav";
import { expectNoSidewaysScroll } from "../helpers/viewports";

const NAV_LABELS = [
  "Dashboard",
  "Models & Recipes",
  "Playground",
  "Runners",
  "Routes & API",
  "Tunes",
  "Logs",
  "Benchmarks",
] as const;

// S-22: nav entries are hash links (role=link), not buttons.
function visibleNavLink(page: Page, label: string) {
  return page.getByRole("link", { name: label, exact: true }).filter({ visible: true });
}

test("dashboard shell renders and every nav view opens", async ({ page }) => {
  await page.goto("/");

  await expect(page.getByRole("heading", { name: "Dashboard", exact: true })).toBeVisible();
  await expect(page.getByText("Doctor checks pass")).toBeVisible();
  await expect(page.getByRole("region", { name: "Memory Budget" })).toBeVisible();
  await expect(page.getByText(/estimated across 1 Slot\./)).toBeVisible();
  await expect(page.getByRole("heading", { name: "Slots", exact: true })).toBeVisible();
  await expect(page.getByRole("heading", { name: "slot-smoke-1" })).toBeVisible();
  // Telemetry panel fed by the mocked telemetry stream (12% GPU busy).
  await expect(page.getByRole("heading", { name: "Telemetry", exact: true })).toBeVisible();
  await expect(page.getByText("12%", { exact: true })).toBeVisible();

  if (isPhoneViewport(page)) {
    // Phone bar (S-52): four short primary links + More; the
    // remaining areas live in the closed drawer.
    for (const short of ["Dashboard", "Models", "Playground", "Logs"]) {
      await expect(visibleNavLink(page, short)).toHaveCount(1);
    }
    await expect(page.getByRole("button", { name: "More" })).toBeVisible();
  } else {
    for (const label of NAV_LABELS) {
      await expect(visibleNavLink(page, label)).toHaveCount(1);
    }
  }
  // #255: pruned Chat / Prompt Library entries are gone from the nav.
  for (const removed of ["Chat", "Prompts", "Prompt Library"]) {
    await expect(visibleNavLink(page, removed)).toHaveCount(0);
  }
  await expectNoSidewaysScroll(page);

  await openNavView(page, "Models & Recipes");
  await expect(page.getByRole("heading", { name: "Models & Recipes", exact: true })).toBeVisible();
  await expect(page.getByText("Smoke Recipe")).toBeVisible();

  await openNavView(page, "Playground");
  await expect(
    page.getByRole("heading", { name: "Endpoint Playground", exact: true }),
  ).toBeVisible();
  await expect(page.getByLabel("Model or Route alias")).toHaveValue("smoke-route");
  for (const modality of ["LLM", "Embedding", "Reranking", "TTS", "ASR", "Decision", "Image"]) {
    await expect(page.getByRole("button", { name: modality, exact: true })).toBeVisible();
  }

  await openNavView(page, "Runners");
  await expect(page.getByRole("heading", { name: "Runners", exact: true })).toBeVisible();
  await expect(page.getByText("runner-smoke")).toBeVisible();

  await openNavView(page, "Routes & API");
  await expect(page.getByRole("heading", { name: "Routes & API", exact: true })).toBeVisible();
  await expect(page.getByRole("cell", { name: "smoke-route" }).first()).toBeVisible();

  await openNavView(page, "Tunes");
  await expect(page.getByRole("heading", { name: "Tunes", exact: true })).toBeVisible();

  await openNavView(page, "Logs");
  await expect(page.getByRole("heading", { name: "Logs", exact: true })).toBeVisible();
  await expect(page.getByText("smoke Slot log line")).toBeVisible();

  await openNavView(page, "Benchmarks");
  await expect(page.getByRole("heading", { name: "Benchmark Suite", exact: true })).toBeVisible();

  await expectNoSidewaysScroll(page);
});
