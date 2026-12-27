import type { MemoryStatus, RecipeFit } from "../api";

function gib(bytes: number): string {
  return `${(bytes / 1024 ** 3).toFixed(1)} GiB`;
}

/// Plain-English fit sentence for model cards / pickers (PB-02/#199).
/// Uses only backend-provided byte figures; never claims "fits" on
/// unknown counters.
export function fitSentence(fit: RecipeFit): string {
  const free = fit.free_bytes === null ? null : gib(fit.free_bytes);
  switch (fit.verdict) {
    case "fits":
      return free === null
        ? "Fits in the current memory budget."
        : `Fits in the current memory budget — ${free} free.`;
    case "tight":
      return free === null
        ? "Tight fit — little memory headroom left."
        : `Tight fit — ${free} free; unloading another Slot may be needed.`;
    case "exceeds":
      return free === null
        ? `Does not fit — needs ${gib(fit.need_bytes)}.`
        : `Does not fit — needs ${gib(fit.need_bytes)}, only ${free} free.`;
    default:
      return "Fit unknown — live memory counters are unavailable.";
  }
}

/// Provenance label for a recipe footprint (MB-06/F-M2-08 delta):
/// explicitly distinguishes measured, vendor-reported, and estimated
/// figures so the preview never presents an estimate as measured.
export function provenanceLabel(memory: {
  source?: "measured" | "vendor" | "estimated";
  measured_on?: string;
}): string {
  switch (memory.source) {
    case "measured":
      return memory.measured_on !== undefined && memory.measured_on.length > 0
        ? `Measured footprint (${memory.measured_on})`
        : "Measured footprint";
    case "vendor":
      return "Vendor-reported footprint";
    default:
      return "Estimated footprint";
  }
}

/// Total unified-memory label: unknown detection is explicit instead
/// of inventing a total or rendering a misleading percentage.
export function liveTotalLabel(memory: MemoryStatus | undefined): string {
  if (memory === undefined) {
    return "Total memory loading…";
  }
  if (memory.live_total_bytes === null) {
    return "Total memory unknown (detection failed)";
  }
  return `Live total memory ${gib(memory.live_total_bytes)}`;
}

/// Hover/focus preview content for one Recipe card (MB-06/F-M2-08).
/// Pure so component and unit tests share one wording contract.
export function fitPreview(
  fit: RecipeFit,
  memory: MemoryStatus | undefined,
): {
  total: string;
  detail: string;
} {
  const total = liveTotalLabel(memory);
  const free = fit.free_bytes === null ? null : gib(fit.free_bytes);
  const need = gib(fit.need_bytes);
  switch (fit.verdict) {
    case "fits":
      return {
        total,
        detail:
          free === null
            ? `Fits in the memory budget (${need} needed); idle unpinned Slots may be evicted.`
            : `Fits in the memory budget — ${free} reclaimable capacity (${need} needed); idle unpinned Slots may be evicted.`,
      };
    case "tight":
      return {
        total,
        detail:
          free === null
            ? `Tight fit (${need} needed); little headroom left.`
            : `Tight fit — ${free} reclaimable capacity for a ${need} model; leaves little headroom and may evict idle unpinned Slots.`,
      };
    case "exceeds": {
      if (fit.free_bytes === null) {
        return { total, detail: `Does not fit — needs ${need}.` };
      }
      const shortfall = Math.max(0, fit.need_bytes - fit.free_bytes);
      return {
        total,
        detail: `Shortfall ${gib(shortfall)} (needs ${need}, reclaimable capacity ${free}) — loading will evict idle LRU Slots or be refused.`,
      };
    }
    default:
      return {
        total,
        detail: "Fit unknown — live memory counters are unavailable.",
      };
  }
}
