import { failRoute } from "../fixtures/mockApi";
import { expect, test } from "../fixtures/test";

test("doctor 500 shows QueryError and navigation still works", async ({ page }) => {
  // Registered after the fixture's installMockApi, so this stub wins.
  await failRoute(page, "**/api/v1/doctor", {
    status: 500,
    message: "Smoke doctor failure",
  });

  await page.goto("/");
  await expect(page.getByRole("heading", { name: "Dashboard", exact: true })).toBeVisible();
  await expect(page.getByText("Smoke doctor failure")).toBeVisible();
  await expect(page.getByRole("button", { name: "Retry", exact: true })).toBeVisible();

  // S-22: the Logs nav entry is a hash link (role=link).
  await page.getByRole("link", { name: "Logs", exact: true }).filter({ visible: true }).click();
  await expect(page.getByRole("heading", { name: "Logs", exact: true })).toBeVisible();
  await expect(page.getByText("smoke Slot log line")).toBeVisible();
});
