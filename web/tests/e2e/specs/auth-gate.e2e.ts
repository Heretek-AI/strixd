import type { Request } from "@playwright/test";
import { failRoute, installMockApi } from "../fixtures/mockApi";
import { test as baseTest, expect } from "../fixtures/test";

// PB-01 (#199): one first-class bearer-token gate for a LAN/Tailnet
// bind, with a single global 401 handler. Each spec overrides the
// shared mock API because installMockApi must be called once with the
// auth-status override (see fixtures/test.ts README note).
const VALID_TOKEN = "strixd-valid-token";
const INFERENCE_KEY = "strixd-inference-key";

function authFromRequest(request: Request) {
  const { authorization = "" } = request.headers();
  if (authorization === `Bearer ${VALID_TOKEN}`) {
    return {
      bind_loopback: false,
      auth_required: true,
      presented_tier: "ui_token",
    };
  }
  if (authorization === `Bearer ${INFERENCE_KEY}`) {
    return {
      bind_loopback: false,
      auth_required: true,
      presented_tier: "api_key",
    };
  }
  return {
    bind_loopback: false,
    auth_required: true,
    presented_tier: "unauthenticated",
  };
}

const test = baseTest.extend({
  mockApi: async ({ page }, use) => {
    const handle = await installMockApi(page, { authStatus: authFromRequest });
    await use(handle);
  },
});

test("unauthenticated Tailnet load shows one clean auth gate, then Dashboard after sign-in", async ({
  page,
}) => {
  const requests: string[] = [];
  page.on("request", (request) => {
    requests.push(new URL(request.url()).pathname);
  });
  await page.goto("/");
  await expect(page.getByRole("heading", { name: "Authenticate", exact: true })).toBeVisible();
  await expect(page.getByRole("heading", { name: "Dashboard", exact: true })).toHaveCount(0);
  // #254: a first load with no stored token must not claim the token
  // was rejected/expired, and must not fire an unauthenticated doctor
  // 401 before the gate.
  await expect(page.getByText(/rejected or expired/)).toHaveCount(0);
  await expect(page.getByRole("alert")).toHaveCount(0);
  expect(requests).not.toContain("/api/v1/doctor");

  await page.getByLabel("Bearer token").fill(VALID_TOKEN);
  await page.getByRole("button", { name: "Sign in", exact: true }).click();

  await expect(page.getByRole("heading", { name: "Dashboard", exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Change token" })).toContainText("Signed in");
  expect(await page.evaluate(() => localStorage.getItem("strixd-token"))).toBe(`v1:${VALID_TOKEN}`);
  expect(requests).toContain("/api/v1/doctor");
});

test("an inference-scoped API key is rejected with scope guidance before unlocking", async ({
  page,
}) => {
  await page.goto("/");
  await expect(page.getByRole("heading", { name: "Authenticate", exact: true })).toBeVisible();
  await page.getByLabel("Bearer token").fill(INFERENCE_KEY);
  await page.getByRole("button", { name: "Sign in", exact: true }).click();

  await expect(page.getByRole("alert")).toContainText("inference-scoped API key");
  await expect(page.getByRole("heading", { name: "Authenticate", exact: true })).toBeVisible();
  await expect(page.getByRole("heading", { name: "Dashboard", exact: true })).toHaveCount(0);
  expect(await page.evaluate(() => localStorage.getItem("strixd-token"))).toBeNull();

  await page.getByLabel("Bearer token").fill(VALID_TOKEN);
  await page.getByRole("button", { name: "Sign in", exact: true }).click();
  await expect(page.getByRole("heading", { name: "Dashboard", exact: true })).toBeVisible();
});

test("Change token is a native modal dialog with focus trap and Escape dismissal", async ({
  page,
}) => {
  await page.addInitScript((token) => {
    localStorage.setItem("strixd-token", token);
  }, VALID_TOKEN);
  await page.goto("/");
  await expect(page.getByRole("heading", { name: "Dashboard", exact: true })).toBeVisible();

  const trigger = page.getByRole("button", { name: "Change token" });
  await trigger.click();
  const dialog = page.locator("dialog");
  await expect(dialog).toBeVisible();
  await expect(page.getByRole("heading", { name: "Change token", exact: true })).toBeVisible();
  expect(await dialog.evaluate((element) => element.matches(":modal"))).toBe(true);
  await expect(dialog).toHaveAttribute("aria-modal", "true");
  expect(await page.evaluate(() => document.activeElement?.getAttribute("aria-label") ?? "")).toBe(
    "Bearer token",
  );

  // Tab never reaches the obscured shell controls behind the modal.
  for (let index = 0; index < 6; index += 1) {
    await page.keyboard.press("Tab");
    const state = await page.evaluate(() => {
      const active = document.activeElement;
      return {
        tag: active?.tagName ?? "NONE",
        inDialog: active !== null && document.querySelector("dialog")?.contains(active) === true,
        inShell:
          active !== null &&
          (document.querySelector("main")?.contains(active) === true ||
            document.querySelector("header")?.contains(active) === true),
      };
    });
    expect(state.inShell, JSON.stringify(state)).toBe(false);
    expect(state.inDialog || state.tag === "BODY", JSON.stringify(state)).toBe(true);
  }

  await page.keyboard.press("Escape");
  await expect(dialog).toHaveCount(0);
  await expect(page.getByRole("heading", { name: "Change token", exact: true })).toHaveCount(0);
  expect(await page.evaluate(() => document.activeElement?.getAttribute("aria-label") ?? "")).toBe(
    "Change token",
  );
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

baseTest("loopback Change-token copy is honest that tokens are not verified", async ({ page }) => {
  await page.goto("/");
  await expect(page.getByRole("heading", { name: "Dashboard", exact: true })).toBeVisible();
  await page.getByRole("button", { name: "Change token" }).click();
  const dialog = page.locator("dialog");
  await expect(dialog).toBeVisible();
  await expect(dialog).toContainText("does not verify tokens");
  await expect(dialog).not.toContainText("checked against the gateway before it is kept");
  await page.keyboard.press("Escape");
  await expect(dialog).toHaveCount(0);
});
