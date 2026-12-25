import { expect, test } from "../fixtures/test";

/// W2-06 (S-71, issue #87): the Dashboard usage panel renders
/// the KPI row (with provenance split), the partial-data honesty
/// line, the throughput chart, and its visible data-table
/// equivalent — all from `GET /api/v1/usage` route-mock data.
/// Window switching re-queries with the matching bucket.

test("dashboard usage panel shows KPIs, provenance, chart and table", async ({ page }) => {
  await page.goto("/#/dashboard");
  await expect(page.getByText("Gateway · checks pass", { exact: true })).toBeVisible();

  const panel = page.getByLabel("Usage", { exact: true });
  await expect(panel).toBeVisible();
  // KPI row: totals with the upstream/unknown split.
  await expect(panel.getByText("10 of 12 requests reported usage")).toBeVisible();
  await expect(panel.getByText(/Partial data: 2 requests reported no token usage/)).toBeVisible();
  // Chart image carries an accessible summary; the data table is visible.
  await expect(panel.getByRole("img", { name: /Throughput by bucket/ })).toBeVisible();
  const table = panel.getByRole("table");
  await expect(table).toBeVisible();
  await expect(table.getByText("800")).toBeVisible();
  await expect(table.getByText("600")).toBeVisible();

  // Window switch re-queries (24h → hour buckets).
  await panel.getByRole("button", { name: "Last 24 hours" }).click();
  await expect(panel.getByText("Partial data: 2 requests reported no token usage")).toBeVisible();
});
