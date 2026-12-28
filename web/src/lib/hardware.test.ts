import { describe, expect, test } from "bun:test";
import type { DoctorReport } from "../api";
import { shellHardware } from "./hardware";

function doctor(overrides: {
  amd_card?: string | null;
  gfxCheck?: { detail: string; evidence?: string[] };
  npuDetail?: string;
  checks?: DoctorReport["checks"];
}): DoctorReport {
  const checks: DoctorReport["checks"] = overrides.checks ?? [];
  if (overrides.gfxCheck !== undefined) {
    checks.push({
      name: "AMD card",
      id: "amd_gpu_card",
      status: "pass",
      severity: "ok",
      confidence: "high",
      detail: overrides.gfxCheck.detail,
      evidence: overrides.gfxCheck.evidence ?? [],
      next_steps: [],
      fixable: false,
    });
  }
  if (overrides.npuDetail !== undefined) {
    checks.push({
      name: "NPU readiness",
      id: "npu_readiness",
      status: "pass",
      severity: "ok",
      confidence: "medium",
      detail: overrides.npuDetail,
      evidence: [],
      next_steps: [],
      fixable: false,
    });
  }
  return {
    checks,
    ok: checks.every((check) => check.status !== "fail"),
    amd_card: overrides.amd_card === undefined ? "card0" : overrides.amd_card,
  };
}

describe("shellHardware (#257)", () => {
  test("gfx1151 + present NPU derives the hardware labels from Doctor", () => {
    const hardware = shellHardware(
      doctor({
        amd_card: "card0",
        gfxCheck: {
          detail: "found AMD card card0 (vendor 0x1002, gfx1151)",
          evidence: ["gfx target = gfx1151"],
        },
        npuDetail: "NPU passive readout (presence only, not validated): accel=yes; memlock=yes",
      }),
    );
    expect(hardware.card).toBe("card0");
    expect(hardware.gfx).toBe("gfx1151");
    expect(hardware.arch).toBe("RDNA 3.5");
    expect(hardware.npu).toBe("present");
    expect(hardware.headerLabel).toBe("AMD card0 gfx1151");
    expect(hardware.footerLabel).toBe("card0 · gfx1151 · RDNA 3.5 · XDNA 2");
  });

  test("gfx1150 with absent NPU never claims gfx1151 or XDNA 2", () => {
    const hardware = shellHardware(
      doctor({
        amd_card: "card1",
        gfxCheck: {
          detail: "found AMD card card1 (vendor 0x1002, gfx1150)",
          evidence: ["gfx target = gfx1150"],
        },
        npuDetail: "NPU passive readout (presence only, not validated): accel=no",
      }),
    );
    expect(hardware.gfx).toBe("gfx1150");
    expect(hardware.arch).toBe("RDNA 3.5");
    expect(hardware.npu).toBe("absent");
    expect(hardware.headerLabel).toBe("AMD card1 gfx1150");
    expect(hardware.footerLabel).toBe("card1 · gfx1150 · RDNA 3.5 · NPU absent");
    expect(hardware.footerLabel).not.toContain("XDNA");
    expect(hardware.footerLabel).not.toContain("gfx1151");
  });

  test("missing Doctor / unknown hardware makes no architecture or NPU claim", () => {
    const empty = shellHardware(doctor({ amd_card: null, checks: [] }));
    expect(empty.headerLabel).toBe("Hardware unknown");
    expect(empty.footerLabel).toBe("Hardware unknown");
    expect(empty.footerLabel).not.toContain("gfx");
    expect(empty.footerLabel).not.toContain("RDNA");
    expect(empty.footerLabel).not.toContain("XDNA");

    const cardOnly = shellHardware(doctor({ amd_card: "card0", checks: [] }));
    expect(cardOnly.headerLabel).toBe("AMD card0");
    expect(cardOnly.footerLabel).toBe("card0");
    expect(cardOnly.npu).toBe("unknown");
    expect(cardOnly.footerLabel).not.toContain("XDNA");

    const pending = shellHardware(undefined);
    expect(pending.headerLabel).toBe("Hardware unknown");
    expect(pending.footerLabel).toBe("Hardware unavailable");
  });

  test("npu_readiness accel=unknown stays unknown rather than absent-or-present", () => {
    const hardware = shellHardware(
      doctor({
        amd_card: "card0",
        gfxCheck: { detail: "found AMD card card0 (vendor 0x1002)" },
        npuDetail: "NPU passive readout (presence only, not validated): accel=unknown",
      }),
    );
    expect(hardware.gfx).toBeNull();
    expect(hardware.arch).toBeNull();
    expect(hardware.npu).toBe("unknown");
    expect(hardware.footerLabel).toBe("card0 · NPU unknown");
  });
});
