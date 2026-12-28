import { describe, expect, test } from "bun:test";
import type { Page, Route } from "@playwright/test";
import { failRoute, installMockApi } from "./mockApi";

type RouteHandler = (route: Route) => Promise<void> | void;

interface CapturedRoute {
  pattern: string;
  handler: RouteHandler;
}

class FakePage {
  readonly routes: CapturedRoute[] = [];

  route(pattern: string, handler: RouteHandler): void {
    this.routes.push({ pattern, handler });
  }

  handlerFor(pattern: string): RouteHandler {
    const found = this.routes.find((entry) => entry.pattern === pattern);
    if (!found) {
      throw new Error(`no route registered for ${pattern}`);
    }
    return found.handler;
  }

  indexOf(pattern: string): number {
    return this.routes.findIndex((entry) => entry.pattern === pattern);
  }
}

interface FulfillOptions {
  status?: number;
  contentType?: string;
  body?: string;
}

function fakeRoute(url: string, method = "GET") {
  const state: { fulfilled: FulfillOptions | null; fellBack: boolean } = {
    fulfilled: null,
    fellBack: false,
  };
  const route = {
    request: () => ({
      url: () => url,
      method: () => method,
      postDataJSON: () => {
        throw new Error("no JSON body");
      },
    }),
    fulfill: async (options: FulfillOptions) => {
      state.fulfilled = options;
    },
    fallback: async () => {
      state.fellBack = true;
    },
  };
  return { route: route as unknown as Route, state };
}

async function installFake() {
  const page = new FakePage();
  const handle = await installMockApi(page as unknown as Page);
  return { page, handle };
}

const BASE = "http://127.0.0.1:4173";

describe("installMockApi /v1 fallback (CodeRabbit PR #115 regression)", () => {
  test("registers **/v1/** before the completions stub and the /api/v1 catch-all", async () => {
    const { page } = await installFake();
    const fallbackIndex = page.indexOf("**/v1/**");
    expect(fallbackIndex).toBeGreaterThanOrEqual(0);
    expect(fallbackIndex).toBeLessThan(page.indexOf("**/v1/chat/completions"));
    expect(fallbackIndex).toBeLessThan(page.indexOf("**/api/v1/**"));
  });

  test("records GET /v1/models as unmocked and answers 404 locally", async () => {
    const { page, handle } = await installFake();
    const { route, state } = fakeRoute(`${BASE}/v1/models`);
    await page.handlerFor("**/v1/**")(route);
    expect(handle.unmocked).toEqual(["GET /v1/models"]);
    expect(state.fulfilled?.status).toBe(404);
    expect(state.fulfilled?.body).toContain('"code":"unmocked"');
    expect(state.fellBack).toBe(false);
  });

  test("delegates /api/v1/ matches to the management catch-all instead of recording", async () => {
    const { page, handle } = await installFake();
    const { route, state } = fakeRoute(`${BASE}/api/v1/doctor`);
    await page.handlerFor("**/v1/**")(route);
    expect(handle.unmocked).toEqual([]);
    expect(state.fellBack).toBe(true);
    expect(state.fulfilled).toBeNull();
  });

  test("chat completions stub still wins for POST /v1/chat/completions", async () => {
    const { page, handle } = await installFake();
    const { route, state } = fakeRoute(`${BASE}/v1/chat/completions`, "POST");
    await page.handlerFor("**/v1/chat/completions")(route);
    expect(handle.unmocked).toEqual([]);
    expect(state.fulfilled?.status).toBe(200);
    expect(state.fulfilled?.contentType).toBe("text/event-stream");
    expect(state.fulfilled?.body).toContain("[DONE]");
  });

  test("registers 7-modality /v1 stubs after the /v1 fallback", async () => {
    const { page } = await installFake();
    const fallbackIndex = page.indexOf("**/v1/**");
    for (const pattern of [
      "**/v1/embeddings",
      "**/v1/rerank",
      "**/v1/audio/speech",
      "**/v1/audio/transcriptions",
      "**/v1/audio/translations",
      "**/v1/systemone",
      "**/v1/classify",
      "**/v1/images/generations",
      "**/v1/images/edits",
    ]) {
      expect(page.indexOf(pattern)).toBeGreaterThan(fallbackIndex);
    }
  });

  test("the /api/v1 catch-all still records unmatched management requests", async () => {
    const { page, handle } = await installFake();
    const { route, state } = fakeRoute(`${BASE}/api/v1/nope`);
    await page.handlerFor("**/api/v1/**")(route);
    expect(handle.unmocked).toEqual(["GET /api/v1/nope"]);
    expect(state.fulfilled?.status).toBe(404);
  });
});

describe("installMockApi slot logs contract (#251)", () => {
  test("?format=json fulfills the finite JSON snapshot shape", async () => {
    const { page, handle } = await installFake();
    const { route, state } = fakeRoute(`${BASE}/api/v1/slots/slot-smoke-1/logs?format=json`);
    await page.handlerFor("**/api/v1/**")(route);
    expect(handle.unmocked).toEqual([]);
    expect(state.fulfilled?.status).toBe(200);
    expect(state.fulfilled?.contentType).toBe("application/json");
    const body = JSON.parse(state.fulfilled?.body ?? "{}") as {
      slot_id?: string;
      lines?: string[];
    };
    expect(body).toEqual({ slot_id: "slot-smoke-1", lines: ["smoke Slot log line"] });
  });

  test("default logs request is text/event-stream SSE frames, not JSON", async () => {
    const { page, handle } = await installFake();
    const { route, state } = fakeRoute(`${BASE}/api/v1/slots/slot-smoke-1/logs`);
    await page.handlerFor("**/api/v1/**")(route);
    expect(handle.unmocked).toEqual([]);
    expect(state.fulfilled?.status).toBe(200);
    expect(state.fulfilled?.contentType).toBe("text/event-stream");
    const body = state.fulfilled?.body ?? "";
    expect(body).toContain('data: {"slot_id":"slot-smoke-1","line":"smoke Slot log line"}\n\n');
    expect(() => JSON.parse(body)).toThrow();
  });

  test("unknown format returns 400 invalid_format", async () => {
    const { page, handle } = await installFake();
    const { route, state } = fakeRoute(`${BASE}/api/v1/slots/slot-smoke-1/logs?format=bogus`);
    await page.handlerFor("**/api/v1/**")(route);
    expect(handle.unmocked).toEqual([]);
    expect(state.fulfilled?.status).toBe(400);
    expect(state.fulfilled?.contentType).toBe("application/json");
    expect(state.fulfilled?.body).toContain('"code":"invalid_format"');
  });
});

describe("failRoute injected-failure registration", () => {
  test("records the pattern on the handle and fulfills the error envelope", async () => {
    const { handle } = await installFake();
    const failingPage = new FakePage();
    await failRoute(failingPage as unknown as Page, "**/api/v1/doctor", {
      status: 500,
      message: "Smoke doctor failure",
      handle,
    });
    expect(handle.injectedFailurePatterns).toEqual(["**/api/v1/doctor"]);
    expect(handle.unmocked).toEqual([]);
    const { route, state } = fakeRoute(`${BASE}/api/v1/doctor`);
    await failingPage.handlerFor("**/api/v1/doctor")(route);
    expect(state.fulfilled?.status).toBe(500);
    expect(state.fulfilled?.body).toContain("Smoke doctor failure");
  });

  test("without a handle nothing is registered (guard will not exempt it)", async () => {
    const { handle } = await installFake();
    const failingPage = new FakePage();
    await failRoute(failingPage as unknown as Page, "**/v1/models", { status: 500 });
    expect(handle.injectedFailurePatterns).toEqual([]);
  });
});
