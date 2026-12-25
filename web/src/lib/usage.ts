import type { UsageBucket, UsageQuery } from "../api";

/// Pure helpers for the usage KPI panel (W2-06, S-71): window
/// math and honest formatting. No fetch, no state — the panel
/// owns queries; these functions only shape numbers the gateway
/// already aggregated. Token totals always travel with their
/// provenance split (upstream vs unknown) — never blended.

export type UsageWindow = "24h" | "7d" | "30d" | "all";

export const WINDOW_MS: Record<Exclude<UsageWindow, "all">, number> = {
  "24h": 86_400_000,
  "7d": 7 * 86_400_000,
  "30d": 30 * 86_400_000,
};

/// Builds the `getUsage` query for a window ending at `nowMs`.
/// `all` sends no bounds (the whole ledger). Buckets ride along
/// when a non-null granularity is passed.
export function usageWindowQuery(
  window: UsageWindow,
  nowMs: number,
  bucket?: UsageQuery["bucket"],
): UsageQuery {
  const query: UsageQuery = {};
  if (window !== "all") {
    query.since = nowMs - WINDOW_MS[window];
  }
  query.until = nowMs;
  if (bucket !== undefined) {
    query.bucket = bucket;
  }
  return query;
}

/// Formats an integer count with thousands separators.
export function formatCount(value: number): string {
  return Math.round(value).toLocaleString("en-US");
}

/// Formats a token total compactly: plain below 10k, `k`/`M`
/// suffixes above. The full integer stays available in the data
/// table — this is display shorthand only.
export function formatTokens(value: number): string {
  if (value < 10_000) {
    return formatCount(value);
  }
  if (value < 1_000_000) {
    return `${(value / 1_000).toFixed(1)}k`;
  }
  return `${(value / 1_000_000).toFixed(2)}M`;
}

/// Formats a measured average (`null` ⇒ no rows carried the
/// metric — rendered as "—", never as 0).
export function formatAvgMs(value: number | null | undefined): string {
  return value === null || value === undefined ? "—" : `${value.toFixed(1)} ms`;
}

/// Throughput for one bucket: total upstream tokens per second
/// over the bucket window. Returns `null` when the bucket has no
/// upstream tokens (unknown rows never fabricate a rate).
export function bucketThroughputTokS(bucket: UsageBucket, bucketMs: number): number | null {
  if (bucketMs <= 0 || bucket.total_tokens <= 0) {
    return null;
  }
  return bucket.total_tokens / (bucketMs / 1000);
}

/// Human labels for the window selector (copy seam values;
/// kept here with the math so tests pin one place).
export const WINDOW_LABELS: Record<UsageWindow, string> = {
  "24h": "Last 24 hours",
  "7d": "Last 7 days",
  "30d": "Last 30 days",
  all: "All time",
};
