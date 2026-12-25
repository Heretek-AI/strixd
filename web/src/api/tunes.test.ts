import { describe, expect, test } from "bun:test";
import type { TuneDocument, TuneSnapshot } from "../api";
import { getTune, getTunes, restoreTune, updateTune } from "../api";

const document: TuneDocument = {
  schema: "strixd.tune.v1",
  id: "test-tune",
  name: "Test Tune",
  engine: null,
  context_length: 8192,
  launch: { extra_args: ["--flash-attn", "on"], sentinel: false },
  vision: false,
  speculation: false,
  enable_thinking: false,
};

const snapshot: TuneSnapshot = {
  id: "test-tune",
  active: document,
  default: { ...document, context_length: 32768 },
  edited: true,
  default_updated: false,
  seed_stamp: "abc123",
  quarantined: null,
};

function stubFetch(): { calls: Array<{ url: string; method: string }>; restore: () => void } {
  const calls: Array<{ url: string; method: string }> = [];
  const original = globalThis.fetch;
  globalThis.fetch = (async (input: unknown, init?: RequestInit) => {
    const url = String(input);
    calls.push({ url, method: init?.method ?? "GET" });
    const payload = url.endsWith("/api/v1/tunes") ? [snapshot] : snapshot;
    return new Response(JSON.stringify(payload), {
      status: 200,
      headers: { "content-type": "application/json" },
    });
  }) as typeof fetch;
  return {
    calls,
    restore: () => {
      globalThis.fetch = original;
    },
  };
}

describe("tune client fns", () => {
  test("getTunes hits the collection route", async () => {
    const stub = stubFetch();
    try {
      const body = await getTunes();
      expect(Array.isArray(body)).toBe(true);
      expect(body[0]?.id).toBe("test-tune");
      expect(stub.calls[0]?.url).toContain("/api/v1/tunes");
      expect(stub.calls[0]?.method).toBe("GET");
    } finally {
      stub.restore();
    }
  });

  test("getTune/updateTune encode the id segment", async () => {
    const stub = stubFetch();
    try {
      const got = await getTune("my tune");
      expect(got.id).toBe("test-tune");
      expect(stub.calls[0]?.url).toContain("/api/v1/tunes/my%20tune");

      const put = await updateTune("my tune", document);
      expect(put.edited).toBe(true);
      expect(stub.calls[1]?.url).toContain("/api/v1/tunes/my%20tune");
      expect(stub.calls[1]?.method).toBe("PUT");
    } finally {
      stub.restore();
    }
  });

  test("restoreTune posts to the restore route", async () => {
    const stub = stubFetch();
    try {
      await restoreTune("test-tune");
      expect(stub.calls[0]?.url).toContain("/api/v1/tunes/test-tune/restore");
      expect(stub.calls[0]?.method).toBe("POST");
    } finally {
      stub.restore();
    }
  });
});
