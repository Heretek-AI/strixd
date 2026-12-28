import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { getDoctor, streamTelemetry } from "../api";
import {
  notifyTokenChanged,
  notifyUnauthorized,
  subscribeTokenChange,
  subscribeUnauthorized,
  tokenChangeRevision,
} from "./authEvents";
import { clearToken, saveToken } from "./token";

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

function jsonResponse(body: unknown, status: number): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  });
}

describe("authEvents signals", () => {
  const originalFetch = globalThis.fetch;

  beforeEach(() => {
    const globalStore = globalThis as unknown as Record<string, unknown>;
    globalStore.localStorage = memoryStorage();
    globalStore.sessionStorage = memoryStorage();
    clearToken();
  });

  afterEach(() => {
    globalThis.fetch = originalFetch;
    clearToken();
  });

  test("subscribeUnauthorized/notifyUnauthorized dispatch and unsubscribe", () => {
    let calls = 0;
    const unsubscribe = subscribeUnauthorized(() => {
      calls += 1;
    });
    notifyUnauthorized();
    expect(calls).toBe(1);
    unsubscribe();
    notifyUnauthorized();
    expect(calls).toBe(1);
  });

  test("a 401 from a management request notifies the single auth gate", async () => {
    let unauthorized = 0;
    const unsubscribe = subscribeUnauthorized(() => {
      unauthorized += 1;
    });
    globalThis.fetch = (async () =>
      jsonResponse(
        { error: { message: "token required", type: "auth", code: "unauthorized" } },
        401,
      )) as unknown as typeof fetch;
    try {
      await expect(getDoctor()).rejects.toThrow("token required");
      expect(unauthorized).toBe(1);
    } finally {
      unsubscribe();
    }
  });

  test("a 401 from the telemetry stream notifies the single auth gate", async () => {
    let unauthorized = 0;
    const unsubscribe = subscribeUnauthorized(() => {
      unauthorized += 1;
    });
    globalThis.fetch = (async () =>
      jsonResponse(
        { error: { message: "token required", type: "auth", code: "unauthorized" } },
        401,
      )) as unknown as typeof fetch;
    try {
      await expect(streamTelemetry(new AbortController().signal, () => {})).rejects.toThrow(
        "Telemetry request failed (401)",
      );
      expect(unauthorized).toBe(1);
    } finally {
      unsubscribe();
    }
  });

  test("token storage changes notify token-change subscribers with a revision", () => {
    let notifications = 0;
    const startRevision = tokenChangeRevision();
    const unsubscribe = subscribeTokenChange(() => {
      notifications += 1;
    });
    expect(saveToken("first-token")).toBe(true);
    expect(notifications).toBe(1);
    expect(tokenChangeRevision()).toBe(startRevision + 1);
    clearToken();
    expect(notifications).toBe(2);
    expect(tokenChangeRevision()).toBe(startRevision + 2);
    unsubscribe();
    notifyTokenChanged();
    expect(notifications).toBe(2);
  });
});
