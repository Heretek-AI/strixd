import { expect, test } from "../fixtures/test";

/// W2-09 (S-62, issue #78): the Tunes view lists shipped tunes
/// with their edit stamps, opens the editor seeded from the
/// active document, and Save stays disabled until the draft
/// actually diverges from the baseline.

test("tunes view lists snapshots and dirty-gates the editor", async ({ page }) => {
  await page.goto("/#/tunes");
  await expect(page.getByText("Gateway · checks pass", { exact: true })).toBeVisible();

  await expect(page.getByRole("heading", { name: "Tunes", exact: true })).toBeVisible();
  const card = page.getByLabel("Tune smoke-tune", { exact: true });
  await expect(card).toBeVisible();
  await expect(card.getByText(/Seed stamp/)).toBeVisible();
  await expect(card.getByText("Context 32768")).toBeVisible();

  await card.getByRole("button", { name: "Edit", exact: true }).click();
  const save = card.getByRole("button", { name: "Save tune" });
  await expect(save).toBeDisabled();

  // Toggling Vision dirties the draft and enables Save.
  await card.getByLabel("Vision").check();
  await expect(save).toBeEnabled();
});
