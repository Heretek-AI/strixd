import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { App } from "./App";
import type { DoctorReport } from "./api";
import { clearToken } from "./lib/token";
import { mount, settle } from "./test/mount";

function memoryStorage(): Storage {
  const values = new Map<string, string>();
  return {
    get length() {
      return values.size;
    },
    clear: () => values.clear(),
    getItem: (key) => values.get(key) ?? null,
    key: (index) => [...values.keys()][index] ?? null,
    removeItem: (key) => {
      values.delete(key);
    },
    setItem: (key, value) => {
      values.set(key, String(value));
    },
  };
}

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  });
}

function withClient(element: React.ReactElement) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  });
  return <QueryClientProvider client={client}>{element}</QueryClientProvider>;
}

const DOCTOR: DoctorReport = {
  checks: [
    {
      name: "AMD card",
      id: "amd_gpu_card",
      status: "pass",
      severity: "ok",
      confidence: "high",
      detail: "found AMD card card0 (vendor 0x1002, gfx1151)",
      evidence: ["gfx target = gfx1151"],
      next_steps: [],
      fixable: false,
    },
  ],
  ok: true,
  amd_card: "card0",
};

describe("App auth gate DOM behavior (#254)", () => {
  const originalFetch = globalThis.fetch;

  beforeEach(() => {
    const globalStore = globalThis as unknown as Record<string, unknown>;
    globalStore.localStorage = memoryStorage();
    globalStore.sessionStorage = memoryStorage();
    clearToken();
    window.location.hash = "";
  });

  afterEach(() => {
    globalThis.fetch = originalFetch;
    clearToken();
  });

  test("first LAN load with no token shows a clean gate and never queries doctor", async () => {
    const requests: string[] = [];
    globalThis.fetch = (async (input: unknown) => {
      const path = new URL(String(input), "http://localhost").pathname;
      requests.push(path);
      if (path === "/api/v1/auth/status") {
        return jsonResponse({
          bind_loopback: false,
          auth_required: true,
          presented_tier: "unauthenticated",
        });
      }
      if (path === "/api/v1/doctor") {
        return jsonResponse(
          { error: { message: "token required", type: "auth", code: "unauthorized" } },
          401,
        );
      }
      return jsonResponse([], 200);
    }) as unknown as typeof fetch;

    const view = mount(withClient(<App />));
    try {
      await settle();
      expect(view.container.textContent).toContain("Authenticate");
      expect(view.container.textContent).not.toContain("rejected or expired");
      expect(view.container.querySelector('[role="alert"]')).toBeNull();
      expect(requests).not.toContain("/api/v1/doctor");
      expect(requests.filter((path) => path !== "/api/v1/auth/status")).toEqual([]);
    } finally {
      view.unmount();
    }
  });

  test("an inference-scoped API key status cannot unlock the management shell", async () => {
    const requests: string[] = [];
    globalThis.fetch = (async (input: unknown) => {
      const path = new URL(String(input), "http://localhost").pathname;
      requests.push(path);
      if (path === "/api/v1/auth/status") {
        return jsonResponse({
          bind_loopback: false,
          auth_required: true,
          presented_tier: "api_key",
        });
      }
      return jsonResponse(
        {
          error: {
            message: "credential scope does not admit this route class",
            type: "auth",
            code: "forbidden",
          },
        },
        403,
      );
    }) as unknown as typeof fetch;

    const view = mount(withClient(<App />));
    try {
      await settle();
      expect(view.container.textContent).toContain("Authenticate");
      expect(view.container.textContent).toContain("inference-scoped API key");
      expect(view.container.textContent).not.toContain("Dashboard");
      expect(requests).not.toContain("/api/v1/doctor");
    } finally {
      view.unmount();
    }
  });

  test("a live 401 after auth status opens the single expired-token gate", async () => {
    globalThis.fetch = (async (input: unknown) => {
      const path = new URL(String(input), "http://localhost").pathname;
      if (path === "/api/v1/auth/status") {
        return jsonResponse({
          bind_loopback: false,
          auth_required: true,
          presented_tier: "ui_token",
        });
      }
      if (path === "/api/v1/doctor") {
        return jsonResponse(DOCTOR);
      }
      if (path.startsWith("/api/v1/")) {
        return jsonResponse(
          { error: { message: "token expired", type: "auth", code: "unauthorized" } },
          401,
        );
      }
      return jsonResponse([], 200);
    }) as unknown as typeof fetch;

    const view = mount(withClient(<App />));
    try {
      await settle();
      expect(view.container.textContent).toContain("Authenticate");
      expect(view.container.textContent).toContain("rejected or expired");
    } finally {
      view.unmount();
    }
  });
});
