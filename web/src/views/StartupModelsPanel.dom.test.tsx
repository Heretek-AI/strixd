import { afterEach, describe, expect, test } from "bun:test";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { click, mount, settle } from "../test/mount";
import { StartupModelsPanel } from "./ModelsView";

function withClient(element: React.ReactElement) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  });
  return <QueryClientProvider client={client}>{element}</QueryClientProvider>;
}

describe("StartupModelsPanel (MB-06)", () => {
  const originalFetch = globalThis.fetch;

  afterEach(() => {
    globalThis.fetch = originalFetch;
  });

  test("renders persisted startup models with boot outcome and removes one", async () => {
    let currentModels = [{ model: "fast-chat", primary: true }, { model: "embed" }];
    const putBodies: unknown[] = [];
    globalThis.fetch = (async (input: unknown, init?: RequestInit) => {
      const url = String(input);
      if (url.includes("/api/v1/startup-models")) {
        if (init?.method === "PUT") {
          const body = JSON.parse(String(init.body)) as {
            models: { model: string; primary?: boolean }[];
          };
          putBodies.push(body);
          currentModels = body.models.map((entry, index) => ({
            model: entry.model,
            primary: entry.primary === true || index === 0,
          }));
          return {
            ok: true,
            status: 200,
            json: async () => ({ models: currentModels, requires_restart: true }),
          } as Response;
        }
        return {
          ok: true,
          status: 200,
          json: async () => ({
            models: currentModels,
            outcomes: [
              {
                model: "fast-chat",
                primary: true,
                status: "failed",
                error: "slot adapter unavailable",
              },
            ],
          }),
        } as Response;
      }
      return { ok: true, status: 200, json: async () => [] } as Response;
    }) as unknown as typeof fetch;

    const view = mount(withClient(<StartupModelsPanel />));
    try {
      await settle();
      const text = view.container.textContent ?? "";
      expect(text).toContain("fast-chat");
      expect(text).toContain("primary");
      expect(text).toContain("boot: failed — slot adapter unavailable");
      expect(text).toContain("embed");

      const remove = [...view.container.querySelectorAll("button")].find(
        (button) => button.textContent === "Remove",
      ) as HTMLButtonElement;
      click(remove);
      await settle();
      expect(putBodies.length).toBe(1);
      expect((putBodies[0] as { models: unknown[] }).models).toEqual([{ model: "embed" }]);
      expect(view.container.textContent).toContain("Restart the gateway to apply");
      expect(view.container.textContent).not.toContain("boot: failed");
    } finally {
      view.unmount();
    }
  });

  test("disables Add until the saved startup list has loaded", async () => {
    let putCount = 0;
    globalThis.fetch = (async (input: unknown, init?: RequestInit) => {
      const url = String(input);
      if (url.includes("/api/v1/startup-models")) {
        if (init?.method === "PUT") {
          putCount += 1;
          return { ok: true, status: 200, json: async () => ({}) } as Response;
        }
        return {
          ok: false,
          status: 503,
          json: async () => ({
            error: { message: "unavailable", type: "server_error", code: "backend_unavailable" },
          }),
        } as Response;
      }
      return { ok: true, status: 200, json: async () => [] } as Response;
    }) as unknown as typeof fetch;

    const view = mount(withClient(<StartupModelsPanel />));
    try {
      await settle();
      const add = [...view.container.querySelectorAll("button")].find(
        (button) => button.textContent === "Add startup model",
      ) as HTMLButtonElement;
      expect(add.disabled).toBe(true);
      click(add);
      await settle();
      expect(putCount).toBe(0);
    } finally {
      view.unmount();
    }
  });
});
