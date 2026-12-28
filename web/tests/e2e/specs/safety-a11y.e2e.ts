import type { Page } from "@playwright/test";
import type { DoctorReport } from "../../../src/api";
import {
  failRoute,
  installMockApi,
  type MockApiHandle,
  type MockApiOverrides,
} from "../fixtures/mockApi";
import { expect, test } from "../fixtures/test";
import { openNavView } from "../helpers/nav";

// S-23 (issue #48): keyboard focus ring, reduced-motion kill,
// skeleton CLS reservation, and inline second-click confirms.

/// Per-spec mock overrides through the fixture override path
/// (fixtures/test.ts): the auto-guard asserts THIS handle's
/// unmocked list, unlike a second installMockApi call in a test.
function mockTest(overrides: MockApiOverrides) {
  return test.extend<{ mockApi: MockApiHandle }>({
    mockApi: async ({ page }, use) => {
      const handle = await installMockApi(page, overrides);
      await use(handle);
    },
  });
}

const WARN_DOCTOR: DoctorReport = {
  checks: [
    {
      name: "user_groups",
      id: "user_groups",
      status: "warn",
      severity: "warn",
      confidence: "high",
      detail: "Smoke warning detail.",
      evidence: ["smoke"],
      next_steps: [],
      fixable: false,
    },
  ],
  ok: true,
  amd_card: "gfx1151 smoke",
};

const LONG_FAIL_DOCTOR: DoctorReport = {
  checks: Array.from({ length: 12 }, (_, index) => {
    const name = `failing_check_${index}`;
    return {
      name,
      id: name,
      status: "fail" as const,
      severity: "fail" as const,
      confidence: "high",
      detail: "Smoke failure detail.",
      evidence: ["smoke"],
      next_steps: [],
      fixable: false,
    };
  }),
  ok: false,
  amd_card: "gfx1151 smoke",
};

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

const DOWNLOAD_SOURCE = "https://example.invalid/model.gguf";

/// Enough log lines to overflow the fixed-height log panel.
function longLogLines(): string[] {
  return Array.from({ length: 60 }, (_, index) => `log line ${index + 1}`);
}

/// Open a view via its nav entry — desktop aside, phone bottom
/// bar primary, or phone More drawer (S-52), whichever applies.
async function openView(page: Page, name: string): Promise<void> {
  await openNavView(page, name);
}

function armedDownloadButton(page: Page) {
  return page.getByRole("button", {
    name: /Start download of https:\/\/example\.invalid\/model\.gguf\?/,
  });
}

/// Fill the download Source URL and return its input locator.
async function fillDownloadSource(page: Page) {
  const sourceInput = page.getByPlaceholder(/model\.gguf or/);
  await sourceInput.fill(DOWNLOAD_SOURCE);
  return sourceInput;
}

/// Click Start download and assert the confirmation armed.
async function armDownloadByClick(page: Page): Promise<void> {
  await page.getByRole("button", { name: "Start download", exact: true }).click();
  await expect(armedDownloadButton(page)).toBeVisible();
}

/// Height of the shared consistent-height Doctor region while the
/// report is pending (the skeleton region's parent box).
async function pendingDoctorRegionHeight(page: Page): Promise<number> {
  const skeleton = page.getByRole("status", { name: "Loading Doctor report…" });
  await expect(skeleton).toBeVisible();
  const box = await skeleton.locator("..").boundingBox();
  expect(box).not.toBeNull();
  return box?.height ?? 0;
}

/// The loaded Doctor region box for a banner matching `pattern`
/// (banner text -> banner div -> shared region wrapper).
function loadedDoctorRegion(page: Page, pattern: RegExp) {
  return page.getByText(pattern).locator("..").locator("..");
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
  await expect(page.getByRole("heading", { name: "slot-smoke-1" })).toBeVisible();

  await tabUntil(page, (info) => info.tag === "BUTTON" && info.text === "Unload");
  const unloadOutline = await activeElementOutline(page);
  expect(unloadOutline.style).toBe("solid");
  expect(unloadOutline.width).toBe("2px");

  await openNavView(page, "Routes & API");
  await expect(page.getByPlaceholder("fast-chat")).toBeVisible();
  await tabUntil(page, (info) => info.placeholder === "fast-chat");
  const inputOutline = await activeElementOutline(page);
  expect(inputOutline.style).toBe("solid");
  expect(inputOutline.width).toBe("2px");
});

mockTest({ slotsDelayMs: 1500 })(
  "reduced-motion emulation kills transitions and the skeleton pulse",
  async ({ page }) => {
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
  },
);

mockTest({ slotsDelayMs: 1500 })(
  "slot-list skeleton reserves the loaded height (no CLS pending to loaded)",
  async ({ page }) => {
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
  },
);

mockTest({
  slotsDelayMs: 1500,
  slots: [
    {
      id: `slot-${"x".repeat(80)}`,
      recipe_id: `recipe-${"y".repeat(80)}`,
      engine: `engine-${"z".repeat(80)}`,
      state: "running",
      pinned: false,
      estimated_ram_bytes: 8 * 1024 ** 3,
      pid: 4242,
      last_used_at_unix_ms: 1_767_225_600_000,
    },
  ],
})(
  "slot card with long values reserves the skeleton height (values truncated)",
  async ({ page }) => {
    await page.goto("/");
    const skeleton = page.getByRole("status", { name: "Loading Slot list" });
    await expect(skeleton).toBeVisible();
    const skeletonBox = await skeleton.boundingBox();
    const card = page.locator("article").filter({ hasText: "slot-xxxxxxxxxx" });
    await expect(card).toBeVisible();
    const cardBox = await card.boundingBox();
    expect(skeletonBox).not.toBeNull();
    expect(cardBox).not.toBeNull();
    expect(Math.abs((skeletonBox?.height ?? 0) - (cardBox?.height ?? 0))).toBeLessThanOrEqual(1);

    // Truncated values are keyboard-revealable: focusable, and
    // focusing expands the text instead of relying on title tooltips.
    const heading = card.locator("h4");
    expect(await heading.evaluate((element) => element.tabIndex)).toBe(0);
    await heading.focus();
    await expect
      .poll(() => heading.evaluate((element) => getComputedStyle(element).whiteSpace))
      .toBe("normal");
  },
);

mockTest({ slotsDelayMs: 2500, doctorDelayMs: 2500, telemetryDelayMs: 2500 })(
  "dashboard skeletons reserve loaded heights (Doctor, Telemetry, Memory Budget)",
  async ({ page }) => {
    await page.goto("/");

    const doctorSkeletonHeight = await pendingDoctorRegionHeight(page);
    await expect(page.getByRole("status", { name: "Waiting for telemetry…" })).toBeVisible();
    const doctorSkeletonBox = { height: doctorSkeletonHeight };
    const telemetryPanel = page.locator('section[aria-label="Telemetry"]');
    const memoryPanel = page.locator('section[aria-label="Memory Budget"]');
    const telemetrySkeletonBox = await telemetryPanel.boundingBox();
    const memorySkeletonBox = await memoryPanel.boundingBox();
    expect(doctorSkeletonBox).not.toBeNull();
    expect(telemetrySkeletonBox).not.toBeNull();
    expect(memorySkeletonBox).not.toBeNull();

    const banner = loadedDoctorRegion(page, /Doctor checks pass/);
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
    expect(
      Math.abs((doctorSkeletonBox?.height ?? 0) - (bannerBox?.height ?? 0)),
    ).toBeLessThanOrEqual(tolerance);
    expect(
      Math.abs((telemetrySkeletonBox?.height ?? 0) - (telemetryLoadedBox?.height ?? 0)),
    ).toBeLessThanOrEqual(tolerance);
    expect(
      Math.abs((memorySkeletonBox?.height ?? 0) - (memoryLoadedBox?.height ?? 0)),
    ).toBeLessThanOrEqual(tolerance);
  },
);

mockTest({ doctorDelayMs: 2500, doctor: WARN_DOCTOR })(
  "warn Doctor report reserves the same region height as its skeleton",
  async ({ page }) => {
    await page.goto("/");

    const regionSkeletonHeight = await pendingDoctorRegionHeight(page);

    const bannerRegion = loadedDoctorRegion(page, /Doctor checks have warnings/);
    await expect(bannerRegion).toBeVisible();
    const regionLoadedBox = await bannerRegion.boundingBox();
    expect(regionLoadedBox).not.toBeNull();
    expect(Math.abs(regionSkeletonHeight - (regionLoadedBox?.height ?? 0))).toBeLessThanOrEqual(1);
  },
);

mockTest({ doctorDelayMs: 2500, doctor: LONG_FAIL_DOCTOR })(
  "long failing Doctor report stays bounded to the shared region height",
  async ({ page }) => {
    await page.goto("/");

    const regionSkeletonHeight = await pendingDoctorRegionHeight(page);

    const bannerRegion = loadedDoctorRegion(page, /Doctor checks are failing/);
    await expect(bannerRegion).toBeVisible();
    const regionLoadedBox = await bannerRegion.boundingBox();
    expect(regionLoadedBox).not.toBeNull();
    expect(Math.abs(regionSkeletonHeight - (regionLoadedBox?.height ?? 0))).toBeLessThanOrEqual(1);
    // 4px inset keeps the banner's focus-visible ring (2px outline +
    // 2px offset) from being clipped by the scrolling region.
    const regionPaddingTop = await bannerRegion.evaluate(
      (element) => getComputedStyle(element).paddingTop,
    );
    expect(regionPaddingTop).toBe("4px");

    // The long detail list is user-scrollable inside the bounded
    // banner: computed overflow permits scrolling (scrollHeight alone
    // would also hold for overflow:hidden clipping), and a real
    // wheel scroll actually moves the banner's scrollTop.
    const banner = page.getByText(/Doctor checks are failing/).locator("..");
    // Keyboard-focusable scroller (Safari does not add scrollers to
    // the tab sequence on its own).
    expect(await banner.evaluate((element) => element.tabIndex)).toBe(0);
    const overflowY = await banner.evaluate((element) => getComputedStyle(element).overflowY);
    expect(["auto", "scroll"]).toContain(overflowY);
    await banner.hover();
    await page.mouse.wheel(0, 600);
    await expect.poll(() => banner.evaluate((element) => element.scrollTop)).toBeGreaterThan(0);
  },
);

test("Doctor query error stays bounded to the shared region height with Retry reachable", async ({
  page,
  mockApi,
}) => {
  await failRoute(page, "**/api/v1/doctor", { handle: mockApi });
  await page.goto("/");

  const region = page.getByRole("alert").locator("..").locator("..");
  await expect(region).toBeVisible();
  const regionBox = await region.boundingBox();
  expect(regionBox).not.toBeNull();
  const expectedHeight = (page.viewportSize()?.width ?? 0) < 768 ? 98 : 78;
  expect(Math.abs((regionBox?.height ?? 0) - expectedHeight)).toBeLessThanOrEqual(1);

  const retry = page.getByRole("button", { name: "Retry" }).first();
  await retry.scrollIntoViewIfNeeded();
  await expect(retry).toBeVisible();
});

mockTest({ telemetryDelayMs: 1500, telemetryFailure: true })(
  "telemetry failure before the first sample shows an error at skeleton height",
  async ({ page }) => {
    await page.goto("/");
    const panel = page.locator('section[aria-label="Telemetry"]');
    await expect(page.getByRole("status", { name: "Waiting for telemetry…" })).toBeVisible();
    const skeletonBox = await panel.boundingBox();
    await expect(page.getByText(/Telemetry unavailable:/)).toBeVisible({ timeout: 10_000 });
    await expect(page.getByRole("status", { name: "Waiting for telemetry…" })).toHaveCount(0);
    const errorBox = await panel.boundingBox();
    expect(skeletonBox).not.toBeNull();
    expect(errorBox).not.toBeNull();
    expect(Math.abs((skeletonBox?.height ?? 0) - (errorBox?.height ?? 0))).toBeLessThanOrEqual(1);
  },
);

mockTest({ telemetryCloseAfterFrames: 0 })(
  "telemetry stream closing before the first sample shows an error, not the skeleton",
  async ({ page }) => {
    await page.goto("/");
    await expect(page.getByText(/Telemetry unavailable: Telemetry stream closed\./)).toBeVisible({
      timeout: 10_000,
    });
    await expect(page.getByRole("status", { name: "Waiting for telemetry…" })).toHaveCount(0);
  },
);

mockTest({ telemetryCloseAfterFrames: 1 })(
  "telemetry stream closing after a sample keeps readings and marks them stale",
  async ({ page }) => {
    await page.goto("/");
    await expect(page.getByText("GPU busy")).toBeVisible({ timeout: 10_000 });
    await expect(page.getByText(/showing last readings/)).toBeVisible({ timeout: 10_000 });
  },
);

mockTest({ telemetryDelayMs: 2000 })(
  "telemetry skeleton reserves the loaded height at 1024px width",
  async ({ page }) => {
    await page.setViewportSize({ width: 1024, height: 900 });
    await page.goto("/");
    const panel = page.locator('section[aria-label="Telemetry"]');
    await expect(page.getByRole("status", { name: "Waiting for telemetry…" })).toBeVisible();
    const skeletonBox = await panel.boundingBox();
    await expect(page.getByText("GPU busy")).toBeVisible({ timeout: 10_000 });
    const loadedBox = await panel.boundingBox();
    expect(skeletonBox).not.toBeNull();
    expect(loadedBox).not.toBeNull();
    expect(Math.abs((skeletonBox?.height ?? 0) - (loadedBox?.height ?? 0))).toBeLessThanOrEqual(1);
  },
);

test("failed Doctor refetch stacks error and cached banner inside the bounded region", async ({
  page,
  mockApi,
}) => {
  await page.goto("/");
  await expect(page.getByText(/Doctor checks pass/)).toBeVisible();

  // Fail later Doctor requests, then force a refetch by saving a
  // token (invalidates every query; the Doctor query keeps its
  // cached data on failure — staleTime is 30s and window-focus
  // refetch is off in lib/queryClient.ts, so invalidation is the
  // deterministic trigger). QueryError and the cached banner then
  // render together and must scroll within the fixed region.
  await failRoute(page, "**/api/v1/doctor", { handle: mockApi });
  await openView(page, "Routes & API");
  await page.getByRole("button", { name: "Save token", exact: true }).click();
  await openView(page, "Dashboard");

  const region = loadedDoctorRegion(page, /Doctor checks pass/);
  const retry = page.getByRole("button", { name: "Retry" }).first();
  await expect(retry).toBeVisible({ timeout: 10_000 });
  const regionBox = await region.boundingBox();
  expect(regionBox).not.toBeNull();
  const expectedHeight = (page.viewportSize()?.width ?? 0) < 768 ? 98 : 78;
  expect(Math.abs((regionBox?.height ?? 0) - expectedHeight)).toBeLessThanOrEqual(1);

  const overflowY = await region.evaluate((element) => getComputedStyle(element).overflowY);
  expect(["auto", "scroll"]).toContain(overflowY);
  await region.hover();
  await page.mouse.wheel(0, 600);
  // The wheel may scroll the region itself or the inner error
  // wrapper (which caps at the region height) — either proves the
  // stacked content is user-scrollable inside the bounded box.
  await expect
    .poll(() =>
      region.evaluate((element) =>
        Math.max(
          element.scrollTop,
          ...[...element.querySelectorAll("*")].map((el) => el.scrollTop),
        ),
      ),
    )
    .toBeGreaterThan(0);
  await retry.scrollIntoViewIfNeeded();
  await expect(retry).toBeVisible();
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
  await expect.poll(() => mockApi.unloadedSlots, { timeout: 10_000 }).toEqual(["slot-smoke-1"]);
  await expect(page.getByText("No Slots are loaded.")).toBeVisible();
  await expect(page.getByRole("link", { name: "Browse Recipes" })).toBeVisible();
  await expect(page.getByRole("heading", { name: "slot-smoke-1" })).toHaveCount(0);
});

test("Clear token confirm: Cancel keeps the stored token, confirm clears it", async ({ page }) => {
  await page.addInitScript(() => {
    localStorage.setItem("strixd-token", "test-token");
  });
  await page.goto("/");
  await openNavView(page, "Routes & API");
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
  await openNavView(page, "Routes & API");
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
  await expect.poll(() => mockApi.createdRouteAliases, { timeout: 10_000 }).toEqual(["fast2"]);
  await expect(page.getByRole("cell", { name: "fast2" }).first()).toBeVisible();

  await openView(page, "Models & Recipes");
  await fillDownloadSource(page);
  await armDownloadByClick(page);
  await expect(
    page.getByText("Writes the artifact into the Tier Store (model_dir)."),
  ).toBeVisible();

  await page.getByRole("button", { name: "Cancel", exact: true }).click();
  expect(mockApi.createdDownloadSources).toEqual([]);

  await page.getByRole("button", { name: "Start download", exact: true }).click();
  await armedDownloadButton(page).click();
  await expect
    .poll(() => mockApi.createdDownloadSources, { timeout: 10_000 })
    .toEqual([DOWNLOAD_SOURCE]);
});

test("Escape pressed outside the confirm buttons disarms the download confirmation", async ({
  page,
  mockApi,
}) => {
  await page.goto("/");
  await openView(page, "Models & Recipes");
  const sourceInput = await fillDownloadSource(page);
  await armDownloadByClick(page);

  // Move focus back into the Source URL input, then Escape: the
  // keypress never reaches the confirm buttons, so only a global
  // armed-state listener can disarm here.
  await sourceInput.click();
  await page.keyboard.press("Escape");
  await expect(page.getByRole("button", { name: "Start download", exact: true })).toBeVisible();
  expect(mockApi.createdDownloadSources).toEqual([]);

  // The next click re-arms; it must not fire the stale confirmation.
  await armDownloadByClick(page);
  expect(mockApi.createdDownloadSources).toEqual([]);

  await armedDownloadButton(page).click();
  await expect
    .poll(() => mockApi.createdDownloadSources, { timeout: 10_000 })
    .toEqual([DOWNLOAD_SOURCE]);
});

test("Enter in the download and route forms enters the arm-then-confirm flow", async ({
  page,
  mockApi,
}) => {
  await page.goto("/");

  // Download form (single text input): Enter must arm, not submit;
  // a second Enter confirms and submits exactly once.
  await openView(page, "Models & Recipes");
  const sourceInput = await fillDownloadSource(page);
  await sourceInput.press("Enter");
  await expect(armedDownloadButton(page)).toBeVisible();
  expect(mockApi.createdDownloadSources).toEqual([]);
  await sourceInput.press("Enter");
  await expect
    .poll(() => mockApi.createdDownloadSources, { timeout: 10_000 })
    .toEqual([DOWNLOAD_SOURCE]);

  // Route form (two text inputs): Enter must arm, not do nothing;
  // a second Enter confirms and submits exactly once.
  await openView(page, "Routes & API");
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

test("benchmark delete uses the shared confirmation as its final step", async ({
  page,
  mockApi,
}) => {
  await page.goto("/");
  await openView(page, "Benchmarks");
  const section = page.getByLabel("Benchmark Suite", { exact: true });
  await expect(section.locator("tbody tr")).toHaveCount(1);

  await section.getByRole("button", { name: "Delete", exact: true }).click();
  await expect(
    page.getByRole("button", { name: "Delete benchmark benchmark-smoke-1?", exact: true }),
  ).toBeVisible();
  await expect(page.getByRole("button", { name: "Confirm delete", exact: true })).toHaveCount(0);

  // Second click confirms; the delete itself is deferred
  // behind the W2-10 Undo toast (#166) — no DELETE until the
  // toast is dismissed. Undo restoration is covered in
  // toast-undo.e2e.ts.
  await page
    .getByRole("button", { name: "Delete benchmark benchmark-smoke-1?", exact: true })
    .click();
  await expect(page.getByText(/Deleted benchmark llama\.cpp run/)).toBeVisible();
  expect(mockApi.deletedBenchmarkIds).toEqual([]);

  await page.getByRole("button", { name: /Dismiss notification/ }).click();
  await expect
    .poll(() => mockApi.deletedBenchmarkIds, { timeout: 10_000 })
    .toEqual(["benchmark-smoke-1"]);
  await expect(section.locator("tbody tr")).toHaveCount(0);
});

mockTest({ slotLogsDelayMs: 1500, slotLogLines: longLogLines() })(
  "log skeleton reserves the loaded panel height for long logs",
  async ({ page }) => {
    await page.goto("/");
    await openView(page, "Logs");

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
  },
);

mockTest({ slotLogLines: [] })(
  "empty Slot logs render only the empty state, no blank log panel",
  async ({ page }) => {
    await page.goto("/");
    await openView(page, "Logs");
    await expect(page.getByText("No log lines yet for this Slot.")).toBeVisible();
    await expect(page.locator("pre")).toHaveCount(0);
    // The empty state fills the same fixed-height container as the
    // skeleton and populated panel (32rem), so its arrival does not
    // collapse then re-expand the panel on the next poll.
    const emptyBox = await page
      .getByText("No log lines yet for this Slot.")
      .locator("..")
      .boundingBox();
    expect(emptyBox).not.toBeNull();
    expect(Math.abs((emptyBox?.height ?? 0) - 512)).toBeLessThanOrEqual(1);
  },
);

mockTest({ slotLogLines: longLogLines() })(
  "Auto-scroll setting survives the Slot list emptying and repopulating",
  async ({ page, mockApi: handle }) => {
    await page.goto("/");
    await openView(page, "Logs");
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
          pre.evaluate(
            (element) => element.scrollHeight - element.scrollTop - element.clientHeight,
          ),
        { timeout: 15_000 },
      )
      .toBeLessThanOrEqual(1);
  },
);
