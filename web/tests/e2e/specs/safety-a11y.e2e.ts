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

  // Tightened from 40px: the skeleton must reserve the loaded
  // height, so only sub-pixel/rounding slack is tolerated. An
  // unequal reservation (e.g. the old h-4 telemetry labels, the
  // h-14 Doctor box, or the 84px Memory Budget skeleton) fails.
  const heightDelta = Math.abs((skeletonBox?.height ?? 0) - (cardBox?.height ?? 0));
  expect(heightDelta).toBeLessThanOrEqual(1);
});

test("dashboard skeletons reserve loaded heights (Doctor, Telemetry, Memory Budget)", async ({
  page,
}) => {
  await installMockApi(page, {
    slotsDelayMs: 2500,
    doctorDelayMs: 2500,
    telemetryDelayMs: 2500,
  });
  await page.goto("/");

  const doctorSkeleton = page.getByRole("status", { name: "Loading Doctor report…" });
  await expect(doctorSkeleton).toBeVisible();
  await expect(page.getByRole("status", { name: "Waiting for telemetry…" })).toBeVisible();
  const doctorSkeletonBox = await doctorSkeleton.boundingBox();
  const telemetryPanel = page.locator('section[aria-label="Telemetry"]');
  const memoryPanel = page.locator('section[aria-label="Memory Budget"]');
  const telemetrySkeletonBox = await telemetryPanel.boundingBox();
  const memorySkeletonBox = await memoryPanel.boundingBox();
  expect(doctorSkeletonBox).not.toBeNull();
  expect(telemetrySkeletonBox).not.toBeNull();
  expect(memorySkeletonBox).not.toBeNull();

  const banner = page.getByText(/Doctor checks pass/).locator("..");
  await expect(banner).toBeVisible();
  await expect(page.getByText("GPU busy")).toBeVisible();
  await expect(page.getByText(/estimated across 1 Slot/)).toBeVisible();
  const bannerBox = await banner.boundingBox();
  const telemetryLoadedBox = await telemetryPanel.boundingBox();
  const memoryLoadedBox = await memoryPanel.boundingBox();
  expect(bannerBox).not.toBeNull();
  expect(telemetryLoadedBox).not.toBeNull();
  expect(memoryLoadedBox).not.toBeNull();

  const tolerance = 1;
  expect(Math.abs((doctorSkeletonBox?.height ?? 0) - (bannerBox?.height ?? 0))).toBeLessThanOrEqual(
    tolerance,
  );
  expect(
    Math.abs((telemetrySkeletonBox?.height ?? 0) - (telemetryLoadedBox?.height ?? 0)),
  ).toBeLessThanOrEqual(tolerance);
  expect(
    Math.abs((memorySkeletonBox?.height ?? 0) - (memoryLoadedBox?.height ?? 0)),
  ).toBeLessThanOrEqual(tolerance);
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
  await expect(page.getByText("fast2", { exact: true })).toBeVisible();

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

test("Escape pressed outside the confirm buttons disarms the download confirmation", async ({
  page,
  mockApi,
}) => {
  await page.goto("/");
  await page
    .getByRole("link", { name: "Models & Recipes", exact: true })
    .filter({ visible: true })
    .click();
  const sourceInput = page.getByPlaceholder(/model\.gguf or/);
  await sourceInput.fill("https://example.invalid/model.gguf");
  await page.getByRole("button", { name: "Start download", exact: true }).click();
  await expect(
    page.getByRole("button", {
      name: /Start download of https:\/\/example\.invalid\/model\.gguf\?/,
    }),
  ).toBeVisible();

  // Move focus back into the Source URL input, then Escape: the
  // keypress never reaches the confirm buttons, so only a global
  // armed-state listener can disarm here.
  await sourceInput.click();
  await page.keyboard.press("Escape");
  await expect(page.getByRole("button", { name: "Start download", exact: true })).toBeVisible();
  expect(mockApi.createdDownloadSources).toEqual([]);

  // The next click re-arms; it must not fire the stale confirmation.
  await page.getByRole("button", { name: "Start download", exact: true }).click();
  await expect(
    page.getByRole("button", {
      name: /Start download of https:\/\/example\.invalid\/model\.gguf\?/,
    }),
  ).toBeVisible();
  expect(mockApi.createdDownloadSources).toEqual([]);

  await page
    .getByRole("button", { name: /Start download of https:\/\/example\.invalid\/model\.gguf\?/ })
    .click();
  expect(mockApi.createdDownloadSources).toEqual(["https://example.invalid/model.gguf"]);
});

test("Enter in the download and route forms enters the arm-then-confirm flow", async ({
  page,
  mockApi,
}) => {
  await page.goto("/");

  // Download form (single text input): Enter must arm, not submit;
  // a second Enter confirms and submits exactly once.
  await page
    .getByRole("link", { name: "Models & Recipes", exact: true })
    .filter({ visible: true })
    .click();
  const sourceInput = page.getByPlaceholder(/model\.gguf or/);
  await sourceInput.fill("https://example.invalid/model.gguf");
  await sourceInput.press("Enter");
  await expect(
    page.getByRole("button", {
      name: /Start download of https:\/\/example\.invalid\/model\.gguf\?/,
    }),
  ).toBeVisible();
  expect(mockApi.createdDownloadSources).toEqual([]);
  await sourceInput.press("Enter");
  await expect
    .poll(() => mockApi.createdDownloadSources, { timeout: 10_000 })
    .toEqual(["https://example.invalid/model.gguf"]);

  // Route form (two text inputs): Enter must arm, not do nothing;
  // a second Enter confirms and submits exactly once.
  await page
    .getByRole("link", { name: "Routes & API", exact: true })
    .filter({ visible: true })
    .click();
  await page.getByPlaceholder("fast-chat").fill("fast2");
  const recipeInput = page.getByPlaceholder("recipe-a, recipe-b");
  await recipeInput.fill("recipe-a");
  await recipeInput.press("Enter");
  await expect(
    page.getByRole("button", { name: "Create Route fast2?", exact: true }),
  ).toBeVisible();
  expect(mockApi.createdRouteAliases).toEqual([]);
  await recipeInput.press("Enter");
  await expect.poll(() => mockApi.createdRouteAliases, { timeout: 10_000 }).toEqual(["fast2"]);
});

test("chat delete uses the shared confirmation as its final step", async ({ page, mockApi }) => {
  await page.goto("/");
  await page.getByRole("link", { name: "Chat", exact: true }).filter({ visible: true }).click();
  await expect(page.getByText("Smoke chat")).toBeVisible();

  await page.getByRole("button", { name: "Delete", exact: true }).click();
  await expect(
    page.getByRole("button", { name: "Delete chat Smoke chat?", exact: true }),
  ).toBeVisible();
  await expect(page.getByRole("button", { name: "Confirm delete", exact: true })).toHaveCount(0);

  // Second click is the final step — no third-click panel.
  await page.getByRole("button", { name: "Delete chat Smoke chat?", exact: true }).click();
  await expect.poll(() => mockApi.deletedChatIds, { timeout: 10_000 }).toEqual(["chat-smoke-1"]);
  await expect(page.getByText("Smoke chat")).toHaveCount(0);
});

test("log skeleton reserves the loaded panel height for long logs", async ({ page }) => {
  const longLines = Array.from({ length: 60 }, (_, index) => `log line ${index + 1}`);
  await installMockApi(page, { slotLogsDelayMs: 1500, slotLogLines: longLines });
  await page.goto("/");
  await page.getByRole("link", { name: "Logs", exact: true }).filter({ visible: true }).click();

  const skeleton = page.getByRole("status", { name: "Loading logs…" });
  await expect(skeleton).toBeVisible();
  const skeletonBox = await skeleton.boundingBox();
  expect(skeletonBox).not.toBeNull();

  const pre = page.locator("pre").first();
  await expect(pre).toBeVisible();
  const preBox = await pre.boundingBox();
  expect(preBox).not.toBeNull();
  expect(Math.abs((skeletonBox?.height ?? 0) - (preBox?.height ?? 0))).toBeLessThanOrEqual(1);

  // Auto-scroll (enabled by default) lands at the bottom of the
  // long log panel.
  const scrollGap = await pre.evaluate(
    (element) => element.scrollHeight - element.scrollTop - element.clientHeight,
  );
  expect(scrollGap).toBeLessThanOrEqual(1);
});

test("empty Slot logs render only the empty state, no blank log panel", async ({ page }) => {
  await installMockApi(page, { slotLogLines: [] });
  await page.goto("/");
  await page.getByRole("link", { name: "Logs", exact: true }).filter({ visible: true }).click();
  await expect(page.getByText("No log lines yet for this Slot.")).toBeVisible();
  await expect(page.locator("pre")).toHaveCount(0);
});

test("Auto-scroll setting survives the Slot list emptying and repopulating", async ({ page }) => {
  const longLines = Array.from({ length: 60 }, (_, index) => `log line ${index + 1}`);
  const handle = await installMockApi(page, { slotLogLines: longLines });
  await page.goto("/");
  await page.getByRole("link", { name: "Logs", exact: true }).filter({ visible: true }).click();
  await expect(page.locator("pre").first()).toBeVisible();

  const autoScroll = page.getByRole("checkbox", { name: "Auto-scroll" });
  await autoScroll.uncheck();
  await expect(autoScroll).not.toBeChecked();

  // Empty the Slot list: the panel unmounts (polls every 5s).
  handle.setSlots([]);
  await expect(page.getByText("No Slots yet, so there are no logs to show.")).toBeVisible({
    timeout: 20_000,
  });

  // Repopulate: the panel remounts — the disabled setting and the
  // unscrolled log position must survive.
  handle.setSlots([
    {
      id: "slot-smoke-1",
      recipe_id: "recipe-smoke",
      engine: "llama.cpp",
      state: "running",
      pinned: false,
      estimated_ram_bytes: 8 * 1024 ** 3,
      pid: 4242,
      last_used_at_unix_ms: 1_767_225_600_000,
    },
  ]);
  await expect(page.getByRole("combobox", { name: "Slot" })).toBeVisible({ timeout: 20_000 });
  await expect(autoScroll).not.toBeChecked();
  const pre = page.locator("pre").first();
  await expect(pre).toBeVisible();
  const scrollTop = await pre.evaluate((element) => element.scrollTop);
  expect(scrollTop).toBe(0);

  // Re-enabling resumes scroll-to-bottom on the next log refresh.
  await autoScroll.check();
  await expect
    .poll(
      async () =>
        pre.evaluate((element) => element.scrollHeight - element.scrollTop - element.clientHeight),
      { timeout: 15_000 },
    )
    .toBeLessThanOrEqual(1);
});
