import { expect, test } from "../fixtures/test";

// S-22 hash routing (issue #47): cold deep-links, unknown-view
// cleanup, refresh/back/forward persistence, and the Prompts ->
// Chat `?prompt=` handoff — it survives a refresh before sending
// (the param is not stripped on apply) and is consumed by a
// replaceState to `#/chat/<id>` when a chat is created.

test("cold deep-link lands on the hashed view", async ({ page }) => {
  await page.goto("/#/logs");
  await expect(page.getByRole("heading", { name: "Logs", exact: true })).toBeVisible();
  await expect(page.getByText("smoke Slot log line")).toBeVisible();
});

test("cold deep-link to a chat id lands on Chat", async ({ page }) => {
  await page.goto("/#/chat/chat-smoke-1");
  await expect(page.getByRole("heading", { name: "Chat", exact: true })).toBeVisible();
  await expect(page.getByText("Smoke chat")).toBeVisible();
});

test("unknown hash view falls back to Dashboard with a cleaned URL", async ({ page }) => {
  await page.goto("/#/bogus-view");
  await expect(page.getByRole("heading", { name: "Dashboard", exact: true })).toBeVisible();
  await expect(page).toHaveURL(/#\/dashboard$/);
});

test("refresh preserves the hashed view; back/forward follow the hash", async ({ page }) => {
  await page.goto("/#/chat");
  await expect(page.getByRole("heading", { name: "Chat", exact: true })).toBeVisible();
  await page.reload();
  await expect(page.getByRole("heading", { name: "Chat", exact: true })).toBeVisible();

  await page.getByRole("link", { name: "Logs", exact: true }).filter({ visible: true }).click();
  await expect(page.getByRole("heading", { name: "Logs", exact: true })).toBeVisible();
  await page.goBack();
  await expect(page.getByRole("heading", { name: "Chat", exact: true })).toBeVisible();
  await page.goForward();
  await expect(page.getByRole("heading", { name: "Logs", exact: true })).toBeVisible();
});

test("prompt handoff survives refresh pre-send and is consumed on chat create", async ({
  page,
}) => {
  await page.goto("/#/prompts");
  await expect(page.getByRole("heading", { name: "Prompt Library", exact: true })).toBeVisible();
  await page.getByRole("link", { name: "Use in Chat", exact: true }).click();

  await expect(page).toHaveURL(/#\/chat\?prompt=prompt-smoke-1$/);
  await expect(page.getByRole("heading", { name: "Chat", exact: true })).toBeVisible();
  await expect(page.getByLabel("System prompt")).toHaveValue("prompt-smoke-1");

  // Refresh before sending: `?prompt=` is still in the URL, so the
  // prompt is fetched and applied again.
  await page.reload();
  await expect(page.getByLabel("System prompt")).toHaveValue("prompt-smoke-1");

  // Creating a chat consumes the param: the route is replaced with
  // `#/chat/<id>` (mock create answers chat-created-1) and the
  // applied prompt selection survives (ChatView does not remount).
  await page.getByRole("button", { name: "New chat", exact: true }).click();
  await expect(page).toHaveURL(/#\/chat\/chat-created-1$/);
  await expect(page.getByLabel("System prompt")).toHaveValue("prompt-smoke-1");
});
