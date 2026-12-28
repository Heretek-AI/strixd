import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { click, mount, settle } from "../test/mount";
import { BenchmarksView } from "./BenchmarksView";

const SHA = "a".repeat(64);

function withClient(element: React.ReactElement) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  });
  return <QueryClientProvider client={client}>{element}</QueryClientProvider>;
}

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  });
}

function fieldByLabel(
  container: HTMLElement,
  label: string,
): HTMLInputElement | HTMLTextAreaElement {
  const aria = container.querySelector(`[aria-label="${label}"]`);
  if (aria !== null) {
    return aria as HTMLInputElement | HTMLTextAreaElement;
  }
  const labels = [...container.querySelectorAll("label")];
  const wrap = labels.find((candidate) => candidate.textContent?.includes(label));
  const control = wrap?.querySelector("input, textarea, select") as
    | HTMLInputElement
    | HTMLTextAreaElement
    | undefined;
  if (control === undefined) {
    throw new Error(`field not found: ${label}`);
  }
  return control;
}

function setFieldValue(
  control: HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement,
  value: string,
): void {
  const setter = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(control), "value")?.set;
  act(() => {
    setter?.call(control, value);
    control.dispatchEvent(new Event("input", { bubbles: true }));
    control.dispatchEvent(new Event("change", { bubbles: true }));
  });
}

async function submitExportForm(container: HTMLElement): Promise<void> {
  const form = [...container.querySelectorAll("form")].find((candidate) =>
    candidate.textContent?.includes("Export verified gate report"),
  );
  if (form === undefined) {
    throw new Error("gate export form not found");
  }
  await act(async () => {
    form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  });
}

describe("BenchmarksView gate-report export (#259)", () => {
  const originalFetch = globalThis.fetch;
  const urlApi = globalThis.URL as unknown as {
    createObjectURL: (blob: Blob) => string;
    revokeObjectURL: (url: string) => void;
  };
  const originalCreate = urlApi.createObjectURL;
  const originalRevoke = urlApi.revokeObjectURL;
  const originalAnchorClick = window.HTMLAnchorElement.prototype.click;

  beforeEach(() => {
    urlApi.createObjectURL = () => "blob:benchmark-gate-report";
    urlApi.revokeObjectURL = () => {};
    window.HTMLAnchorElement.prototype.click = () => {};
  });

  afterEach(() => {
    globalThis.fetch = originalFetch;
    urlApi.createObjectURL = originalCreate;
    urlApi.revokeObjectURL = originalRevoke;
    window.HTMLAnchorElement.prototype.click = originalAnchorClick;
  });

  test("pass export sends S-38 evidence fields and renders the echoed report", async () => {
    const posted: Record<string, unknown>[] = [];
    globalThis.fetch = (async (input: unknown, init?: RequestInit) => {
      const url = String(input);
      if (url.includes("/api/v1/benchmarks/gate-report")) {
        const body = JSON.parse(String(init?.body)) as Record<string, unknown>;
        posted.push(body);
        return jsonResponse({
          schema: "strixd.verified-gate.v1",
          evaluated_at: "2026-12-28T00:00:00+00:00",
          ...body,
        });
      }
      if (url.includes("/api/v1/routes")) {
        return jsonResponse([
          {
            alias: "smoke-route",
            assignment_name: "smoke-route",
            recipe_id: "recipe-smoke",
          },
        ]);
      }
      if (url.includes("/api/v1/runners")) {
        return jsonResponse({
          schema: "strixd.runners.v1",
          rocm_base: {
            target: "gfx1151",
            source_index: "smoke",
            channels: { nightly: null, verified: null },
          },
          runners: [
            {
              id: "runner-smoke",
              engine: "llama-cpp",
              upstream_repo: "smoke/upstream",
              configuration: "rocm-gfx1151",
              recipe_dir: "runners/smoke",
              channels: {
                nightly: {
                  version: "v1.0.0",
                  url: "https://example.invalid/runner-smoke.deb",
                  sha256: SHA,
                },
                verified: null,
              },
            },
          ],
        });
      }
      if (url.includes("/api/v1/benchmarks")) {
        return jsonResponse([]);
      }
      return jsonResponse([]);
    }) as unknown as typeof fetch;

    const view = mount(withClient(<BenchmarksView />));
    try {
      await settle();
      const exportButton = [...view.container.querySelectorAll("button")].find(
        (button) => button.textContent === "Export gate report",
      ) as HTMLButtonElement;
      expect(exportButton).toBeDefined();
      const passButton = [...view.container.querySelectorAll("button")].find(
        (button) => button.textContent === "Pass",
      ) as HTMLButtonElement;
      click(passButton);
      await settle();

      // Pass without evidence is refused client-side before any POST.
      await submitExportForm(view.container);
      await settle();
      expect(posted).toHaveLength(0);
      expect(view.container.textContent).toContain("Lane is required");

      setFieldValue(fieldByLabel(view.container, "Gate lane"), "rocm-gfx1151");
      setFieldValue(fieldByLabel(view.container, "Gate device"), "card0");
      setFieldValue(
        fieldByLabel(view.container, "Gate workload JSON"),
        '{"kind":"chat","prompt_tokens":128,"gen_tokens":64}',
      );
      setFieldValue(fieldByLabel(view.container, "Correctness prompt"), "What is 2+2?");
      setFieldValue(fieldByLabel(view.container, "Correctness budget tokens"), "64");
      const passedBox = view.container.querySelector(
        '[aria-label="Correctness passed"]',
      ) as HTMLInputElement;
      click(passedBox);
      await settle();
      expect((fieldByLabel(view.container, "Runner image digest") as HTMLInputElement).value).toBe(
        SHA,
      );
      expect(exportButton.disabled).toBe(false);

      await submitExportForm(view.container);
      await settle();
      expect(posted).toHaveLength(1);
      const payload = posted[0] ?? {};
      expect(payload.result).toBe("pass");
      expect(payload.outcome).toBe("ok");
      expect(payload.lane).toBe("rocm-gfx1151");
      expect(payload.device).toBe("card0");
      expect(payload.workload).toEqual({ kind: "chat", prompt_tokens: 128, gen_tokens: 64 });
      expect(payload.correctness).toEqual({
        prompt: "What is 2+2?",
        passed: true,
        budget_tokens: 64,
      });
      expect(payload.runner_image_digest).toBe(SHA);
      expect(view.container.textContent).toContain("Gate report preview");
      expect(view.container.textContent).toContain("runner_image_digest");
    } finally {
      view.unmount();
    }
  });

  test("malformed workload JSON is rejected before posting", async () => {
    let posts = 0;
    globalThis.fetch = (async (input: unknown) => {
      const url = String(input);
      if (url.includes("/api/v1/benchmarks/gate-report")) {
        posts += 1;
        return jsonResponse({});
      }
      if (url.includes("/api/v1/routes")) {
        return jsonResponse([
          { alias: "smoke-route", assignment_name: "smoke-route", recipe_id: "recipe-smoke" },
        ]);
      }
      if (url.includes("/api/v1/runners")) {
        return jsonResponse({
          schema: "strixd.runners.v1",
          rocm_base: {
            target: "gfx1151",
            source_index: "smoke",
            channels: { nightly: null, verified: null },
          },
          runners: [
            {
              id: "runner-smoke",
              engine: "llama-cpp",
              upstream_repo: "smoke/upstream",
              configuration: "rocm-gfx1151",
              recipe_dir: "runners/smoke",
              channels: {
                nightly: {
                  version: "v1.0.0",
                  url: "https://example.invalid/runner-smoke.deb",
                  sha256: SHA,
                },
                verified: null,
              },
            },
          ],
        });
      }
      return jsonResponse([]);
    }) as unknown as typeof fetch;

    const view = mount(withClient(<BenchmarksView />));
    try {
      await settle();
      setFieldValue(fieldByLabel(view.container, "Gate workload JSON"), "[1,2,3]");
      await submitExportForm(view.container);
      await settle();
      expect(posts).toBe(0);
      expect(view.container.textContent).toContain("Workload must be a JSON object.");
    } finally {
      view.unmount();
    }
  });
});
