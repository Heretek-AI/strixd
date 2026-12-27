import { afterEach, describe, expect, test } from "bun:test";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { mount, settle } from "../test/mount";
import { LocalModelScanPanel } from "./ModelsView";

function withClient(element: React.ReactElement) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  });
  return <QueryClientProvider client={client}>{element}</QueryClientProvider>;
}

describe("LocalModelScanPanel (MB-06)", () => {
  const originalFetch = globalThis.fetch;

  afterEach(() => {
    globalThis.fetch = originalFetch;
  });

  test("shows scan roots, paired companions and honest split-GGUF note", async () => {
    globalThis.fetch = (async () =>
      ({
        ok: true,
        status: 200,
        json: async () => ({
          scan_roots: [
            { path: "/models", exists: true },
            { path: "/nvme", exists: false },
          ],
          entries: [
            {
              name: "qwen4.gguf",
              path: "/models/qwen4/qwen4-00001-of-00002.gguf",
              role: "model",
              size_bytes: 2048,
              shard_total: 2,
              shards_present: 2,
              actionable: true,
              reason: null,
              companions: [
                {
                  name: "mmproj-qwen4.gguf",
                  path: "/models/qwen4/mmproj-qwen4.gguf",
                  role: "mmproj",
                  size_bytes: 128,
                  shard_total: null,
                  shards_present: null,
                  actionable: true,
                  reason: null,
                },
              ],
            },
            {
              name: "partial.gguf",
              path: "/models/partial-00001-of-00003.gguf",
              role: "model",
              size_bytes: 10,
              shard_total: 3,
              shards_present: 1,
              actionable: false,
              reason: "incomplete split GGUF: 1 of 3 shards present",
              companions: [],
            },
          ],
        }),
      }) as Response) as unknown as typeof fetch;

    const view = mount(withClient(<LocalModelScanPanel />));
    try {
      await settle();
      const text = view.container.textContent ?? "";
      expect(text).toContain("/models");
      expect(text).toContain("/nvme (missing)");
      expect(text).toContain("qwen4.gguf");
      expect(text).toContain("2/2 shards");
      expect(text).toContain("companion mmproj: mmproj-qwen4.gguf");
      expect(text).toContain("partial.gguf");
      expect(text).toContain("1/3 shards");
      expect(text).toContain("incomplete split GGUF: 1 of 3 shards present");
      expect(text).not.toContain("Runtime Only");
    } finally {
      view.unmount();
    }
  });
});
