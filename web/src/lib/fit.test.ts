import { describe, expect, test } from "bun:test";
import { fitSentence } from "./fit";

const base = {
  recipe_id: "recipes/test",
  reason: "fixture",
  need_bytes: 8 * 1024 ** 3,
  free_bytes: 42 * 1024 ** 3,
  allocatable_bytes: 96 * 1024 ** 3,
  context_advisory: null,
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
