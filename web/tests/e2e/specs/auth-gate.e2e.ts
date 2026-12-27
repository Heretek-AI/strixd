import type { Request } from "@playwright/test";
import { failRoute, installMockApi } from "../fixtures/mockApi";
import { test as baseTest, expect } from "../fixtures/test";

// PB-01 (#199): one first-class bearer-token gate for a LAN/Tailnet
// bind, with a single global 401 handler. Each spec overrides the
// shared mock API because installMockApi must be called once with the
// auth-status override (see fixtures/test.ts README note).
const VALID_TOKEN = "strixd-valid-token";

function authFromRequest(request: Request) {
  const { authorization = "" } = request.headers();
  const valid = authorization === `Bearer ${VALID_TOKEN}`;
  return {
    bind_loopback: false,
    auth_required: true,
    presented_tier: valid ? "ui_token" : "unauthenticated",
  };
}

const test = baseTest.extend({
  mockApi: async ({ page }, use) => {
    const handle = await installMockApi(page, { authStatus: authFromRequest });
    await use(handle);
  },
});

test("unauthenticated Tailnet load shows one auth gate, then Dashboard after sign-in", async ({
  page,
}) => {
  await page.goto("/");
  await expect(page.getByRole("heading", { name: "Authenticate", exact: true })).toBeVisible();
  await expect(page.getByRole("heading", { name: "Dashboard", exact: true })).toHaveCount(0);

  await page.getByLabel("Bearer token").fill(VALID_TOKEN);
  await page.getByRole("button", { name: "Sign in", exact: true }).click();

  await expect(page.getByRole("heading", { name: "Dashboard", exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Change token" })).toContainText("Signed in");
  expect(await page.evaluate(() => localStorage.getItem("strixd-token"))).toBe(`v1:${VALID_TOKEN}`);
});

test("invalid token shows inline error and keeps the gate open without storing it", async ({
  page,
}) => {
  await page.goto("/");
  await expect(page.getByRole("heading", { name: "Authenticate", exact: true })).toBeVisible();
  await page.getByLabel("Bearer token").fill("wrong-token");
  await page.getByRole("button", { name: "Sign in", exact: true }).click();

  await expect(page.getByRole("alert")).toContainText("Token rejected by the gateway");
  await expect(page.getByRole("heading", { name: "Authenticate", exact: true })).toBeVisible();
  expect(await page.evaluate(() => localStorage.getItem("strixd-token"))).toBeNull();
  expect(await page.evaluate(() => sessionStorage.getItem("strixd-token"))).toBeNull();
});

test("session-only sign-in uses sessionStorage and keeps the token out of localStorage", async ({
  page,
}) => {
  await page.goto("/");
  await expect(page.getByRole("heading", { name: "Authenticate", exact: true })).toBeVisible();
  await page.getByLabel("Bearer token").fill(VALID_TOKEN);
  await page.getByLabel(/Remember this browser/).uncheck();
  await page.getByRole("button", { name: "Sign in", exact: true }).click();

  await expect(page.getByRole("heading", { name: "Dashboard", exact: true })).toBeVisible();
  expect(await page.evaluate(() => sessionStorage.getItem("strixd-token"))).toBe(
    `v1:${VALID_TOKEN}`,
  );
  expect(await page.evaluate(() => localStorage.getItem("strixd-token"))).toBeNull();
});

test("a live 401 opens the single gate instead of per-query errors, and retry recovers", async ({
  page,
  mockApi,
  guard,
}) => {
  // The deliberate 401 is an expected browser console resource error;
  // assert the remaining guard invariants explicitly below.
  guard.disableAutoAssert();
  await page.addInitScript((token) => {
    localStorage.setItem("strixd-token", token);
  }, VALID_TOKEN);
  // Make the first slots reads 401 after auth status already said the
  // stored token was valid; the global handler must surface one gate
  // (expired) rather than a page of QueryErrors.
  await failRoute(page, "**/api/v1/slots", { status: 401, handle: mockApi });
  await page.goto("/");

  await expect(page.getByRole("heading", { name: "Authenticate", exact: true })).toBeVisible();
  await expect(page.getByText(/rejected or expired/)).toBeVisible();
  await page.unroute("**/api/v1/slots");
  await page.getByLabel("Bearer token").fill(VALID_TOKEN);
  await page.getByRole("button", { name: "Sign in", exact: true }).click();
  await expect(page.getByRole("heading", { name: "Dashboard", exact: true })).toBeVisible();
  expect(guard.pageErrors).toEqual([]);
  expect(guard.offOriginRequests).toEqual([]);
  expect(mockApi.unmocked).toEqual([]);
  expect(guard.consoleErrors.every((message) => message.includes("401"))).toBe(true);
});
