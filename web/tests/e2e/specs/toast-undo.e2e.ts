import { expect, test } from "../fixtures/test";
import { openNavView } from "../helpers/nav";

/// W2-10 (issue #166): destructive deletes are deferred behind
/// an Undo toast. Confirming a delete hides the row and shows
/// the toast WITHOUT calling DELETE; Undo restores the row
/// (still no DELETE); dismissing the toast commits the DELETE
/// exactly once.

test("prompt delete: toast shows, Undo restores, no DELETE fires", async ({ page, mockApi }) => {
  await page.goto("/");
  await openNavView(page, "Prompts");
  const card = page.locator("article", { hasText: "Smoke prompt" });
  await expect(card).toBeVisible();

  await card.getByRole("button", { name: "Delete", exact: true }).click();
  await page.getByRole("button", { name: "Delete prompt Smoke prompt?", exact: true }).click();

  // Row gone optimistically, toast announced, DELETE deferred.
  await expect(page.locator("article", { hasText: "Smoke prompt" })).toHaveCount(0);
  await expect(page.getByText('Deleted prompt "Smoke prompt"')).toBeVisible();
  expect(mockApi.deletedPromptIds).toEqual([]);

  await page.getByRole("button", { name: "Undo", exact: true }).click();
  await expect(page.locator("article", { hasText: "Smoke prompt" })).toBeVisible();
  expect(mockApi.deletedPromptIds).toEqual([]);
  // Undo settles the toast: the button is gone, a second
  // activation is impossible (store-level once-guard is covered
  // by the DOM tests).
  await expect(page.getByRole("button", { name: "Undo", exact: true })).toHaveCount(0);
});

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

test("chat delete: Undo restores the chat and its selection", async ({ page, mockApi }) => {
  await page.goto("/");
  await openNavView(page, "Chat");
  await expect(page.getByText("Smoke chat")).toBeVisible();

  await page.getByRole("button", { name: "Delete", exact: true }).click();
  await page.getByRole("button", { name: "Delete chat Smoke chat?", exact: true }).click();

  await expect(page.getByText('Deleted chat "Smoke chat"')).toBeVisible();
  expect(mockApi.deletedChatIds).toEqual([]);

  await page.getByRole("button", { name: "Undo", exact: true }).click();
  await expect(page.getByText("Smoke chat")).toBeVisible();
  expect(mockApi.deletedChatIds).toEqual([]);
});
