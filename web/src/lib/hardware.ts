import type { DoctorReport } from "../api";

/// Hardware identity for the shell chrome, derived from the live
/// Doctor report (#257). Only claims facts the report states:
/// `amd_card` is the discovered card directory, a `gfx` target is
/// read from the `amd_gpu_card` check, and NPU presence comes from
/// the `npu_readiness` check's `accel=` fact. Unknown/absent data
/// falls back to explicit unknown labels — never Strix Halo,
/// gfx1151, RDNA 3.5, or XDNA 2 by default.
export interface ShellHardware {
  card: string | null;
  gfx: string | null;
  arch: string | null;
  npu: "present" | "absent" | "unknown";
  headerLabel: string;
  footerLabel: string;
}

type DoctorCheck = DoctorReport["checks"][number];

const GFX_ARCH: Record<string, string> = {
  gfx1150: "RDNA 3.5",
  gfx1151: "RDNA 3.5",
};

function gfxToken(text: string): string | null {
  const match = /\bgfx\d{3,4}\b/i.exec(text);
  return match === null ? null : match[0].toLowerCase();
}

function checkById(report: DoctorReport, id: string): DoctorCheck | undefined {
  return report.checks.find((check) => check.id === id || check.name === id);
}

function checkText(check: DoctorCheck | undefined): string {
  if (check === undefined) {
    return "";
  }
  return [check.detail, ...check.evidence].join(" ");
}

function npuState(report: DoctorReport): ShellHardware["npu"] {
  const accel = /\baccel=(yes|no|unknown)\b/i.exec(
    checkText(checkById(report, "npu_readiness")),
  )?.[1];
  if (accel?.toLowerCase() === "yes") {
    return "present";
  }
  if (accel?.toLowerCase() === "no") {
    return "absent";
  }
  return "unknown";
}

function npuFooterLabel(report: DoctorReport, npu: ShellHardware["npu"]): string | null {
  if (npu === "present") {
    return "XDNA 2";
  }
  if (npu === "absent") {
    return "NPU absent";
  }
  return report.checks.length > 0 ? "NPU unknown" : null;
}

function footerLabel(
  card: string | null,
  gfx: string | null,
  arch: string | null,
  npu: string,
  report: DoctorReport,
): string {
  const parts = [card, gfx, arch, npuFooterLabel(report, npu as ShellHardware["npu"])].filter(
    (part): part is string => part !== null,
  );
  return parts.length > 0 ? parts.join(" · ") : "Hardware unknown";
}

export function shellHardware(report: DoctorReport | undefined): ShellHardware {
  if (report === undefined) {
    return {
      card: null,
      gfx: null,
      arch: null,
      npu: "unknown",
      headerLabel: "Hardware unknown",
      footerLabel: "Hardware unavailable",
    };
  }
  const card = report.amd_card?.trim() || null;
  const gfx = gfxToken(checkText(checkById(report, "amd_gpu_card")));
  const arch = gfx === null ? null : (GFX_ARCH[gfx] ?? null);
  const npu = npuState(report);
  const headerLabel =
    card === null
      ? "Hardware unknown"
      : gfx === null || gfx === card
        ? `AMD ${card}`
        : `AMD ${card} ${gfx}`;
  return {
    card,
    gfx,
    arch,
    npu,
    headerLabel,
    footerLabel: footerLabel(card, gfx, arch, npu, report),
  };
}
