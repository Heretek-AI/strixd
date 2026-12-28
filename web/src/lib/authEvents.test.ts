import { describe, expect, test } from "bun:test";
import { getDoctor, streamTelemetry } from "../api";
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
