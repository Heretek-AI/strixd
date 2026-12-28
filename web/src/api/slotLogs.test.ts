import { afterEach, describe, expect, test } from "bun:test";
import { GlobalWindow } from "happy-dom";
import { getSlotLogs } from "../api";

const g = globalThis as unknown as Record<string, unknown>;
if (typeof g.window === "undefined") {
  g.window = new GlobalWindow({ url: "http://localhost/" });
}

describe("getSlotLogs snapshot contract (#251)", () => {
  const originalFetch = globalThis.fetch;
  afterEach(() => {
    globalThis.fetch = originalFetch;
  });

  test("requests ?format=json and parses the finite {slot_id, lines} snapshot", async () => {
    const urls: string[] = [];
    globalThis.fetch = (async (input: unknown) => {
      urls.push(String(input));
      return new Response(
        JSON.stringify({ slot_id: "slot-1", lines: ["boot", "HF_TOKEN=***REDACTED***"] }),
        {
          status: 200,
          headers: { "content-type": "application/json" },
        },
      );
    }) as unknown as typeof fetch;

    const logs = await getSlotLogs("slot-1");
    expect(urls).toHaveLength(1);
    const requested = new URL(urls[0] ?? "");
    expect(requested.pathname).toBe("/api/v1/slots/slot-1/logs");
    expect(requested.searchParams.get("format")).toBe("json");
    expect(logs).toEqual({
      slot_id: "slot-1",
      lines: ["boot", "HF_TOKEN=***REDACTED***"],
    });
  });

  test("the default SSE text/event-stream body is not accepted as JSON", async () => {
    globalThis.fetch = (async () =>
      new Response('data: {"slot_id":"slot-1","line":"boot"}\n\n', {
        status: 200,
        headers: { "content-type": "text/event-stream" },
      })) as unknown as typeof fetch;

    await expect(getSlotLogs("slot-1")).rejects.toBeInstanceOf(SyntaxError);
  });
});
