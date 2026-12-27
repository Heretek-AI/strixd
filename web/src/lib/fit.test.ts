import { describe, expect, test } from "bun:test";
import type { MemoryStatus } from "../api";
import { fitPreview, fitSentence, liveTotalLabel, provenanceLabel } from "./fit";

const base = {
  recipe_id: "recipes/test",
  reason: "fixture",
  need_bytes: 8 * 1024 ** 3,
  free_bytes: 42 * 1024 ** 3,
  allocatable_bytes: 96 * 1024 ** 3,
  context_advisory: null,
};

const memory: MemoryStatus = {
  configured_max_bytes: 128 * 1024 ** 3,
  configured_reserve_bytes: 4 * 1024 ** 3,
  configured_allocatable_bytes: 124 * 1024 ** 3,
  live_pool_bytes: null,
  effective_allocatable_bytes: 124 * 1024 ** 3,
  estimated_used_bytes: 0,
  live_used_bytes: null,
  live_total_bytes: 128 * 1024 ** 3,
  host_ram_gib: 128,
  headroom_bytes: 0,
};

describe("fitSentence (PB-02)", () => {
  test("renders plain-English fits/tight/exceeds sentences with GiB figures", () => {
    expect(fitSentence({ ...base, verdict: "fits" })).toBe(
      "Fits in the current memory budget — 42.0 GiB free.",
    );
    expect(fitSentence({ ...base, verdict: "tight" })).toBe(
      "Tight fit — 42.0 GiB free; unloading another Slot may be needed.",
    );
    expect(fitSentence({ ...base, verdict: "exceeds" })).toBe(
      "Does not fit — needs 8.0 GiB, only 42.0 GiB free.",
    );
  });

  test("never invents fits when counters are unknown", () => {
    expect(fitSentence({ ...base, verdict: "unknown", free_bytes: null })).toBe(
      "Fit unknown — live memory counters are unavailable.",
    );
    expect(fitSentence({ ...base, verdict: "fits", free_bytes: null })).toBe(
      "Fits in the current memory budget.",
    );
  });
});

describe("fit hover preview (MB-06)", () => {
  test("labels measured, vendor and estimated provenance honestly", () => {
    expect(provenanceLabel({ source: "measured", measured_on: "2026-12-01" })).toBe(
      "Measured footprint (2026-12-01)",
    );
    expect(provenanceLabel({ source: "measured" })).toBe("Measured footprint");
    expect(provenanceLabel({ source: "vendor" })).toBe("Vendor-reported footprint");
    expect(provenanceLabel({})).toBe("Estimated footprint");
  });

  test("total memory unknown is explicit when detection failed", () => {
    expect(liveTotalLabel(undefined)).toBe("Total memory loading…");
    expect(fitPreview({ ...base, verdict: "fits" }, undefined).total).toBe("Total memory loading…");
    expect(liveTotalLabel({ ...memory, live_total_bytes: null })).toBe(
      "Total memory unknown (detection failed)",
    );
    expect(liveTotalLabel(memory)).toBe("Live total memory 128.0 GiB");
  });

  test("preview describes reclaimable capacity and warns idle Slots may be evicted", () => {
    const preview = fitPreview({ ...base, verdict: "fits" }, memory);
    expect(preview.total).toBe("Live total memory 128.0 GiB");
    expect(preview.detail).toBe(
      "Fits in the memory budget — 42.0 GiB reclaimable capacity (8.0 GiB needed); idle unpinned Slots may be evicted.",
    );
  });

  test("preview computes shortfall in GiB on exceeds", () => {
    const preview = fitPreview(
      { ...base, verdict: "exceeds", need_bytes: 30 * 1024 ** 3, free_bytes: 20 * 1024 ** 3 },
      memory,
    );
    expect(preview.detail).toContain("Shortfall 10.0 GiB");
    expect(preview.detail).toContain("needs 30.0 GiB");
    expect(preview.detail).toContain("reclaimable capacity 20.0 GiB");
  });

  test("preview never claims a fit on unknown counters", () => {
    const preview = fitPreview(
      { ...base, verdict: "unknown", free_bytes: null },
      {
        ...memory,
        live_total_bytes: null,
      },
    );
    expect(preview.total).toBe("Total memory unknown (detection failed)");
    expect(preview.detail).toBe("Fit unknown — live memory counters are unavailable.");
  });
});
