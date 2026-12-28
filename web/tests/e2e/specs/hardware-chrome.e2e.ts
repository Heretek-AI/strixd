import type { Page } from "@playwright/test";
import type { DoctorReport } from "../../../src/api";
import { doctorCheck, doctorReport } from "../../../src/test/fixtures";
import { expect } from "../fixtures/test";
import { mockTest } from "../helpers/mockTest";

function hardwareDoctor(
  card: string | null,
  gfxDetail: string | null,
  npuDetail: string | null,
): DoctorReport {
  const checks: DoctorReport["checks"] = [];
  if (gfxDetail !== null) {
    checks.push(doctorCheck("AMD card", "amd_gpu_card", gfxDetail));
  }
  if (npuDetail !== null) {
    checks.push(doctorCheck("NPU readiness", "npu_readiness", npuDetail, { confidence: "medium" }));
  }
  return doctorReport(card, checks);
}

async function openHardwareShell(page: Page) {
  await page.goto("/");
  await expect(page.getByRole("heading", { name: "Dashboard", exact: true })).toBeVisible();
  await expect(page.getByText("Doctor checks pass")).toBeVisible();
  return page.evaluate(() => {
    const aside = document.querySelector("aside");
    const footer = aside?.querySelector(":scope > div:last-child > p");
    const asideRect = aside?.getBoundingClientRect();
    const footerRect = footer?.getBoundingClientRect();
    return {
      aside: aside?.textContent ?? "",
      header: document.querySelector("header")?.textContent ?? "",
      footerFits:
        footer !== null &&
        footer !== undefined &&
        asideRect !== undefined &&
        footerRect !== undefined &&
        footer.scrollWidth <= footer.clientWidth &&
        footerRect.right <= asideRect.right + 0.5,
    };
  });
}

// #257: the shell chrome must reflect Doctor hardware facts, not a
// hardcoded gfx1151 / RDNA 3.5 / XDNA 2 string.
mockTest({
  doctor: hardwareDoctor(
    "card0",
    "found AMD card card0 (vendor 0x1002, gfx1151)",
    "NPU passive readout (presence only, not validated): accel=yes",
  ),
})("shell chrome derives gfx1151 and XDNA 2 from Doctor", async ({ page }) => {
  const text = await openHardwareShell(page);
  expect(text.aside).toContain("card0 · gfx1151 · RDNA 3.5 · XDNA 2");
  expect(text.header).toContain("AMD card0 gfx1151 · Inference Control Plane");
  expect(text.footerFits).toBe(true);
});

mockTest({
  doctor: hardwareDoctor(
    "card1",
    "found AMD card card1 (vendor 0x1002, gfx1150)",
    "NPU passive readout (presence only, not validated): accel=no",
  ),
})("shell chrome shows gfx1150 and absent NPU without gfx1151/XDNA claims", async ({ page }) => {
  const text = await openHardwareShell(page);
  expect(text.aside).toContain("card1 · gfx1150 · RDNA 3.5 · NPU absent");
  expect(text.header).toContain("AMD card1 gfx1150 · Inference Control Plane");
  expect(text.footerFits).toBe(true);
  expect(text.aside).not.toContain("gfx1151");
  expect(text.aside).not.toContain("XDNA");
  expect(text.header).not.toContain("gfx1151");
  expect(text.header).not.toContain("Strix Halo");
});

mockTest({
  doctor: hardwareDoctor(null, null, null),
})("shell chrome makes no hardware claims when Doctor reports none", async ({ page }) => {
  const text = await openHardwareShell(page);
  expect(text.aside).toContain("Hardware unknown");
  expect(text.header).toContain("Hardware unknown · Inference Control Plane");
  for (const claimed of ["gfx1151", "gfx1150", "RDNA", "XDNA", "Strix Halo"]) {
    expect(text.aside).not.toContain(claimed);
    expect(text.header).not.toContain(claimed);
  }
});
