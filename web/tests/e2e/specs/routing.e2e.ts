import { expect, test } from "../fixtures/test";

// S-22 hash routing (issue #47): cold deep-links, unknown-view
// cleanup, refresh/back/forward persistence. #255 pruned Chat and
// Prompt Library, so their hashes are now unknown views and fall
// back to Dashboard like any other removed route.

test("cold deep-link lands on the hashed view", async ({ page }) => {
  await page.goto("/#/logs");
  await expect(page.getByRole("heading", { name: "Logs", exact: true })).toBeVisible();
  await expect(page.getByText("smoke Slot log line")).toBeVisible();
});

test("cold deep-link with an id segment lands on the hashed view", async ({ page }) => {
  await page.goto("/#/logs/slot-smoke-1");
  await expect(page.getByRole("heading", { name: "Logs", exact: true })).toBeVisible();
  await expect(page.getByText("smoke Slot log line")).toBeVisible();
});

test("unknown hash view falls back to Dashboard with a cleaned URL", async ({ page }) => {
  await page.goto("/#/bogus-view");
  await expect(page.getByRole("heading", { name: "Dashboard", exact: true })).toBeVisible();
  await expect(page).toHaveURL(/#\/dashboard$/);
});

test("pruned chat and prompt hashes fall back to Dashboard with a cleaned URL", async ({
  page,
}) => {
  for (const removed of ["/#/chat", "/#/chat/chat-smoke-1", "/#/prompts"]) {
    await page.goto(removed);
    await expect(page.getByRole("heading", { name: "Dashboard", exact: true })).toBeVisible();
    await expect(page).toHaveURL(/#\/dashboard$/);
  }
});

test("refresh preserves the hashed view; back/forward follow the hash", async ({ page }) => {
  await page.goto("/#/playground");
  await expect(
    page.getByRole("heading", { name: "Endpoint Playground", exact: true }),
  ).toBeVisible();
  await page.reload();
  await expect(
    page.getByRole("heading", { name: "Endpoint Playground", exact: true }),
  ).toBeVisible();

  await page.getByRole("link", { name: "Logs", exact: true }).filter({ visible: true }).click();
  await expect(page.getByRole("heading", { name: "Logs", exact: true })).toBeVisible();
  await page.goBack();
  await expect(
    page.getByRole("heading", { name: "Endpoint Playground", exact: true }),
  ).toBeVisible();
  await page.goForward();
  await expect(page.getByRole("heading", { name: "Logs", exact: true })).toBeVisible();
});
