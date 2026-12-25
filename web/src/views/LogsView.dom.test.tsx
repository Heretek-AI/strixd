import { afterEach, describe, expect, test } from "bun:test";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { click, mount, settle } from "../test/mount";
import { filterLogLines, LogsView } from "./LogsView";

describe("filterLogLines", () => {
  test("empty/whitespace query returns every line", () => {
    const lines = ["a", "b"];
    expect(filterLogLines(lines, "")).toEqual(lines);
    expect(filterLogLines(lines, "  ")).toEqual(lines);
  });

  test("case-insensitive substring narrows without mutating input", () => {
    const lines = ["Alpha boot", "beta", "ALPHA ok"];
    expect(filterLogLines(lines, "alpha")).toEqual(["Alpha boot", "ALPHA ok"]);
    expect(lines).toHaveLength(3);
  });

  test("no match returns empty", () => {
    expect(filterLogLines(["a"], "zzz")).toEqual([]);
  });
});

function stubFetch(): void {
  globalThis.fetch = (async (input: unknown) => {
    const url = String(input);
    const payload = url.includes("/logs")
      ? { slot_id: "slot-1", lines: ["alpha line", "beta line", "alpha again"] }
      : {
          slots: [
            {
              id: "slot-1",
              recipe_id: "llama",
              engine: "llama-cpp",
              state: "running",
              pinned: false,
              estimated_ram_bytes: 1,
              last_used_at_unix_ms: 0,
            },
          ],
          tombstones: [],
        };
    return { ok: true, status: 200, json: async () => payload } as Response;
  }) as unknown as typeof fetch;
}

describe("LogsView toolbar (DOM)", () => {
  const originalFetch = globalThis.fetch;
  afterEach(() => {
    globalThis.fetch = originalFetch;
  });

  test("pause toggles to Resume, wrap toggles pre class, download captures visible lines", async () => {
    stubFetch();
    let captured: Blob | null = null;
    const url = globalThis.URL as unknown as {
      createObjectURL: (b: Blob) => string;
      revokeObjectURL: (u: string) => void;
    };
    const originalCreate = url.createObjectURL;
    const originalRevoke = url.revokeObjectURL;
    url.createObjectURL = (blob: Blob) => {
      captured = blob;
      return "blob:stub";
    };
    url.revokeObjectURL = () => {};
    const originalAnchorClick = window.HTMLAnchorElement.prototype.click;
    window.HTMLAnchorElement.prototype.click = () => {};
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    const view = mount(
      <QueryClientProvider client={client}>
        <LogsView />
      </QueryClientProvider>,
    );
    try {
      await settle();
      expect(view.container.textContent).toContain("3 lines");
      const pre = view.container.querySelector("pre");
      expect(pre?.className).toContain("whitespace-pre-wrap");

      const pause = [...view.container.querySelectorAll("button")].find((b) =>
        b.textContent?.includes("Pause"),
      ) as HTMLElement;
      click(pause);
      await settle();
      expect(
        [...view.container.querySelectorAll("button")].some((b) =>
          b.textContent?.includes("Resume"),
        ),
      ).toBe(true);

      const wrapBox = view.container.querySelector('input[type="checkbox"]') as HTMLInputElement;
      // first checkbox is Wrap (Auto-scroll is second)
      click(wrapBox);
      await settle();
      expect(view.container.querySelector("pre")?.className).toContain("whitespace-pre");
      expect(view.container.querySelector("pre")?.className).not.toContain("whitespace-pre-wrap");

      const download = [...view.container.querySelectorAll("button")].find((b) =>
        b.textContent?.includes("Download"),
      ) as HTMLElement;
      click(download);
      await settle();
      expect(captured).not.toBeNull();
      expect(await (captured as unknown as Blob).text()).toBe("alpha line\nbeta line\nalpha again");
    } finally {
      url.createObjectURL = originalCreate;
      url.revokeObjectURL = originalRevoke;
      window.HTMLAnchorElement.prototype.click = originalAnchorClick;
      view.unmount();
    }
  });
});

describe("LogsView slot deep link (S-77)", () => {
  const originalFetch = globalThis.fetch;
  afterEach(() => {
    globalThis.fetch = originalFetch;
    window.location.hash = "";
  });

  function stubTwoSlots(): void {
    globalThis.fetch = (async (input: unknown) => {
      const url = String(input);
      const slotParam = /slots\/([^/]+)\/logs/.exec(url)?.[1] ?? "";
      const payload = url.includes("/logs")
        ? { slot_id: slotParam, lines: [`log line for ${slotParam}`] }
        : {
            slots: ["slot-1", "slot-2"].map((id) => ({
              id,
              recipe_id: "llama",
              engine: "llama-cpp",
              state: "running",
              pinned: false,
              estimated_ram_bytes: 1,
              last_used_at_unix_ms: 0,
            })),
            tombstones: [],
          };
      return { ok: true, status: 200, json: async () => payload } as Response;
    }) as unknown as typeof fetch;
  }

  test("#/logs?slot=slot-2 selects that Slot instead of the first", async () => {
    stubTwoSlots();
    window.location.hash = "#/logs?slot=slot-2";
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    const view = mount(
      <QueryClientProvider client={client}>
        <LogsView />
      </QueryClientProvider>,
    );
    try {
      await settle();
      expect(view.container.textContent).toContain("log line for slot-2");
      expect(view.container.textContent).not.toContain("log line for slot-1");
      const select = view.container.querySelector("select") as HTMLSelectElement;
      expect(select.value).toBe("slot-2");
    } finally {
      view.unmount();
    }
  });

  test("unknown ?slot= falls back to the first live Slot", async () => {
    stubTwoSlots();
    window.location.hash = "#/logs?slot=slot-gone";
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    const view = mount(
      <QueryClientProvider client={client}>
        <LogsView />
      </QueryClientProvider>,
    );
    try {
      await settle();
      expect(view.container.textContent).toContain("log line for slot-1");
    } finally {
      view.unmount();
    }
  });
});
