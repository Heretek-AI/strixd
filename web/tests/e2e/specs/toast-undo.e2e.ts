import { expect, test } from "../fixtures/test";
import { openNavView } from "../helpers/nav";

/// W2-10 (issue #166): destructive deletes are deferred behind
/// an Undo toast. Confirming a delete hides the row and shows
/// the toast WITHOUT calling DELETE; Undo restores the row
/// (still no DELETE); dismissing the toast commits the DELETE
/// exactly once.

test("benchmark delete: Dismiss commits the deferred DELETE", async ({ page, mockApi }) => {
  await page.goto("/");
  await openNavView(page, "Benchmarks");
  const section = page.getByLabel("Benchmark Suite", { exact: true });
  await expect(section.locator("tbody tr")).toHaveCount(1);

  await section.getByRole("button", { name: "Delete", exact: true }).click();
  await page
    .getByRole("button", { name: "Delete benchmark benchmark-smoke-1?", exact: true })
    .click();

  await expect(section.locator("tbody tr")).toHaveCount(0);
  await expect(page.getByText(/Deleted benchmark llama\.cpp run/)).toBeVisible();
  expect(mockApi.deletedBenchmarkIds).toEqual([]);

  await page.getByRole("button", { name: /Dismiss notification/ }).click();
  await expect
    .poll(() => mockApi.deletedBenchmarkIds, { timeout: 10_000 })
    .toEqual(["benchmark-smoke-1"]);
  await expect(section.locator("tbody tr")).toHaveCount(0);
});

test("API key delete: Undo restores the row, no DELETE fires", async ({ page, mockApi }) => {
  await page.goto("/");
  await openNavView(page, "Routes & API");
  const row = page.locator("tr", { hasText: "smoke-fingerprint" });
  await expect(row).toBeVisible();

  await row.getByRole("button", { name: "Delete", exact: true }).click();
  await page.getByRole("button", { name: "Delete API key smoke key?", exact: true }).click();

  await expect(page.locator("tr", { hasText: "smoke-fingerprint" })).toHaveCount(0);
  await expect(page.getByText('Deleted API key "smoke key"')).toBeVisible();
  expect(mockApi.deletedKeyIds).toEqual([]);

  await page.getByRole("button", { name: "Undo", exact: true }).click();
  await expect(page.locator("tr", { hasText: "smoke-fingerprint" })).toBeVisible();
  expect(mockApi.deletedKeyIds).toEqual([]);
});
