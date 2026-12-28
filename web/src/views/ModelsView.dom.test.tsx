import { afterEach, describe, expect, test } from "bun:test";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { click, mount, settle } from "../test/mount";
import { ModelsView } from "./ModelsView";

const GIB = 1024 ** 3;

const recipe = {
  schema: "strixd.recipe.v2",
  id: "recipes/test",
  name: "Test Recipe",
  engine: "llama-cpp",
  memory: {
    estimated_ram_gib: 8,
    min_host_ram_gib: 32,
    source: "estimated" as const,
  },
  artifacts: [{ kind: "weights", tier: "model_dir", source: "local://model.gguf" }],
};

const fit = {
  recipe_id: "recipes/test",
  verdict: "fits" as const,
  reason: "fits",
  need_bytes: 8 * GIB,
  free_bytes: 20 * GIB,
  allocatable_bytes: 96 * GIB,
  memory_source: "estimated" as const,
  measured_on: null,
  context_advisory: null,
};

const memory = {
  configured_max_bytes: 128 * GIB,
  configured_reserve_bytes: 4 * GIB,
  configured_allocatable_bytes: 124 * GIB,
  live_pool_bytes: null,
  effective_allocatable_bytes: 124 * GIB,
  estimated_used_bytes: 0,
  live_used_bytes: null,
  live_total_bytes: null as number | null,
  host_ram_gib: 128,
  headroom_bytes: 0,
};

function withClient(element: React.ReactElement) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  });
  return <QueryClientProvider client={client}>{element}</QueryClientProvider>;
}

describe("ModelsView fit preview (MB-06)", () => {
  const originalFetch = globalThis.fetch;

  afterEach(() => {
    globalThis.fetch = originalFetch;
  });

  test("keyboard-accessible preview shows estimate provenance and unknown total", async () => {
    globalThis.fetch = (async (input: unknown) => {
      const url = String(input);
      let payload: unknown = [];
      if (url.includes("/fit")) {
        payload = fit;
      } else if (url.includes("/api/v1/recipes")) {
        payload = [recipe];
      } else if (url.includes("/api/v1/memory")) {
        payload = memory;
      }
      return { ok: true, status: 200, json: async () => payload } as Response;
    }) as unknown as typeof fetch;

    const view = mount(withClient(<ModelsView />));
    try {
      await settle();
      expect(view.container.textContent).toContain("Estimated footprint");
      const preview = [...view.container.querySelectorAll("button")].find(
        (button) => button.textContent === "Fit preview",
      ) as HTMLButtonElement | undefined;
      expect(preview).toBeDefined();
      expect(view.container.querySelector('[role="status"]')).toBeNull();
      click(preview as HTMLButtonElement);
      await settle(10);
      const status = view.container.querySelector('[role="status"]');
      expect(status?.textContent).toContain("Total memory unknown (detection failed)");
      expect(status?.textContent).toContain("Fits in the memory budget");
      expect(status?.textContent).toContain("20.0 GiB reclaimable capacity");
    } finally {
      view.unmount();
    }
  });

  test("renders each Recipe task modality with llm as the default", async () => {
    globalThis.fetch = (async (input: unknown) => {
      const url = String(input);
      let payload: unknown = [];
      if (url.includes("/fit")) {
        payload = fit;
      } else if (url.includes("/api/v1/recipes")) {
        payload = [
          { ...recipe, id: "recipes/embed", name: "Embed Recipe", task: "embedding" },
          { ...recipe, id: "recipes/chat", name: "Chat Recipe" },
        ];
      } else if (url.includes("/api/v1/memory")) {
        payload = memory;
      }
      return { ok: true, status: 200, json: async () => payload } as Response;
    }) as unknown as typeof fetch;

    const view = mount(withClient(<ModelsView />));
    try {
      await settle();
      const text = view.container.textContent ?? "";
      expect(text).toContain("Embed Recipe");
      expect(text).toContain("Chat Recipe");
      expect(text).toContain("embedding");
      expect(text).toContain("llm");
      expect(text).toContain("Task");
    } finally {
      view.unmount();
    }
  });

  test("measured provenance renders with its date", async () => {
    globalThis.fetch = (async (input: unknown) => {
      const url = String(input);
      let payload: unknown = [];
      if (url.includes("/fit")) {
        payload = { ...fit, memory_source: "measured", measured_on: "2026-12-01" };
      } else if (url.includes("/api/v1/recipes")) {
        payload = [
          {
            ...recipe,
            memory: {
              estimated_ram_gib: 8,
              min_host_ram_gib: 32,
              source: "measured",
              measured_on: "2026-12-01",
            },
          },
        ];
      } else if (url.includes("/api/v1/memory")) {
        payload = { ...memory, live_total_bytes: 128 * GIB };
      }
      return { ok: true, status: 200, json: async () => payload } as Response;
    }) as unknown as typeof fetch;

    const view = mount(withClient(<ModelsView />));
    try {
      await settle();
      expect(view.container.textContent).toContain("Measured footprint (2026-12-01)");
      click(
        [...view.container.querySelectorAll("button")].find(
          (button) => button.textContent === "Fit preview",
        ) as HTMLButtonElement,
      );
      await settle(10);
      const status = view.container.querySelector('[role="status"]');
      expect(status?.textContent).toContain("Live total memory 128.0 GiB");
    } finally {
      view.unmount();
    }
  });
});
