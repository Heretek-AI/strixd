import type { RecipeFit } from "../api";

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
