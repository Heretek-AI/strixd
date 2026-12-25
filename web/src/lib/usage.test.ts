import { describe, expect, test } from "bun:test";
import type { UsageBucket } from "../api";
import {
  bucketThroughputTokS,
  formatAvgMs,
  formatCount,
  formatTokens,
  usageWindowQuery,
  WINDOW_MS,
} from "./usage";

const bucket = (overrides: Partial<UsageBucket> = {}): UsageBucket => ({
  bucket_start_ms: 1_700_000_000_000,
  sample_count: 4,
  prompt_tokens: 100,
  completion_tokens: 50,
  total_tokens: 150,
  upstream_count: 3,
  unknown_count: 1,
  avg_duration_ms: 25,
  ...overrides,
});

describe("usageWindowQuery", () => {
  const NOW = 1_800_000_000_000;

  test("24h sends since = now - 24h and a day-free hour bucket", () => {
    const query = usageWindowQuery("24h", NOW, "hour");
    expect(query.since).toBe(NOW - WINDOW_MS["24h"]);
    expect(query.until).toBe(NOW);
    expect(query.bucket).toBe("hour");
  });

  test("7d sends a 7-day window with day buckets", () => {
    const query = usageWindowQuery("7d", NOW, "day");
    expect(query.since).toBe(NOW - 7 * 86_400_000);
    expect(query.bucket).toBe("day");
  });

  test("all sends no since bound", () => {
    const query = usageWindowQuery("all", NOW);
    expect(query.since).toBeUndefined();
    expect(query.until).toBe(NOW);
    expect(query.bucket).toBeUndefined();
  });
});

describe("formatting", () => {
  test("formatCount groups thousands", () => {
    expect(formatCount(0)).toBe("0");
    expect(formatCount(1234567)).toBe("1,234,567");
  });

  test("formatTokens compacts large totals but keeps small exact", () => {
    expect(formatTokens(999)).toBe("999");
    expect(formatTokens(12_345)).toBe("12.3k");
    expect(formatTokens(1_500_000)).toBe("1.50M");
  });

  test("formatAvgMs renders missing metrics as an em dash, never 0", () => {
    expect(formatAvgMs(null)).toBe("—");
    expect(formatAvgMs(undefined)).toBe("—");
    expect(formatAvgMs(12.34)).toBe("12.3 ms");
  });
});

describe("bucketThroughputTokS", () => {
  test("derives tok/s from upstream totals over the window", () => {
    expect(bucketThroughputTokS(bucket(), 3_600_000)).toBeCloseTo(150 / 3600, 6);
  });

  test("unknown-only buckets have no rate (never fabricated)", () => {
    const unknownOnly = bucket({ total_tokens: 0, upstream_count: 0, unknown_count: 4 });
    expect(bucketThroughputTokS(unknownOnly, 3_600_000)).toBeNull();
  });

  test("zero-length windows have no rate", () => {
    expect(bucketThroughputTokS(bucket(), 0)).toBeNull();
  });
});
