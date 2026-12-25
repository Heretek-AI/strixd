import { describe, expect, test } from "bun:test";
import type { UsageBucket, UsageQuery, UsageRollup } from "../api";
import { getUsage } from "../api";

const rollupBody: UsageRollup = {
  sample_count: 3,
  ok_count: 2,
  error_count: 1,
  cancelled_count: 0,
  prompt_tokens: 16,
  completion_tokens: 8,
  total_tokens: 24,
  upstream_count: 2,
  unknown_count: 1,
  avg_ttft_ms: 12.5,
  avg_duration_ms: 40,
  tokens_source: "upstream",
};

function stubFetch(): { urls: string[]; restore: () => void } {
  const urls: string[] = [];
  const original = globalThis.fetch;
  globalThis.fetch = (async (input: unknown) => {
    urls.push(String(input));
    return new Response(JSON.stringify(rollupBody), {
      status: 200,
      headers: { "content-type": "application/json" },
    });
  }) as typeof fetch;
  return {
    urls,
    restore: () => {
      globalThis.fetch = original;
    },
  };
}

describe("getUsage", () => {
  test("builds the bare rollup URL with no query", async () => {
    const stub = stubFetch();
    try {
      const rollup = await getUsage();
      expect(rollup.sample_count).toBe(3);
      expect(stub.urls).toHaveLength(1);
      expect(stub.urls[0]).toContain("/api/v1/usage");
      expect(stub.urls[0]).not.toContain("?");
    } finally {
      stub.restore();
    }
  });

  test("percent-encodes filters and bucket", async () => {
    const stub = stubFetch();
    try {
      const query: UsageQuery = {
        since: 1_700_000_000_000,
        route: "my model",
        outcome: "ok",
        bucket: "hour",
      };
      await getUsage(query);
      const url = stub.urls[0] ?? "";
      expect(url).toContain("since=1700000000000");
      expect(url).toContain("route=my+model");
      expect(url).toContain("outcome=ok");
      expect(url).toContain("bucket=hour");
    } finally {
      stub.restore();
    }
  });

  test("typed bucket shape round-trips", () => {
    const bucket: UsageBucket = {
      bucket_start_ms: 1_700_000_000_000,
      sample_count: 2,
      prompt_tokens: 11,
      completion_tokens: 3,
      total_tokens: 14,
      upstream_count: 1,
      unknown_count: 1,
      avg_duration_ms: null,
    };
    expect(bucket.upstream_count + bucket.unknown_count).toBe(bucket.sample_count);
  });
});
