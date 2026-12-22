import { expect, test } from "../fixtures/test";

// Guard proof (acceptance): a deliberate console error must be
// captured by the auto-guard collector. This spec disables the
// fixture's auto-assert and asserts on the collection itself, so
// the suite stays green while proving the wiring: in every other
// spec the same collection is asserted empty at teardown.
test("guard collector captures a deliberate console error", async ({ page, guard }) => {
  guard.disableAutoAssert();

  await page.goto("/");
  await expect(page.getByRole("heading", { name: "Dashboard", exact: true })).toBeVisible();

  // String form so the app lint rule against console use in test
  // code is not triggered by the deliberate trip itself.
  await page.evaluate("console.error('deliberate smoke guard trip')");
  await expect.poll(() => guard.consoleErrors).toContain("deliberate smoke guard trip");
});
