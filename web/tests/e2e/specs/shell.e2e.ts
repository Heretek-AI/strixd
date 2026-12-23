import type { Page } from "@playwright/test";
import { expect, test } from "../fixtures/test";
import { expectNoSidewaysScroll } from "../helpers/viewports";

const NAV_LABELS = [
  "Dashboard",
  "Models & Recipes",
  "Runners",
  "Routes & API",
  "Logs",
  "Chat",
  "Prompts",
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
  await expect(page.getByText("slot-smoke-1")).toBeVisible();
  // Telemetry panel fed by the mocked telemetry stream (12% GPU busy).
  await expect(page.getByRole("heading", { name: "Telemetry", exact: true })).toBeVisible();
  await expect(page.getByText("12%", { exact: true })).toBeVisible();

  for (const label of NAV_LABELS) {
    await expect(visibleNavLink(page, label)).toHaveCount(1);
  }
  await expectNoSidewaysScroll(page);

  await visibleNavLink(page, "Models & Recipes").click();
  await expect(page.getByRole("heading", { name: "Models & Recipes", exact: true })).toBeVisible();
  await expect(page.getByText("Smoke Recipe")).toBeVisible();

  await visibleNavLink(page, "Runners").click();
  await expect(page.getByRole("heading", { name: "Runners", exact: true })).toBeVisible();
  await expect(page.getByText("runner-smoke")).toBeVisible();

  await visibleNavLink(page, "Routes & API").click();
  await expect(page.getByRole("heading", { name: "Routes & API", exact: true })).toBeVisible();
  await expect(page.getByRole("cell", { name: "smoke-route" }).first()).toBeVisible();

  await visibleNavLink(page, "Logs").click();
  await expect(page.getByRole("heading", { name: "Logs", exact: true })).toBeVisible();
  await expect(page.getByText("smoke Slot log line")).toBeVisible();

  await visibleNavLink(page, "Chat").click();
  await expect(page.getByRole("heading", { name: "Chat", exact: true })).toBeVisible();
  await expect(page.getByText("Smoke chat")).toBeVisible();

  await visibleNavLink(page, "Prompts").click();
  await expect(page.getByRole("heading", { name: "Prompt Library", exact: true })).toBeVisible();
  await expect(page.getByText("Smoke prompt")).toBeVisible();

  await visibleNavLink(page, "Benchmarks").click();
  await expect(page.getByRole("heading", { name: "Benchmark Suite", exact: true })).toBeVisible();

  await expectNoSidewaysScroll(page);
});
