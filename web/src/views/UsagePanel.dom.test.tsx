import { afterEach, describe, expect, test } from "bun:test";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import type { UsageRollup } from "../api";
import { mount, settle } from "../test/mount";
import { UsagePanel } from "./UsagePanel";

function rollupBody(overrides: Partial<UsageRollup> = {}): UsageRollup {
  return {
    sample_count: 12,
    ok_count: 10,
    error_count: 1,
    cancelled_count: 1,
    prompt_tokens: 1100,
    completion_tokens: 300,
    total_tokens: 1400,
    upstream_count: 10,
    unknown_count: 2,
    avg_ttft_ms: 42.5,
    avg_duration_ms: 120,
    tokens_source: "upstream",
    buckets: [
      {
        bucket_start_ms: 1_700_000_000_000,
        sample_count: 6,
        prompt_tokens: 600,
        completion_tokens: 200,
        total_tokens: 800,
        upstream_count: 5,
        unknown_count: 1,
        avg_duration_ms: 100,
      },
      {
        bucket_start_ms: 1_700_086_400_000,
        sample_count: 6,
        prompt_tokens: 500,
        completion_tokens: 100,
        total_tokens: 600,
        upstream_count: 5,
        unknown_count: 1,
        avg_duration_ms: 140,
      },
    ],
    bucket_ms: 86_400_000,
    ...overrides,
  };
}

function stubUsageFetch(body: UsageRollup) {
  const urls: string[] = [];
  globalThis.fetch = (async (input: unknown) => {
    urls.push(String(input));
    return new Response(JSON.stringify(body), {
      status: 200,
      headers: { "content-type": "application/json" },
    });
  }) as typeof fetch;
  return urls;
}

function withClient(element: React.ReactElement) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  });
  return <QueryClientProvider client={client}>{element}</QueryClientProvider>;
}

describe("UsagePanel", () => {
  const originalFetch = globalThis.fetch;
  afterEach(() => {
    globalThis.fetch = originalFetch;
  });

  test("renders the KPI row with provenance and the data table", async () => {
    const urls = stubUsageFetch(rollupBody());
    const view = mount(withClient(<UsagePanel />));
    try {
      await settle();
      const text = view.container.textContent ?? "";
      expect(text).toContain("Usage");
      expect(text).toContain("12");
      expect(text).toContain("10 of 12 requests reported usage".replace("10 of 12", "10 of 12"));
      // Partial-data honesty line (unknown rows present).
      expect(text).toContain("Partial data");
      // Chart + visible data-table equivalent.
      expect(view.container.querySelector("table")).not.toBeNull();
      expect(text).toContain("800");
      expect(text).toContain("600");
      expect(urls[0]).toContain("/api/v1/usage");
      expect(urls[0]).toContain("bucket=day");
    } finally {
      view.unmount();
    }
  });

  test("empty ledger renders the honest empty state, no chart", async () => {
    stubUsageFetch(
      rollupBody({
        sample_count: 0,
        ok_count: 0,
        error_count: 0,
        cancelled_count: 0,
        prompt_tokens: 0,
        completion_tokens: 0,
        total_tokens: 0,
        upstream_count: 0,
        unknown_count: 0,
        avg_ttft_ms: null,
        avg_duration_ms: null,
        buckets: [],
      }),
    );
    const view = mount(withClient(<UsagePanel />));
    try {
      await settle();
      const text = view.container.textContent ?? "";
      expect(text).toContain("No requests recorded yet");
      expect(view.container.querySelector("table")).toBeNull();
    } finally {
      view.unmount();
    }
  });

  test("all-upstream window states so explicitly", async () => {
    stubUsageFetch(rollupBody({ unknown_count: 0, upstream_count: 12 }));
    const view = mount(withClient(<UsagePanel />));
    try {
      await settle();
      expect(view.container.textContent).toContain(
        "All requests in this window reported upstream token usage",
      );
    } finally {
      view.unmount();
    }
  });
});
