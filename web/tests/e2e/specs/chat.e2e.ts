import { SMOKE_REPLY, SMOKE_USER_TEXT } from "../fixtures/mockApi";
import { expect, test } from "../fixtures/test";

test("chat happy path: user bubble and streamed Route reply render", async ({ page }) => {
  await page.goto("/");
  // S-22: the Chat nav entry is a hash link (role=link).
  await page.getByRole("link", { name: "Chat", exact: true }).filter({ visible: true }).click();
  await expect(page.getByRole("heading", { name: "Chat", exact: true })).toBeVisible();

  // The canned chat auto-selects; its (empty) history must load
  // before Send enables — that readiness gate is part of the flow.
  await expect(page.getByText("Smoke chat")).toBeVisible();
  await expect(page.getByText("No messages in this chat yet.")).toBeVisible();
  // S-72: an empty chat shows Prompt Library starter cards.
  await expect(page.getByRole("button", { name: /Smoke prompt/ })).toBeVisible();

  const box = page.getByPlaceholder("Message via the selected Route…");
  await expect(box).toBeEnabled();
  await box.fill(SMOKE_USER_TEXT);
  await page.getByRole("button", { name: "Send", exact: true }).click();

  await expect(page.getByText(SMOKE_USER_TEXT)).toBeVisible();
  await expect(page.getByText(SMOKE_REPLY)).toBeVisible();
  await expect(box).toHaveValue("");
  // Empty draft disables Send again; typing re-enables it.
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeDisabled();
  await box.fill("Follow up from the smoke spec");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeEnabled();
});

test("starter card fills composer and focuses it without sending", async ({ page }) => {
  await page.goto("/#/chat");
  await expect(page.getByRole("heading", { name: "Chat", exact: true })).toBeVisible();
  await expect(page.getByText("No messages in this chat yet.")).toBeVisible();
  const box = page.getByPlaceholder("Message via the selected Route…");
  await expect(box).toHaveValue("");

  await page.getByRole("button", { name: /Smoke prompt/ }).click();

  // Fills the Prompt Library body and focuses the composer.
  await expect(box).toHaveValue("Answer briefly.");
  await expect(box).toBeFocused();
  // Never auto-sends: the chat stays empty and Send is now enabled.
  await expect(page.getByText("No messages in this chat yet.")).toBeVisible();
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeEnabled();
});
