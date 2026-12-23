import { expect, test } from "../fixtures/test";
import { assertGuardClean } from "../helpers/guard";

// Guard proof (acceptance): a deliberate console error must be
// captured by the auto-guard collector AND fail a spec (issue #46).
// This spec disables the fixture's auto-assert at teardown and
// asserts on the collection itself, so the suite stays green while
// proving the wiring. It also runs the negative control inline:
// calling the teardown assertion on the tripped collection must
// throw — if `assertGuardClean` ever became a no-op, this spec
// would fail. (Unit tests in helpers/guard.test.ts cover the same
// enforcement outside the browser.)
test("guard collector captures a deliberate console error and the assertion fails", async ({
  page,
  guard,
}) => {
  guard.disableAutoAssert();

  await page.goto("/");
  await expect(page.getByRole("heading", { name: "Dashboard", exact: true })).toBeVisible();

  // String form so the app lint rule against console use in test
  // code is not triggered by the deliberate trip itself.
  await page.evaluate("console.error('deliberate smoke guard trip')");
  await expect.poll(() => guard.consoleErrors).toContain("deliberate smoke guard trip");
  // Negative control: with auto-assert enabled the teardown would
  // call exactly this and fail the spec.
  expect(() => assertGuardClean(guard, [])).toThrow();
});

// Regression (CodeRabbit PR #115): an unmatched `/v1/` request must
// be intercepted by the mock layer — recorded in `unmocked` and
// answered locally with 404 — never escaped to the `vite preview`
// `/v1` proxy. Pre-fix, `GET /v1/models` matched no stub (only
// `**/v1/chat/completions` and the `/api/v1/**` catch-all existed),
// so it reached the proxy (500 with no gateway) with `unmocked`
// empty, and this test fails on the status and the empty list.
test("unmatched /v1/ request is recorded, answered locally, and trips the guard", async ({
  page,
  guard,
  mockApi,
}) => {
  guard.disableAutoAssert();

  await page.goto("/");
  await expect(page.getByRole("heading", { name: "Dashboard", exact: true })).toBeVisible();

  const status = await page.evaluate(async () => {
    const response = await fetch("/v1/models");
    return response.status;
  });
  expect(status).toBe(404);
  await expect.poll(() => mockApi.unmocked).toContain("GET /v1/models");
  // Negative control: the teardown assertion must fail on this
  // collection (unmocked list, and the 404 resource report).
  expect(() => assertGuardClean(guard, mockApi.unmocked)).toThrow();
});
