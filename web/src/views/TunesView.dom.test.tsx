import { afterEach, describe, expect, test } from "bun:test";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import type { TuneSnapshot } from "../api";
import { click, mount, settle } from "../test/mount";
import { TunesView } from "./TunesView";

function snapshot(overrides: Partial<TuneSnapshot> = {}): TuneSnapshot {
  const document = {
    schema: "strixd.tune.v1",
    id: "test-tune",
    name: "Test Tune",
    engine: null,
    context_length: 32768,
    launch: { extra_args: [] as string[], sentinel: false },
    vision: false,
    speculation: false,
    enable_thinking: false,
  };
  return {
    id: "test-tune",
    active: document,
    default: document,
    edited: false,
    default_updated: false,
    seed_stamp: "a".repeat(64),
    quarantined: null,
    ...overrides,
  };
}

function stubFetch(handler: (url: string, method: string) => unknown) {
  const calls: Array<{ url: string; method: string }> = [];
  globalThis.fetch = (async (input: unknown, init?: RequestInit) => {
    const url = String(input);
    const method = init?.method ?? "GET";
    calls.push({ url, method });
    return new Response(JSON.stringify(handler(url, method)), {
      status: 200,
      headers: { "content-type": "application/json" },
    });
  }) as typeof fetch;
  return calls;
}

function withClient(element: React.ReactElement) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  });
  return <QueryClientProvider client={client}>{element}</QueryClientProvider>;
}

function buttonByText(container: HTMLElement, text: string): HTMLButtonElement {
  const found = [...container.querySelectorAll("button")].find((b) =>
    b.textContent?.includes(text),
  ) as HTMLButtonElement | undefined;
  if (found === undefined) {
    throw new Error(`button not found: ${text}`);
  }
  return found;
}

function inputByLabel(container: HTMLElement, label: string): HTMLInputElement {
  const labels = [...container.querySelectorAll("label")];
  const wrap = labels.find((l) => l.textContent?.includes(label));
  const input = wrap?.querySelector("input, textarea, select") as
    | HTMLInputElement
    | HTMLTextAreaElement
    | HTMLSelectElement
    | undefined;
  if (input === undefined) {
    throw new Error(`input not found for label: ${label}`);
  }
  return input as HTMLInputElement;
}

describe("TunesView", () => {
  const originalFetch = globalThis.fetch;
  afterEach(() => {
    globalThis.fetch = originalFetch;
  });

  test("renders the edited stamp and dirty-gates Save", async () => {
    const edited = snapshot({
      edited: true,
      active: {
        ...snapshot().active,
        context_length: 8192,
      },
    });
    stubFetch(() => [edited]);
    const view = mount(withClient(<TunesView />));
    try {
      await settle();
      const text = view.container.textContent ?? "";
      expect(text).toContain("Edited");
      expect(text).toContain("test-tune");

      click(buttonByText(view.container, "Edit"));
      await settle();
      const save = buttonByText(view.container, "Save tune");
      expect(save.disabled).toBe(true);

      // Dirty the draft via the Vision toggle (happy-dom's value
      // tracker swallows synthetic text-input writes; checkbox
      // clicks drive the same draft/dirty plumbing).
      const visionBox = view.container.querySelector(
        'input[type="checkbox"]',
      ) as HTMLInputElement | null;
      if (visionBox === null) {
        throw new Error("vision checkbox not found");
      }
      click(visionBox);
      await settle();
      expect(buttonByText(view.container, "Save tune").disabled).toBe(false);
    } finally {
      view.unmount();
    }
  });

  test("staged edits never carry over to the next tune (Hal0 3962b63)", async () => {
    const first = snapshot({ id: "tune-a" });
    const second = snapshot({
      id: "tune-b",
      active: { ...snapshot().active, id: "tune-b", context_length: 2048 },
      default: { ...snapshot().active, id: "tune-b", context_length: 2048 },
    });
    stubFetch(() => [first, second]);
    const view = mount(withClient(<TunesView />));
    try {
      await settle();
      // Stage an edit on tune-a.
      const cards = [...view.container.querySelectorAll("article")];
      const cardA = cards.find((c) => c.textContent?.includes("tune-a")) as HTMLElement;
      click(buttonByText(cardA, "Edit"));
      await settle();
      const visionA = cardA.querySelector('input[type="checkbox"]') as HTMLInputElement | null;
      if (visionA === null) {
        throw new Error("vision checkbox not found");
      }
      click(visionA);
      await settle();
      expect(buttonByText(cardA, "Save tune").disabled).toBe(false);

      // Switch to tune-b: fresh draft from tune-b's baseline.
      const cardB = cards.find((c) => c.textContent?.includes("tune-b")) as HTMLElement;
      click(buttonByText(cardB, "Edit"));
      await settle();
      const ctxB = inputByLabel(cardB, "Context length");
      expect(ctxB.value).toBe("2048");
      expect(buttonByText(cardB, "Save tune").disabled).toBe(true);
    } finally {
      view.unmount();
    }
  });

  test("default-updated banner names the waiting default", async () => {
    const drifted = snapshot({ edited: true, default_updated: true });
    stubFetch(() => [drifted]);
    const view = mount(withClient(<TunesView />));
    try {
      await settle();
      click(buttonByText(view.container, "Edit"));
      await settle();
      expect(view.container.textContent).toContain("Default updated");
      expect(view.container.textContent).toContain("newer shipped default is available");
    } finally {
      view.unmount();
    }
  });
});
