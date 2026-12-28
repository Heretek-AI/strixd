import { describe, expect, test } from "bun:test";
import { getDoctor, runEmbedding, streamChatCompletion, streamTelemetry } from "../api";
import { jsonResponse } from "../test/fixtures";
import { isolateTestStorageAndFetch } from "../test/helpers";
import {
  notifyTokenChanged,
  notifyUnauthorized,
  subscribeTokenChange,
  subscribeUnauthorized,
  tokenChangeRevision,
} from "./authEvents";
import { clearToken, saveToken } from "./token";

function unauthorizedFetch(): typeof fetch {
  return (async () =>
    jsonResponse(
      { error: { message: "token required", type: "auth", code: "unauthorized" } },
      401,
    )) as unknown as typeof fetch;
}

function deferredFetch(): { fetchImpl: typeof fetch; resolveAll: (make: () => Response) => void } {
  const resolvers: Array<(response: Response) => void> = [];
  return {
    fetchImpl: (() =>
      new Promise<Response>((resolve) => {
        resolvers.push(resolve);
      })) as unknown as typeof fetch,
    resolveAll: (make) => {
      for (const resolve of resolvers.splice(0)) {
        resolve(make());
      }
    },
  };
}

describe("authEvents signals", () => {
  isolateTestStorageAndFetch();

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
    globalThis.fetch = unauthorizedFetch();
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
    globalThis.fetch = unauthorizedFetch();
    try {
      await expect(streamTelemetry(new AbortController().signal, () => {})).rejects.toThrow(
        "Telemetry request failed (401)",
      );
      expect(unauthorized).toBe(1);
    } finally {
      unsubscribe();
    }
  });

  test("a delayed 401 from a superseded credential does not notify the gate", async () => {
    let unauthorized = 0;
    const unsubscribe = subscribeUnauthorized(() => {
      unauthorized += 1;
    });
    const deferred = deferredFetch();
    globalThis.fetch = deferred.fetchImpl;
    saveToken("old-token");
    const doctor = getDoctor();
    const chat = streamChatCompletion(
      { model: "m", messages: [{ role: "user", content: "hi" }] },
      { onDelta: () => {} },
    );
    const telemetry = streamTelemetry(new AbortController().signal, () => {});
    const embedding = runEmbedding({ model: "m", input: "hi" });
    saveToken("new-token");
    // Collect rejections before resolving the shared deferred fetch so
    // no request is ever transiently unhandled, independent of the
    // runtime's microtask ordering.
    const settled = Promise.allSettled([doctor, chat, telemetry, embedding]);
    deferred.resolveAll(() =>
      jsonResponse(
        { error: { message: "token required", type: "auth", code: "unauthorized" } },
        401,
      ),
    );
    try {
      const messages = (await settled).map((result) =>
        result.status === "rejected"
          ? result.reason instanceof Error
            ? result.reason.message
            : String(result.reason)
          : "<fulfilled>",
      );
      expect(messages[0]).toContain("token required");
      expect(messages[1]).toContain("token required");
      expect(messages[2]).toContain("Telemetry request failed (401)");
      expect(messages[3]).toContain("token required");
      expect(unauthorized).toBe(0);
    } finally {
      unsubscribe();
    }
  });

  test("a 401 on an active-credential chat request notifies the gate", async () => {
    let unauthorized = 0;
    const unsubscribe = subscribeUnauthorized(() => {
      unauthorized += 1;
    });
    saveToken("active-token");
    globalThis.fetch = unauthorizedFetch();
    try {
      await expect(
        streamChatCompletion(
          { model: "m", messages: [{ role: "user", content: "hi" }] },
          { onDelta: () => {} },
        ),
      ).rejects.toThrow("token required");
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
