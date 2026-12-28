import type { DoctorReport } from "../../../src/api";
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

function doctorReport(
  card: string | null,
  gfxDetail: string | null,
  npuDetail: string | null,
): DoctorReport {
  const checks: DoctorReport["checks"] = [];
  if (gfxDetail !== null) {
    checks.push({
      name: "AMD card",
      id: "amd_gpu_card",
      status: "pass",
      severity: "ok",
      confidence: "high",
      detail: gfxDetail,
      evidence: [],
      next_steps: [],
      fixable: false,
    });
  }
  if (npuDetail !== null) {
    checks.push({
      name: "NPU readiness",
      id: "npu_readiness",
      status: "pass",
      severity: "ok",
      confidence: "medium",
      detail: npuDetail,
      evidence: [],
      next_steps: [],
      fixable: false,
    });
  }
  return { checks, ok: true, amd_card: card };
}

async function shellText(page: import("@playwright/test").Page) {
  return page.evaluate(() => ({
    aside: document.querySelector("aside")?.textContent ?? "",
    header: document.querySelector("header")?.textContent ?? "",
  }));
}

// #257: the shell chrome must reflect Doctor hardware facts, not a
// hardcoded gfx1151 / RDNA 3.5 / XDNA 2 string.
mockTest({
  doctor: doctorReport(
    "card0",
    "found AMD card card0 (vendor 0x1002, gfx1151)",
    "NPU passive readout (presence only, not validated): accel=yes",
  ),
})("shell chrome derives gfx1151 and XDNA 2 from Doctor", async ({ page }) => {
  await page.goto("/");
  await expect(page.getByRole("heading", { name: "Dashboard", exact: true })).toBeVisible();
  await expect(page.getByText("Doctor checks pass")).toBeVisible();
  const text = await shellText(page);
  expect(text.aside).toContain("card0 · gfx1151 · RDNA 3.5 · XDNA 2");
  expect(text.header).toContain("AMD card0 gfx1151 · Inference Control Plane");
});

mockTest({
  doctor: doctorReport(
    "card1",
    "found AMD card card1 (vendor 0x1002, gfx1150)",
    "NPU passive readout (presence only, not validated): accel=no",
  ),
})("shell chrome shows gfx1150 and absent NPU without gfx1151/XDNA claims", async ({ page }) => {
  await page.goto("/");
  await expect(page.getByRole("heading", { name: "Dashboard", exact: true })).toBeVisible();
  await expect(page.getByText("Doctor checks pass")).toBeVisible();
  const text = await shellText(page);
  expect(text.aside).toContain("card1 · gfx1150 · RDNA 3.5 · NPU absent");
  expect(text.header).toContain("AMD card1 gfx1150 · Inference Control Plane");
  expect(text.aside).not.toContain("gfx1151");
  expect(text.aside).not.toContain("XDNA");
  expect(text.header).not.toContain("gfx1151");
  expect(text.header).not.toContain("Strix Halo");
});

mockTest({
  doctor: doctorReport(null, null, null),
})("shell chrome makes no hardware claims when Doctor reports none", async ({ page }) => {
  await page.goto("/");
  await expect(page.getByRole("heading", { name: "Dashboard", exact: true })).toBeVisible();
  await expect(page.getByText("Doctor checks pass")).toBeVisible();
  const text = await shellText(page);
  expect(text.aside).toContain("Hardware unknown");
  expect(text.header).toContain("Hardware unknown · Inference Control Plane");
  for (const claimed of ["gfx1151", "gfx1150", "RDNA", "XDNA", "Strix Halo"]) {
    expect(text.aside).not.toContain(claimed);
    expect(text.header).not.toContain(claimed);
  }
});
