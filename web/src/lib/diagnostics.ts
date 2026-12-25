import type { DoctorReport, Slot, SlotTombstone } from "../api";

/// Diagnostics bundle (S-56, issue #75): one JSON download with
/// doctor report, slots, tombstones (S-77: dead-Slot records
/// ride alongside live Slots so a crash-loop death is visible
/// in the bundle), and visible log lines. Gateway responses
/// are already S-11-redacted upstream; bundle assembly
/// additionally scrubs bearer/JWT shapes from log text as
/// defense in depth before writing.

interface DiagnosticsBundle {
  doctor: DoctorReport | null;
  slots: Slot[];
  tombstones: SlotTombstone[];
  logs: { slot_id: string; lines: string[] };
}

const BEARER_RE = /Bearer\s+\S+/gi;
const JWT_RE = /\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b/g;
const SECRET_ASSIGNMENT_RE = /((?:token|api[_-]?key|password|secret)\s*=\s*)\S+/gi;

export function redactBundleLine(line: string): string {
  return line
    .replace(BEARER_RE, "Bearer ***REDACTED***")
    .replace(JWT_RE, "***REDACTED***")
    .replace(SECRET_ASSIGNMENT_RE, "$1***REDACTED***");
}

export function buildDiagnosticsBundle(input: {
  doctor: DoctorReport | null;
  slots: Slot[];
  tombstones?: SlotTombstone[];
  logsSlotId: string;
  logsLines: string[];
}): DiagnosticsBundle {
  return {
    doctor: input.doctor,
    slots: input.slots,
    tombstones: input.tombstones ?? [],
    logs: {
      slot_id: input.logsSlotId,
      lines: input.logsLines.map(redactBundleLine),
    },
  };
}

export function diagnosticsFilename(now: Date = new Date()): string {
  const stamp = now.toISOString().replace(/[:.]/g, "-").replace("T", "-").slice(0, 19);
  return `strixd-diagnostics-${stamp}.json`;
}
