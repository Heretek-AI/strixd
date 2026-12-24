// Pure formatting/filtering helpers for the views.
// Verbatim moves from api.ts (S-51); types stay in api.ts.

import type {
  ChannelName,
  DoctorReport,
  DoctorSeverity,
  DownloadRecord,
  RunnerEntry,
  Slot,
} from "../api";

// Pure formatting/filtering helpers used by the views (unit-tested).

export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) {
    return "0 B";
  }
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  let value = bytes;
  let unitIndex = 0;
  while (value >= 1024 && unitIndex < units.length - 1) {
    value /= 1024;
    unitIndex += 1;
  }
  if (unitIndex === 0) {
    return `${Math.round(value)} B`;
  }
  return `${value.toFixed(1)} ${units[unitIndex]}`;
}

export function formatTemp(millicelsius: number | null): string {
  if (millicelsius === null) {
    return "—";
  }
  return `${(millicelsius / 1000).toFixed(1)} °C`;
}

export function shortDigest(value: string | null | undefined): string {
  if (value === null || value === undefined || value.length === 0) {
    return "—";
  }
  if (value.length <= 12) {
    return value;
  }
  return `${value.slice(0, 12)}…`;
}

export function percentUsed(used: number | null, total: number | null): number | null {
  if (used === null || total === null || total <= 0) {
    return null;
  }
  const percent = (used / total) * 100;
  if (percent <= 0) {
    return 0;
  }
  if (percent >= 100) {
    return 100;
  }
  return Math.round(percent * 10) / 10;
}

export function doctorSeverity(report: DoctorReport): DoctorSeverity {
  if (!report.ok || report.checks.some((check) => check.status === "fail")) {
    return "fail";
  }
  if (report.checks.some((check) => check.status === "warn")) {
    return "warn";
  }
  return "ok";
}

export function failingChecks(report: DoctorReport): string[] {
  return report.checks.filter((check) => check.status === "fail").map((check) => check.name);
}

export function filterRunnersByChannel(
  entries: RunnerEntry[],
  channel: ChannelName,
): RunnerEntry[] {
  return entries.filter((entry) =>
    channel === "nightly" ? entry.channels.nightly !== null : entry.channels.verified !== null,
  );
}

export function parseRecipeIds(input: string): string[] {
  const seen = new Set<string>();
  const result: string[] = [];
  for (const part of input.split(",")) {
    const id = part.trim();
    if (id.length > 0 && !seen.has(id)) {
      seen.add(id);
      result.push(id);
    }
  }
  return result;
}

export function totalEstimatedBytes(slots: Slot[]): number {
  return slots.reduce((sum, slot) => sum + slot.estimated_ram_bytes, 0);
}

export function hasActiveDownloads(downloads: DownloadRecord[]): boolean {
  return downloads.some(
    (download) => download.state === "downloading" || download.state === "pending",
  );
}
