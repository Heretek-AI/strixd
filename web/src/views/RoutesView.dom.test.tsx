import { afterEach, describe, expect, test } from "bun:test";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { click, mount, settle } from "../test/mount";
import { RoutesView } from "./RoutesView";

const baseConnect = {
  base_url: "http://localhost",
  endpoints: {
    models: "/v1/models",
    chat_completions: "/v1/chat/completions",
    responses: "/v1/responses",
    messages: "/v1/messages",
    embeddings: "/v1/embeddings",
    rerank: "/v1/rerank",
  },
  routes: [
    {
      alias: "fast-chat",
      assignment_name: "fast-chat",
      recipe_id: "recipes/llm",
      engine: "llama-cpp",
      task: "llm",
      openai_base_url: "http://localhost/v1",
      anthropic_base_url: "http://localhost",
      endpoints: {
        models: "/v1/models",
        chat_completions: "/v1/chat/completions",
        responses: "/v1/responses",
        messages: "/v1/messages",
        embeddings: "/v1/embeddings",
        rerank: "/v1/rerank",
      },
      snippets: [
        {
          id: "curl",
          label: "curl",
          language: "bash",
          text: 'curl -sS http://localhost/v1/chat/completions -d \'{"model":"fast-chat"}\'',
        },
        {
          id: "openai_sdk",
          label: "OpenAI SDK",
          language: "python",
          text: 'client.chat.completions.create(model="fast-chat")',
        },
      ],
    },
  ],
};

function withClient(element: React.ReactElement) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  });
  return <QueryClientProvider client={client}>{element}</QueryClientProvider>;
}

describe("RoutesView dynamic connect snippets (MB-06)", () => {
  const originalFetch = globalThis.fetch;

  afterEach(() => {
    globalThis.fetch = originalFetch;
  });

  test("renders per-route snippets from /api/v1/connect and copies one", async () => {
    const copied: string[] = [];
    Object.defineProperty(globalThis.navigator, "clipboard", {
      value: {
        writeText: async (text: string) => {
          copied.push(text);
        },
      },
      configurable: true,
    });
    globalThis.fetch = (async (input: unknown) => {
      const url = String(input);
      let payload: unknown = [];
      if (url.includes("/api/v1/connect")) {
        payload = baseConnect;
      } else if (url.includes("/api/v1/settings/status")) {
        payload = {
          config_path: "/etc/strixd/config.toml",
          config_readable: true,
          running_port: 8080,
          configured_port: 9090,
          restart_required: true,
          secrets: { ui_token_set: true, api_key_set: false },
          auth: { bind_loopback: true, auth_required: false },
        };
      } else if (url.includes("/api/v1/routes")) {
        payload = [
          {
            alias: "fast-chat",
            assignment_name: "fast-chat",
            recipe_id: "recipes/llm",
          },
        ];
      } else if (url.includes("/api/v1/keys")) {
        payload = [];
      }
      return { ok: true, status: 200, json: async () => payload } as Response;
    }) as unknown as typeof fetch;

    const view = mount(withClient(<RoutesView />));
    try {
      await settle();
      const text = view.container.textContent ?? "";
      expect(text).toContain("fast-chat");
      expect(text).toContain("/v1/chat/completions");
      expect(text).toContain("OpenAI SDK");
      expect(text).toContain("Settings status");
      expect(text).toContain("/etc/strixd/config.toml");
      expect(text).toContain("yes");
      expect(text).toContain("UI token");
      expect(text).not.toContain("ui-token-secret");
      const copy = [...view.container.querySelectorAll("button")].find(
        (button) => button.textContent === "Copy",
      ) as HTMLButtonElement | undefined;
      expect(copy).toBeDefined();
      click(copy as HTMLButtonElement);
      await settle(10);
      expect(copied.length).toBe(1);
      expect(copied[0]).toContain("fast-chat");
      const copiedButton = [...view.container.querySelectorAll("button")].find(
        (button) => button.textContent === "Copied",
      );
      expect(copiedButton).toBeDefined();
    } finally {
      view.unmount();
    }
  });

  test("falls back to generic OpenAI/Anthropic snippets when no routes exist", async () => {
    globalThis.fetch = (async (input: unknown) => {
      const url = String(input);
      let payload: unknown = [];
      if (url.includes("/api/v1/connect")) {
        payload = { ...baseConnect, routes: [] };
      } else if (url.includes("/api/v1/settings/status")) {
        payload = {
          config_path: null,
          config_readable: false,
          running_port: 8080,
          configured_port: 8080,
          restart_required: false,
          secrets: { ui_token_set: false, api_key_set: false },
          auth: { bind_loopback: true, auth_required: false },
        };
      }
      return { ok: true, status: 200, json: async () => payload } as Response;
    }) as unknown as typeof fetch;

    const view = mount(withClient(<RoutesView />));
    try {
      await settle();
      const text = view.container.textContent ?? "";
      expect(text).toContain("OpenAI snippet");
      expect(text).toContain("Anthropic snippet");
      // #253: the snippet grid and `<pre>` must allow shrinking so
      // the 390px layout scrolls inside the card, not the document.
      const snippets = view.container.querySelector('[aria-label="Connect snippets"]');
      const pre = snippets?.querySelector("pre");
      expect(pre?.className).toContain("min-w-0");
      expect(pre?.className).toContain("overflow-x-auto");
      const cards = snippets?.querySelectorAll(".grid > div") ?? [];
      expect(cards.length).toBeGreaterThan(0);
      for (const card of cards) {
        expect(card.className).toContain("min-w-0");
      }
    } finally {
      view.unmount();
    }
  });
});
