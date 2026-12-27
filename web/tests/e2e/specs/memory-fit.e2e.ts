import { expect, test } from "../fixtures/test";

// PB-02 (#199): the dashboard uses the gateway memory snapshot (real
// effective ceiling, not an "unavailable" explainer), and ModelsView
// renders plain-English fit guidance from the existing fit endpoint.
test("dashboard memory budget uses the gateway memory snapshot", async ({ page }) => {
  await page.goto("/");
  const budget = page.getByLabel("Memory Budget", { exact: true });
  await expect(budget).toBeVisible();
  await expect(budget.getByText(/8\.0 GiB estimated across 1 Slot/)).toBeVisible();
  await expect(
    budget.getByText(
      /Memory ceiling: 96\.0 GiB effective \(110\.0 GiB configured, 8\.0 GiB reserve\).*12\.0 GiB live used.*84\.0 GiB free/,
    ),
  ).toBeVisible();
  const bar = budget.locator('[role="img"]');
  await expect(bar).toHaveAttribute("aria-label", /effective ceiling 96\.0 GiB/);
  await expect(
    budget.getByText(/does not expose the configured Memory Budget ceiling/),
  ).toHaveCount(0);
});

test("models view renders fit sentences and can hide recipes that do not fit", async ({ page }) => {
  await page.goto("/#/models");
  await expect(page.getByRole("heading", { name: "Models & Recipes", exact: true })).toBeVisible();
  await expect(page.getByText("Smoke Recipe")).toBeVisible();
  await expect(
    page.getByText(/Fits in the current memory budget — 54\.0 GiB free\./),
  ).toBeVisible();
  const toggle = page.getByLabel(/Only show recipes that fit this host/);
  await expect(toggle).toBeChecked();
  await expect(page.getByText(/Only show recipes that fit this host \(1 of 1\)/)).toBeVisible();
});
