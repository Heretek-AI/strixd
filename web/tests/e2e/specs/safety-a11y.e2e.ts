import type { Page } from "@playwright/test";
import { installMockApi } from "../fixtures/mockApi";
import { expect, test } from "../fixtures/test";

// S-23 (issue #48): keyboard focus ring, reduced-motion kill,
// skeleton CLS reservation, and inline second-click confirms.

async function tabUntil(
  page: Page,
  predicate: (info: { tag: string; text: string; placeholder: string | null }) => boolean,
): Promise<void> {
  for (let attempt = 0; attempt < 40; attempt += 1) {
    await page.keyboard.press("Tab");
    const info = await page.evaluate(() => {
      const el = document.activeElement;
      return el === null
        ? null
        : {
            tag: el.tagName,
            text: el.textContent ?? "",
            placeholder: el.getAttribute("placeholder"),
          };
    });
    if (info !== null && predicate(info)) {
      return;
    }
  }
  throw new Error("keyboard tab walk did not reach the target element");
}

async function activeElementOutline(page: Page): Promise<{ width: string; style: string }> {
  return page.evaluate(() => {
    const el = document.activeElement;
    if (el === null) {
      return { width: "none", style: "none" };
    }
    const style = getComputedStyle(el);
    return { width: style.outlineWidth, style: style.outlineStyle };
  });
}

test("keyboard walk shows a visible focus outline on Dashboard controls and form inputs", async ({
  page,
}) => {
  await page.goto("/");
  await expect(page.getByText("slot-smoke-1")).toBeVisible();

  await tabUntil(page, (info) => info.tag === "BUTTON" && info.text === "Unload");
  const unloadOutline = await activeElementOutline(page);
  expect(unloadOutline.style).toBe("solid");
  expect(unloadOutline.width).toBe("2px");

  await page
    .getByRole("link", { name: "Routes & API", exact: true })
    .filter({ visible: true })
    .click();
  await expect(page.getByPlaceholder("fast-chat")).toBeVisible();
  await tabUntil(page, (info) => info.placeholder === "fast-chat");
  const inputOutline = await activeElementOutline(page);
  expect(inputOutline.style).toBe("solid");
  expect(inputOutline.width).toBe("2px");
});

test("reduced-motion emulation kills transitions and the skeleton pulse", async ({ page }) => {
  // Shadow the fixture mock with a delayed Slots response so the
  // skeleton is on screen when the computed styles are sampled.
  await installMockApi(page, { slotsDelayMs: 1500 });
  await page.emulateMedia({ reducedMotion: "reduce" });
  await page.goto("/");

  const skeleton = page.getByRole("status", { name: "Loading Slot list" });
  await expect(skeleton).toBeVisible();
  const durations = await skeleton.evaluate((region) => {
    const block = region.querySelector(".animate-pulse");
    const blockStyle = block === null ? null : getComputedStyle(block);
    const heading = document.querySelector("h2");
    const headingStyle = heading === null ? null : getComputedStyle(heading);
    return {
      animationDuration:
        blockStyle === null
          ? Number.POSITIVE_INFINITY
          : Number.parseFloat(blockStyle.animationDuration),
      transitionDuration:
        headingStyle === null
          ? Number.POSITIVE_INFINITY
          : Number.parseFloat(headingStyle.transitionDuration),
      reducedMotion: matchMedia("(prefers-reduced-motion: reduce)").matches,
    };
  });
  expect(durations.reducedMotion).toBe(true);
  expect(durations.animationDuration).toBeLessThan(0.001);
  expect(durations.transitionDuration).toBeLessThan(0.001);
});

test("slot-list skeleton reserves the loaded height (no CLS pending to loaded)", async ({
  page,
}) => {
  await installMockApi(page, { slotsDelayMs: 1500 });
  await page.goto("/");

  const skeleton = page.getByRole("status", { name: "Loading Slot list" });
  await expect(skeleton).toBeVisible();
  const skeletonBox = await skeleton.boundingBox();
  expect(skeletonBox).not.toBeNull();

  const card = page.locator("article").filter({ hasText: "slot-smoke-1" });
  await expect(card).toBeVisible();
  const cardBox = await card.boundingBox();
  expect(cardBox).not.toBeNull();

  const heightDelta = Math.abs((skeletonBox?.height ?? 0) - (cardBox?.height ?? 0));
  expect(heightDelta).toBeLessThanOrEqual(40);
});

test("Unload confirm: Escape and Cancel are no-ops, second click unloads once", async ({
  page,
  mockApi,
}) => {
  await page.goto("/");
  const card = page.locator("article").filter({ hasText: "slot-smoke-1" });
  await expect(card).toBeVisible();

  await card.getByRole("button", { name: "Unload", exact: true }).click();
  await expect(
    card.getByRole("button", { name: "Unload Slot slot-smoke-1?", exact: true }),
  ).toBeVisible();
  await expect(card.getByText(/Stops the Engine process now/)).toBeVisible();

  await page.keyboard.press("Escape");
  await expect(card.getByRole("button", { name: "Unload", exact: true })).toBeVisible();
  expect(mockApi.unloadedSlots).toEqual([]);

  await card.getByRole("button", { name: "Unload", exact: true }).click();
  await card.getByRole("button", { name: "Cancel", exact: true }).click();
  await expect(card.getByRole("button", { name: "Unload", exact: true })).toBeVisible();
  expect(mockApi.unloadedSlots).toEqual([]);

  await card.getByRole("button", { name: "Unload", exact: true }).click();
  await card.getByRole("button", { name: "Unload Slot slot-smoke-1?", exact: true }).click();
  expect(mockApi.unloadedSlots).toEqual(["slot-smoke-1"]);
  await expect(page.getByText("No Slots are loaded.")).toBeVisible();
  await expect(page.getByRole("link", { name: "Browse Recipes" })).toBeVisible();
  await expect(page.getByText("slot-smoke-1")).toHaveCount(0);
});

test("Clear token confirm: Cancel keeps the stored token, confirm clears it", async ({ page }) => {
  await page.addInitScript(() => {
    localStorage.setItem("strixd-token", "test-token");
  });
  await page.goto("/");
  await page
    .getByRole("link", { name: "Routes & API", exact: true })
    .filter({ visible: true })
    .click();
  await expect(page.getByText("A bearer token is stored in this browser.")).toBeVisible();

  await page.getByRole("button", { name: "Clear token", exact: true }).click();
  await expect(
    page.getByRole("button", { name: "Clear the UI token?", exact: true }),
  ).toBeVisible();
  await expect(page.getByText(/localStorage key strixd-token/)).toBeVisible();

  await page.getByRole("button", { name: "Cancel", exact: true }).click();
  await expect(page.getByRole("button", { name: "Clear token", exact: true })).toBeVisible();
  expect(await page.evaluate(() => localStorage.getItem("strixd-token"))).toBe("test-token");

  await page.getByRole("button", { name: "Clear token", exact: true }).click();
  await page.getByRole("button", { name: "Clear the UI token?", exact: true }).click();
  expect(await page.evaluate(() => localStorage.getItem("strixd-token"))).toBeNull();
  await expect(page.getByText("No bearer token is stored in this browser.")).toBeVisible();
});

test("route-create and download-create submits arm before firing", async ({ page, mockApi }) => {
  await page.goto("/");
  await page
    .getByRole("link", { name: "Routes & API", exact: true })
    .filter({ visible: true })
    .click();
  await expect(page.getByPlaceholder("fast-chat")).toBeVisible();

  await page.getByPlaceholder("fast-chat").fill("fast2");
  await page.getByPlaceholder("recipe-a, recipe-b").fill("recipe-a");
  await page.getByRole("button", { name: "Create Route", exact: true }).click();
  await expect(
    page.getByRole("button", { name: "Create Route fast2?", exact: true }),
  ).toBeVisible();
  await expect(page.getByText("Requests to fast2 will go to recipe-a.")).toBeVisible();

  await page.getByRole("button", { name: "Cancel", exact: true }).click();
  expect(mockApi.createdRouteAliases).toEqual([]);

  await page.getByRole("button", { name: "Create Route", exact: true }).click();
  await page.getByRole("button", { name: "Create Route fast2?", exact: true }).click();
  expect(mockApi.createdRouteAliases).toEqual(["fast2"]);
  await expect(page.getByRole("cell", { name: "fast2" }).first()).toBeVisible();

  await page
    .getByRole("link", { name: "Models & Recipes", exact: true })
    .filter({ visible: true })
    .click();
  await page.getByPlaceholder(/model\.gguf or/).fill("https://example.invalid/model.gguf");
  await page.getByRole("button", { name: "Start download", exact: true }).click();
  await expect(
    page.getByRole("button", {
      name: /Start download of https:\/\/example\.invalid\/model\.gguf\?/,
    }),
  ).toBeVisible();
  await expect(
    page.getByText("Writes the artifact into the Tier Store (model_dir)."),
  ).toBeVisible();

  await page.getByRole("button", { name: "Cancel", exact: true }).click();
  expect(mockApi.createdDownloadSources).toEqual([]);

  await page.getByRole("button", { name: "Start download", exact: true }).click();
  await page
    .getByRole("button", { name: /Start download of https:\/\/example\.invalid\/model\.gguf\?/ })
    .click();
  expect(mockApi.createdDownloadSources).toEqual(["https://example.invalid/model.gguf"]);
});
