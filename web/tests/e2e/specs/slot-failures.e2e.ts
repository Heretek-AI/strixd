import type { Slot } from "../../../src/api";
import { installMockApi, type MockApiHandle, type MockApiOverrides } from "../fixtures/mockApi";
import { expect, test } from "../fixtures/test";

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

const LIVE_SLOT: Slot = {
  id: "slot-live-1",
  recipe_id: "recipe-smoke",
  engine: "llama.cpp",
  state: "running",
  pinned: false,
  estimated_ram_bytes: 8 * 1024 ** 3,
  pid: 4242,
  last_used_at_unix_ms: 1_767_225_600_000,
  stalled: true,
  users: 3,
  breaker: {
    slot_id: "slot-live-1",
    failures: 2,
    parked: false,
    retry_after_secs: 42,
    last_failure_ms: 1_767_225_600_000,
  },
};

const FAILED_SLOT: Slot = {
  id: "slot-failed-1",
  recipe_id: "recipe-smoke",
  engine: "llama.cpp",
  state: "failed",
  pinned: true,
  estimated_ram_bytes: 4 * 1024 ** 3,
  last_used_at_unix_ms: 1_767_225_600_000,
  failure_reason: "daemon_restart",
  breaker: null,
};

mockTest({
  slots: [LIVE_SLOT, FAILED_SLOT],
  tombstones: [
    {
      slot_id: "slot-dead-1",
      recipe_id: "recipe-smoke",
      last_error: "child exited: exit status: 1",
      died_at_ms: 1_767_225_700_000,
      exit_status: "exit status: 1",
      flap_count: 2,
    },
  ],
})("dashboard surfaces stalled, breaker, failed slot, and tombstone", async ({ page }) => {
  await page.goto("/#/dashboard");

  // Live Slot trouble flags.
  await expect(page.getByText("stalled — health probes failing")).toBeVisible();
  await expect(
    page.getByText("Crash-loop breaker backoff — retry in 42s (2 load failures)"),
  ).toBeVisible();

  // Persisted failed Slot: reason visible, no live actions.
  const failedCard = page.locator("article", { hasText: "slot-failed-1" });
  await expect(failedCard).toBeVisible();
  await expect(failedCard.getByText(/Failed: daemon_restart/)).toBeVisible();
  await expect(failedCard.getByRole("button", { name: "Pin" })).toHaveCount(0);
  await expect(failedCard.getByRole("button", { name: "Unload" })).toHaveCount(0);
  await expect(failedCard.getByRole("link", { name: "Logs" })).toHaveCount(0);

  // Memory Budget counts live Slots only (8 GiB, not 8+4): the
  // failed Slot's estimate must not inflate the total.
  const budget = page.getByLabel("Memory Budget", { exact: true });
  await expect(budget.getByText(/8\.0 GiB estimated across 1 Slot/)).toBeVisible();

  // Tombstone section: cause + flap count, and honestly no Logs
  // link for a Slot whose log ring is gone.
  const dead = page.getByLabel("Dead Slots", { exact: true });
  await expect(dead).toBeVisible();
  await expect(dead.getByText("slot-dead-1")).toBeVisible();
  await expect(dead.getByText("child exited: exit status: 1")).toBeVisible();
  await expect(dead.getByText("flap count 2")).toBeVisible();
  await expect(dead.getByText("Logs no longer available.")).toBeVisible();
  await expect(dead.getByRole("link")).toHaveCount(0);
});

mockTest({ slots: [LIVE_SLOT, FAILED_SLOT] })(
  "live Slot Logs link deep-links into Logs with the Slot selected",
  async ({ page }) => {
    await page.goto("/#/dashboard");
    const liveCard = page.locator("article", { hasText: "slot-live-1" });
    await expect(liveCard).toBeVisible();

    await liveCard.getByRole("link", { name: "Logs for Slot slot-live-1", exact: true }).click();
    await expect(page).toHaveURL(/#\/logs\?slot=slot-live-1$/);
    await expect(page.getByRole("heading", { name: "Logs", exact: true })).toBeVisible();
    await expect(page.getByText("smoke Slot log line")).toBeVisible();
    // The failed Slot is merged in the DTO but never selectable
    // in Logs (no live log ring).
    const select = page.getByLabel(/Slot/);
    await expect(select).toHaveValue("slot-live-1");
    await expect(page.locator("option", { hasText: "slot-failed-1" })).toHaveCount(0);
  },
);
