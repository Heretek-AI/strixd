import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import type { Page, Request, Route } from "@playwright/test";
import type {
  ApiKeyRecord,
  AuthStatus,
  BenchmarkRecord,
  ChatMessageRecord,
  ChatRecord,
  DoctorReport,
  DownloadRecord,
  deleteBenchmark,
  deleteChat,
  deleteKey,
  deletePrompt,
  GateReport,
  getRoutes,
  getRunners,
  getSlotLogs,
  getSlots,
  MemoryStatus,
  PromptRecord,
  pinSlot,
  Recipe,
  RecipeFit,
  Slot,
  StartupModel,
  TelemetrySnapshot,
  TuneDocument,
  TuneSnapshot,
  UsageRollup,
  unloadSlot,
} from "../../../src/api";

type PinAck = Awaited<ReturnType<typeof pinSlot>>;
type UnloadAck = Awaited<ReturnType<typeof unloadSlot>>;
type DeleteAck = Awaited<
  | ReturnType<typeof deleteChat>
  | ReturnType<typeof deletePrompt>
  | ReturnType<typeof deleteBenchmark>
  | ReturnType<typeof deleteKey>
>;

// S-21 route-mock layer (issue #46): network-level `page.route`
// stubs only — no in-page application mock. Every endpoint the
// shell and views hit is enumerated from the closed dispatch in
// `src/api.ts` (plus the two streaming fetches: telemetry and chat
// completions). An unmocked gateway request in EITHER namespace
// (`/api/v1/**` catch-all or the `/v1/**` fallback) is recorded in
// `handle.unmocked` (the guard fixture asserts it empty) and
// answered with a 404 error envelope so the app still renders —
// unmatched `/v1/` requests must never escape to the preview proxy.
//
// Polling note: views poll (Slots 5s, slot logs 2s, downloads
// 2s/10s), so GET handlers are deliberately stateless/idempotent —
// a refetch replays the same canned payload. Chat messages are the
// one stateful exception (POST then GET-after-invalidate must show
// what was posted).

type RunnersManifest = Awaited<ReturnType<typeof getRunners>>;
type SlotsEnvelope = Awaited<ReturnType<typeof getSlots>>;
type RouteList = Awaited<ReturnType<typeof getRoutes>>;
type SlotLogsBody = Awaited<ReturnType<typeof getSlotLogs>>;

const SMOKE_CHAT_ID = "chat-smoke-1";
const SMOKE_ROUTE_ALIAS = "smoke-route";
export const SMOKE_REPLY = "Smoke reply from the mocked Route.";
export const SMOKE_USER_TEXT = "Hello from the smoke spec";

const FIXED_TS = 1_767_225_600_000;

const defaultDoctor: DoctorReport = {
  checks: [
    {
      name: "AMD card",
      id: "amd-card",
      status: "pass",
      severity: "ok",
      confidence: "high",
      detail: "Smoke AMD card present (gfx1151).",
      evidence: ["smoke"],
      next_steps: [],
      fixable: false,
    },
  ],
  ok: true,
  amd_card: "gfx1151 smoke",
};

const defaultSlots: Slot[] = [
  {
    id: "slot-smoke-1",
    recipe_id: "recipe-smoke",
    engine: "llama.cpp",
    state: "running",
    pinned: false,
    estimated_ram_bytes: 8 * 1024 ** 3,
    pid: 4242,
    last_used_at_unix_ms: FIXED_TS,
  },
];

const defaultRecipes: Recipe[] = [
  {
    schema: "strixd.recipe.v2",
    id: "recipe-smoke",
    name: "Smoke Recipe",
    engine: "llama.cpp",
    task: "llm",
    memory: { estimated_ram_gib: 8, min_host_ram_gib: 16 },
    artifacts: [{ kind: "weights", tier: "model_dir", source: "smoke-weights.gguf" }],
  },
];

const defaultRunners: RunnersManifest = {
  schema: "strixd.runners.v1",
  rocm_base: {
    target: "gfx1151",
    source_index: "smoke",
    channels: { nightly: null, verified: null },
  },
  runners: [
    {
      id: "runner-smoke",
      engine: "llama.cpp",
      upstream_repo: "smoke/upstream",
      configuration: "smoke config",
      recipe_dir: "recipes/smoke",
      channels: {
        nightly: { version: "1.0.0-smoke", url: "https://example.invalid/runner-smoke" },
        verified: null,
      },
    },
  ],
};

const defaultChat: ChatRecord = {
  id: SMOKE_CHAT_ID,
  title: "Smoke chat",
  route_alias: SMOKE_ROUTE_ALIAS,
  recipe_id: "recipe-smoke",
  created_at: FIXED_TS,
  updated_at: FIXED_TS,
};

const defaultPrompt: PromptRecord = {
  id: "prompt-smoke-1",
  title: "Smoke prompt",
  body: "Answer briefly.",
  system_prompt: null,
  created_at: FIXED_TS,
  updated_at: FIXED_TS,
};

const defaultBenchmark: BenchmarkRecord = {
  id: "benchmark-smoke-1",
  recipe_id: "recipe-smoke",
  route: SMOKE_ROUTE_ALIAS,
  engine: "llama.cpp",
  ttft_ms: 42,
  prefill_tok_s: 10,
  decode_tok_s: 20,
  peak_gtt_bytes: null,
  peak_vram_bytes: null,
  created_at: FIXED_TS,
  notes: "smoke benchmark",
  report_json: null,
};

const defaultKey: ApiKeyRecord = {
  id: "key-smoke-1",
  label: "smoke key",
  scopes: "inference",
  fingerprint: "smoke-fingerprint",
  disabled: false,
  created_at_unix_ms: FIXED_TS,
};

const defaultGateReport: GateReport = {
  schema: "strixd.verified-gate.v1",
  runner_id: "runner-smoke",
  result: "pass",
  sha256: "0".repeat(64),
  version: "1.0.0-smoke",
  evaluated_at: "2026-01-01T00:00:00Z",
};

const defaultUsage: UsageRollup = {
  sample_count: 12,
  ok_count: 10,
  error_count: 1,
  cancelled_count: 1,
  prompt_tokens: 1100,
  completion_tokens: 300,
  total_tokens: 1400,
  upstream_count: 10,
  unknown_count: 2,
  avg_ttft_ms: 42.5,
  avg_duration_ms: 120,
  tokens_source: "upstream",
  buckets: [
    {
      bucket_start_ms: FIXED_TS,
      sample_count: 6,
      prompt_tokens: 600,
      completion_tokens: 200,
      total_tokens: 800,
      upstream_count: 5,
      unknown_count: 1,
      avg_duration_ms: 100,
    },
    {
      bucket_start_ms: FIXED_TS + 86_400_000,
      sample_count: 6,
      prompt_tokens: 500,
      completion_tokens: 100,
      total_tokens: 600,
      upstream_count: 5,
      unknown_count: 1,
      avg_duration_ms: 140,
    },
  ],
  bucket_ms: 86_400_000,
};

const smokeTuneDocument: TuneDocument = {
  schema: "strixd.tune.v1",
  id: "smoke-tune",
  name: "Smoke Tune",
  engine: null,
  context_length: 32768,
  launch: { extra_args: [], sentinel: false },
  vision: false,
  speculation: false,
  enable_thinking: false,
};

const defaultTunes: TuneSnapshot[] = [
  {
    id: "smoke-tune",
    active: smokeTuneDocument,
    default: smokeTuneDocument,
    edited: false,
    default_updated: false,
    seed_stamp: "a".repeat(64),
    quarantined: null,
  },
];

const defaultTelemetry: TelemetrySnapshot = {
  gpu_busy_percent: 12,
  vram_used_bytes: 8 * 1024 ** 3,
  gtt_used_bytes: 2 * 1024 ** 3,
  edge_temp_millicelsius: 55_000,
  vram_total_bytes: 32 * 1024 ** 3,
  gtt_total_bytes: 16 * 1024 ** 3,
  junction_temp_millicelsius: 65_000,
  sclk_mhz: 2900,
};

export interface MockApiOverrides {
  doctor?: DoctorReport;
  authStatus?: AuthStatus | ((request: Request) => AuthStatus);
  memory?: MemoryStatus;
  recipeFits?: Record<string, RecipeFit>;
  slots?: Slot[];
  tombstones?: SlotsEnvelope["tombstones"];
  recipes?: Recipe[];
  runners?: RunnersManifest;
  routes?: RouteList;
  downloads?: DownloadRecord[];
  chats?: ChatRecord[];
  initialMessages?: Record<string, ChatMessageRecord[]>;
  prompts?: PromptRecord[];
  benchmarks?: BenchmarkRecord[];
  gateReport?: GateReport;
  telemetry?: TelemetrySnapshot;
  completionText?: string;
  slotLogLines?: string[];
  /// S-23: delay the GET /api/v1/slots response so specs can observe
  /// the Dashboard slot-list skeleton before data arrives (CLS check).
  slotsDelayMs?: number;
  /// S-23 CLS checks: delay the Doctor report / telemetry stream /
  /// Slot logs responses so the pending skeletons can be measured
  /// against the loaded boxes before data arrives.
  doctorDelayMs?: number;
  telemetryDelayMs?: number;
  slotLogsDelayMs?: number;
  /// Telemetry stream answers 500 instead of SSE frames.
  telemetryFailure?: boolean;
  /// Telemetry stream fulfills this many frames, then closes
  /// cleanly (0 = closes before the first sample).
  telemetryCloseAfterFrames?: number;
  /// W2-06: canned `GET /api/v1/usage` rollup (canonical smoke data
  /// by default; timestamps fixed for screenshot stability).
  usage?: UsageRollup;
  /// W2-09: canned `GET /api/v1/tunes` snapshots.
  tunes?: TuneSnapshot[];
  /// W2-10: canned `GET /api/v1/keys` rows (fingerprints only).
  keys?: ApiKeyRecord[];
}

export interface MockApiHandle {
  /// `METHOD /pathname` for every gateway request with no stub.
  /// The guard fixture asserts this stays empty in every spec.
  readonly unmocked: string[];
  /// S-23: Slot ids passed to DELETE /api/v1/slots/<id> (Unload).
  readonly unloadedSlots: string[];
  /// S-23: aliases passed to POST /api/v1/routes.
  readonly createdRouteAliases: string[];
  /// S-23: sources passed to POST /api/v1/downloads.
  readonly createdDownloadSources: string[];
  /// Chat ids passed to DELETE /api/v1/chats/<id>.
  readonly deletedChatIds: string[];
  /// Prompt ids passed to DELETE /api/v1/prompts/<id> (W2-10).
  readonly deletedPromptIds: string[];
  /// Benchmark ids passed to DELETE /api/v1/benchmarks/<id> (W2-10).
  readonly deletedBenchmarkIds: string[];
  /// API key ids passed to DELETE /api/v1/keys/<id> (W2-10).
  readonly deletedKeyIds: string[];
  /// Replace the Slots returned by later GET /api/v1/slots calls,
  /// like the real gateway converging to a new Slot list (specs use
  /// this to drive empty -> repopulated transitions across polls).
  setSlots: (slots: Slot[]) => void;
  /// Route patterns registered through `failRoute(..., { handle })`.
  /// The guard exempts Chromium's 500 resource report ONLY for
  /// these deliberate injections (see helpers/guard.ts).
  readonly injectedFailurePatterns: string[];
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function bodyJson(request: Request): Record<string, unknown> | null {
  try {
    const value: unknown = request.postDataJSON();
    return isRecord(value) ? value : null;
  } catch {
    return null;
  }
}

async function fulfillJson(route: Route, body: unknown, status = 200): Promise<void> {
  await route.fulfill({
    status,
    contentType: "application/json",
    body: JSON.stringify(body),
  });
}

function errorEnvelope(message: string, code: string): unknown {
  return { error: { message, type: "smoke_mock", code } };
}

/// Two-delta SSE body for `POST /v1/chat/completions` in the shape
/// `SseDeltaParser` (`src/api.ts`) consumes: `data:` frames carrying
/// OpenAI-style `choices[].delta.content`, then `[DONE]`. Fulfilled
/// as a single chunk — the app's fetch reader accepts that.
function completionSseBody(text: string): string {
  const mid = Math.ceil(text.length / 2);
  const frame = (content: string): string =>
    `data: ${JSON.stringify({ choices: [{ delta: { content } }] })}\n\n`;
  return `${frame(text.slice(0, mid))}${frame(text.slice(mid))}data: [DONE]\n\n`;
}

interface MockRouteCtx {
  route: Route;
  method: string;
  path: string;
  seg: string[];
  query: URLSearchParams;
  body: Record<string, unknown> | null;
}

type MockRouteHandler = (ctx: MockRouteCtx) => Promise<boolean>;

function strField(body: Record<string, unknown> | null, key: string): string | null {
  const value = body?.[key];
  return typeof value === "string" ? value : null;
}

function segIs(ctx: MockRouteCtx, resource: string, length: number): boolean {
  return ctx.seg[2] === resource && ctx.seg.length === length;
}

export async function installMockApi(
  page: Page,
  overrides: MockApiOverrides = {},
): Promise<MockApiHandle> {
  const handle: MockApiHandle = {
    unmocked: [],
    unloadedSlots: [],
    createdRouteAliases: [],
    createdDownloadSources: [],
    deletedChatIds: [],
    deletedPromptIds: [],
    deletedBenchmarkIds: [],
    deletedKeyIds: [],
    injectedFailurePatterns: [],
    // Assigned below, once slotsState exists.
    setSlots: () => undefined,
  };
  // Mutable so a DELETE (Unload) removes the Slot from later GETs,
  // like the real gateway (S-23 confirm-flow specs assert it is gone).
  const slotsState: Slot[] = [...(overrides.slots ?? defaultSlots)];
  handle.setSlots = (slots: Slot[]) => {
    slotsState.length = 0;
    slotsState.push(...slots);
  };
  const chats: ChatRecord[] = [...(overrides.chats ?? [defaultChat])];
  const routes: RouteList = [
    ...(overrides.routes ?? [
      { alias: SMOKE_ROUTE_ALIAS, assignment_name: SMOKE_ROUTE_ALIAS, recipe_id: "recipe-smoke" },
    ]),
  ];
  const prompts: PromptRecord[] = [...(overrides.prompts ?? [defaultPrompt])];
  const benchmarksState: BenchmarkRecord[] = [...(overrides.benchmarks ?? [defaultBenchmark])];
  const keysState: ApiKeyRecord[] = [...(overrides.keys ?? [defaultKey])];
  const messagesByChat = new Map<string, ChatMessageRecord[]>(
    Object.entries(overrides.initialMessages ?? {}),
  );
  let createdChats = 0;
  let messageCounter = 0;

  // The built app references no favicon; answer 204 so a browser
  // favicon probe can never surface as a guard-tripping console 404.
  await page.route("**/favicon.ico", async (route) => {
    await route.fulfill({ status: 204, body: "" });
  });

  // Unmatched `/v1/**` fallback, registered BEFORE the specific
  // completions stub (Playwright runs last-registered handlers
  // first, so completions still wins for its path, and the
  // `/api/v1/**` catch-all registered later still wins for the
  // management namespace). Without it, a request such as
  // `GET /v1/models` matched neither stub, was never recorded in
  // `unmocked`, and escaped to the `vite preview` `/v1` proxy
  // (web/vite.config.ts) — the configured gateway — breaking test
  // isolation. The pathname check keeps `/api/v1/...` matches
  // (the `**/v1/**` glob also matches them) on the management
  // catch-all instead of double-recording them here.
  const recordUnmatchedV1 = async (route: Route): Promise<void> => {
    const request = route.request();
    let pathname = "";
    try {
      pathname = new URL(request.url()).pathname;
    } catch {
      pathname = "";
    }
    if (pathname !== "/v1" && !pathname.startsWith("/v1/")) {
      await route.fallback();
      return;
    }
    handle.unmocked.push(`${request.method()} ${pathname}`);
    await fulfillJson(
      route,
      errorEnvelope(`Unmocked smoke request: ${request.method()} ${pathname}`, "unmocked"),
      404,
    );
  };
  await page.route("**/v1/**", recordUnmatchedV1);
  await page.route("**/v1", recordUnmatchedV1);

  await page.route("**/v1/chat/completions", async (route) => {
    await route.fulfill({
      status: 200,
      contentType: "text/event-stream",
      body: completionSseBody(overrides.completionText ?? SMOKE_REPLY),
    });
  });

  // 7-modality endpoint stubs for the Endpoint Playground. Each
  // answers a POST with canned data; non-POST requests fall through
  // to the `/v1` fallback above so the guard still notices them.
  const mockV1Post = async (
    pattern: string,
    respond: (body: Record<string, unknown> | null) => {
      contentType?: string;
      body: unknown;
    },
  ): Promise<void> => {
    await page.route(pattern, async (route) => {
      if (route.request().method() !== "POST") {
        await route.fallback();
        return;
      }
      const payload = respond(bodyJson(route.request()));
      await route.fulfill({
        status: 200,
        contentType: payload.contentType ?? "application/json",
        body: typeof payload.body === "string" ? payload.body : JSON.stringify(payload.body),
      });
    });
  };
  const smokePngBase64 =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
  await mockV1Post("**/v1/embeddings", (body) => ({
    body: {
      object: "list",
      model: strField(body, "model") ?? SMOKE_ROUTE_ALIAS,
      data: [{ object: "embedding", index: 0, embedding: [0.1, 0.2, 0.3, 0.4] }],
      usage: { prompt_tokens: 2, total_tokens: 2 },
    },
  }));
  await mockV1Post("**/v1/rerank", (body) => {
    const documents = Array.isArray(body?.documents)
      ? body.documents.filter((item): item is string => typeof item === "string")
      : [];
    return {
      body: {
        results: documents.map((document, index) => ({
          index,
          relevance_score: Math.max(0.1, 0.9 - index * 0.2),
          document,
        })),
      },
    };
  });
  await mockV1Post("**/v1/audio/speech", () => ({
    contentType: "audio/mpeg",
    body: "smoke-audio",
  }));
  await mockV1Post("**/v1/audio/transcriptions", () => ({
    body: { text: "Smoke transcription." },
  }));
  await mockV1Post("**/v1/audio/translations", () => ({
    body: { text: "Smoke translation." },
  }));
  await mockV1Post("**/v1/systemone", () => ({
    body: { answer: "smoke decision", confidence: 0.9 },
  }));
  await mockV1Post("**/v1/classify", (body) => {
    const labels = Array.isArray(body?.labels)
      ? body.labels.filter((item): item is string => typeof item === "string")
      : [];
    return { body: { label: labels[0] ?? "smoke", scores: [] } };
  });
  await mockV1Post("**/v1/images/generations", () => ({
    body: { data: [{ b64_json: smokePngBase64 }] },
  }));
  await mockV1Post("**/v1/images/edits", () => ({
    body: { data: [{ b64_json: smokePngBase64 }] },
  }));

  // Per-resource handlers, tried in order; each returns true when it
  // fulfilled the request. Split by resource so no single handler
  // carries the whole dispatch (and each stays simply reviewable).
  const delayMs = async (ms: number | undefined): Promise<void> => {
    if (ms !== undefined) {
      await new Promise((resolve) => setTimeout(resolve, ms));
    }
  };

  const handleTelemetry: MockRouteHandler = async (ctx) => {
    // Telemetry: authenticated fetch stream of SSE `data:` frames
    // (`streamTelemetry` in src/api.ts) — a fulfilled single-chunk
    // event-stream body is indistinguishable from the live gateway
    // stream to the reader, so no in-page EventSource stub exists.
    if (ctx.path === "/api/v1/telemetry/stream" && ctx.method === "GET") {
      await delayMs(overrides.telemetryDelayMs);
      if (overrides.telemetryFailure === true) {
        // Guard exemption for the deliberate 500 (see failRoute).
        handle.injectedFailurePatterns.push("**/api/v1/telemetry/stream");
        await fulfillJson(
          ctx.route,
          errorEnvelope("Smoke injected telemetry failure", "smoke"),
          500,
        );
        return true;
      }
      if (overrides.telemetryCloseAfterFrames !== undefined) {
        const frame = `data: ${JSON.stringify(overrides.telemetry ?? defaultTelemetry)}\n\n`;
        await ctx.route.fulfill({
          status: 200,
          contentType: "text/event-stream",
          body: frame.repeat(overrides.telemetryCloseAfterFrames),
        });
        return true;
      }
      // Default: proxy to the loopback streaming server below so
      // the body stays open like the real gateway's infinite SSE
      // stream (a fulfilled body would close it, which the app now
      // — correctly — surfaces as a stream failure).
      const streamPort = await ensureTelemetryServer();
      await ctx.route.continue({
        url: `http://127.0.0.1:${streamPort}/api/v1/telemetry/stream`,
      });
      return true;
    }
    return false;
  };

  const handleDoctor: MockRouteHandler = async (ctx) => {
    if (ctx.path === "/api/v1/doctor" && ctx.method === "GET") {
      await delayMs(overrides.doctorDelayMs);
      await fulfillJson(ctx.route, overrides.doctor ?? defaultDoctor);
      return true;
    }
    return false;
  };

  // Loopback SSE server for the default telemetry stream: writes
  // one frame immediately, then one per second, never ending the
  // response (the real gateway's unfold stream behaves the same).
  // Started lazily on the first default-stream request (unit-test
  // fake pages never reach it) and closed when the page closes.
  let telemetryServerPort: number | null = null;
  async function ensureTelemetryServer(): Promise<number> {
    if (telemetryServerPort !== null) {
      return telemetryServerPort;
    }
    const server = createServer((req, res) => {
      if (req.method === "OPTIONS") {
        res.writeHead(204);
        res.end();
        return;
      }
      if (req.url?.startsWith("/api/v1/telemetry/stream")) {
        // No CORS headers: route.continue() presents this response
        // as same-origin to the page, so none are needed.
        res.writeHead(200, {
          "Content-Type": "text/event-stream",
          "Cache-Control": "no-cache",
        });
        const frame = `data: ${JSON.stringify(overrides.telemetry ?? defaultTelemetry)}\n\n`;
        res.write(frame);
        const timer = setInterval(() => res.write(frame), 1000);
        req.on("close", () => clearInterval(timer));
        return;
      }
      res.writeHead(404);
      res.end();
    });
    await new Promise<void>((resolve) => {
      server.listen(0, "127.0.0.1", resolve);
    });
    telemetryServerPort = (server.address() as AddressInfo).port;
    page.on("close", () => {
      server.closeAllConnections();
      server.close();
    });
    return telemetryServerPort;
  }

  const handleSlotsList: MockRouteHandler = async (ctx) => {
    if (ctx.path === "/api/v1/slots" && ctx.method === "GET") {
      await delayMs(overrides.slotsDelayMs);
      const envelope: SlotsEnvelope = {
        slots: slotsState,
        tombstones: overrides.tombstones ?? [],
      };
      await fulfillJson(ctx.route, envelope);
      return true;
    }
    return false;
  };

  const handleSlotLogs: MockRouteHandler = async (ctx) => {
    if (!(segIs(ctx, "slots", 5) && ctx.seg[4] === "logs" && ctx.method === "GET")) {
      return false;
    }
    await delayMs(overrides.slotLogsDelayMs);
    const slotId = ctx.seg[3] ?? "";
    const lines = overrides.slotLogLines ?? ["smoke Slot log line"];
    const format = ctx.query.get("format");
    if (format === "json") {
      // #251: finite snapshot mode actually requested by the WebUI.
      const logs: SlotLogsBody = { slot_id: slotId, lines };
      await fulfillJson(ctx.route, logs);
      return true;
    }
    if (format === null || format === "sse") {
      // Default gateway contract: text/event-stream frames
      // `data: {"slot_id":...,"line":...}`, never a JSON body.
      const body =
        lines.map((line) => `data: ${JSON.stringify({ slot_id: slotId, line })}\n\n`).join("") +
        ": keep-alive\n\n";
      await ctx.route.fulfill({
        status: 200,
        contentType: "text/event-stream",
        body,
      });
      return true;
    }
    await fulfillJson(
      ctx.route,
      errorEnvelope(
        "unsupported logs format; use format=json for a snapshot or omit for SSE",
        "invalid_format",
      ),
      400,
    );
    return true;
  };

  const handleSlotActions: MockRouteHandler = async (ctx) => {
    if (segIs(ctx, "slots", 5) && ctx.seg[4] === "pin" && ctx.method === "POST") {
      const pinAck: PinAck = {
        id: ctx.seg[3] ?? "",
        pinned: typeof ctx.body?.pinned === "boolean" ? ctx.body.pinned : true,
      };
      await fulfillJson(ctx.route, pinAck);
      return true;
    }
    if (segIs(ctx, "slots", 4) && ctx.method === "DELETE") {
      const slotId = ctx.seg[3] ?? "";
      handle.unloadedSlots.push(slotId);
      const index = slotsState.findIndex((slot) => slot.id === slotId);
      if (index >= 0) {
        slotsState.splice(index, 1);
      }
      const unloadAck: UnloadAck = { id: slotId, unloaded: true };
      await fulfillJson(ctx.route, unloadAck);
      return true;
    }
    return false;
  };

  const handleRecipesRunners: MockRouteHandler = async (ctx) => {
    if (ctx.path === "/api/v1/recipes" && ctx.method === "GET") {
      await fulfillJson(ctx.route, overrides.recipes ?? defaultRecipes);
      return true;
    }
    if (ctx.path === "/api/v1/runners" && ctx.method === "GET") {
      await fulfillJson(ctx.route, overrides.runners ?? defaultRunners);
      return true;
    }
    return false;
  };

  const handleRoutes: MockRouteHandler = async (ctx) => {
    if (ctx.path === "/api/v1/routes" && ctx.method === "GET") {
      await fulfillJson(ctx.route, routes);
      return true;
    }
    if (ctx.path === "/api/v1/routes" && ctx.method === "POST") {
      const created = {
        alias: strField(ctx.body, "alias") ?? "",
        recipe_ids: Array.isArray(ctx.body?.recipe_ids) ? ctx.body.recipe_ids : [],
      };
      const createdRoute: RouteList[number] = {
        alias: created.alias,
        assignment_name: created.alias,
        recipe_id: (created.recipe_ids as string[])[0],
      };
      handle.createdRouteAliases.push(created.alias);
      routes.push(createdRoute);
      await fulfillJson(ctx.route, createdRoute);
      return true;
    }
    return false;
  };

  const handleDownloads: MockRouteHandler = async (ctx) => {
    if (ctx.path === "/api/v1/downloads" && ctx.method === "GET") {
      await fulfillJson(ctx.route, overrides.downloads ?? []);
      return true;
    }
    if (ctx.path === "/api/v1/downloads" && ctx.method === "POST") {
      const created: DownloadRecord = {
        id: "download-smoke-1",
        recipe_id: strField(ctx.body, "recipe_id"),
        source: strField(ctx.body, "source") ?? "",
        dest_path: "smoke/model.gguf",
        total_bytes: null,
        downloaded_bytes: 0,
        sha256: strField(ctx.body, "sha256"),
        state: "pending",
        created_at: FIXED_TS,
        updated_at: FIXED_TS,
      };
      handle.createdDownloadSources.push(created.source);
      await fulfillJson(ctx.route, created);
      return true;
    }
    return false;
  };

  const handleChats: MockRouteHandler = async (ctx) => {
    if (ctx.path === "/api/v1/chats" && ctx.method === "GET") {
      await fulfillJson(ctx.route, chats);
      return true;
    }
    if (ctx.path === "/api/v1/chats" && ctx.method === "POST") {
      createdChats += 1;
      const created: ChatRecord = {
        id: `chat-created-${createdChats}`,
        title: strField(ctx.body, "title") ?? "Untitled chat",
        route_alias: strField(ctx.body, "route_alias"),
        recipe_id: strField(ctx.body, "recipe_id"),
        created_at: FIXED_TS,
        updated_at: FIXED_TS,
      };
      chats.push(created);
      await fulfillJson(ctx.route, created);
      return true;
    }
    return false;
  };

  const handleChatMessages: MockRouteHandler = async (ctx) => {
    if (!segIs(ctx, "chats", 5) || ctx.seg[4] !== "messages") {
      return false;
    }
    const chatId = ctx.seg[3] ?? "";
    if (ctx.method === "GET") {
      await fulfillJson(ctx.route, messagesByChat.get(chatId) ?? []);
      return true;
    }
    if (ctx.method === "POST") {
      messageCounter += 1;
      const record: ChatMessageRecord = {
        id: `msg-smoke-${messageCounter}`,
        chat_id: chatId,
        role: strField(ctx.body, "role") ?? "user",
        content: strField(ctx.body, "content") ?? "",
        created_at: FIXED_TS + messageCounter,
      };
      const stored = messagesByChat.get(chatId) ?? [];
      stored.push(record);
      messagesByChat.set(chatId, stored);
      await fulfillJson(ctx.route, record);
      return true;
    }
    return false;
  };

  const handleChatGet: MockRouteHandler = async (ctx) => {
    if (!segIs(ctx, "chats", 4) || ctx.method !== "GET") {
      return false;
    }
    const chatId = ctx.seg[3] ?? "";
    await fulfillJson(
      ctx.route,
      chats.find((chat) => chat.id === chatId) ?? { ...defaultChat, id: chatId },
    );
    return true;
  };

  const handleChatUpdate: MockRouteHandler = async (ctx) => {
    if (!segIs(ctx, "chats", 4) || ctx.method !== "PUT") {
      return false;
    }
    const chatId = ctx.seg[3] ?? "";
    const existing = chats.find((chat) => chat.id === chatId) ?? { ...defaultChat, id: chatId };
    const updated: ChatRecord = {
      ...existing,
      title: strField(ctx.body, "title") ?? existing.title,
      route_alias: strField(ctx.body, "route_alias") ?? existing.route_alias,
      recipe_id: strField(ctx.body, "recipe_id") ?? existing.recipe_id,
    };
    const index = chats.findIndex((chat) => chat.id === chatId);
    if (index >= 0) {
      chats[index] = updated;
    }
    await fulfillJson(ctx.route, updated);
    return true;
  };

  const handleChatDelete: MockRouteHandler = async (ctx) => {
    if (!segIs(ctx, "chats", 4) || ctx.method !== "DELETE") {
      return false;
    }
    const chatId = ctx.seg[3] ?? "";
    handle.deletedChatIds.push(chatId);
    const index = chats.findIndex((chat) => chat.id === chatId);
    if (index >= 0) {
      chats.splice(index, 1);
    }
    const chatDeleteAck: DeleteAck = { id: chatId, deleted: true };
    await fulfillJson(ctx.route, chatDeleteAck);
    return true;
  };

  const handlePromptsCollection: MockRouteHandler = async (ctx) => {
    if (ctx.path === "/api/v1/prompts" && ctx.method === "GET") {
      await fulfillJson(ctx.route, prompts);
      return true;
    }
    if (ctx.path === "/api/v1/prompts" && ctx.method === "POST") {
      const created: PromptRecord = {
        id: "prompt-created-1",
        title: strField(ctx.body, "title") ?? "",
        body: strField(ctx.body, "body") ?? "",
        system_prompt: strField(ctx.body, "system_prompt"),
        created_at: FIXED_TS,
        updated_at: FIXED_TS,
      };
      prompts.push(created);
      await fulfillJson(ctx.route, created);
      return true;
    }
    return false;
  };

  const handlePromptGet: MockRouteHandler = async (ctx) => {
    if (!segIs(ctx, "prompts", 4) || ctx.method !== "GET") {
      return false;
    }
    const promptId = ctx.seg[3] ?? "";
    await fulfillJson(
      ctx.route,
      prompts.find((prompt) => prompt.id === promptId) ?? prompts[0] ?? defaultPrompt,
    );
    return true;
  };

  const handlePromptUpdateDelete: MockRouteHandler = async (ctx) => {
    if (!segIs(ctx, "prompts", 4)) {
      return false;
    }
    const promptId = ctx.seg[3] ?? "";
    if (ctx.method === "PUT") {
      const existing = prompts.find((prompt) => prompt.id === promptId) ?? defaultPrompt;
      const updated: PromptRecord = {
        ...existing,
        title: strField(ctx.body, "title") ?? existing.title,
        body: strField(ctx.body, "body") ?? existing.body,
      };
      await fulfillJson(ctx.route, updated);
      return true;
    }
    if (ctx.method === "DELETE") {
      handle.deletedPromptIds.push(promptId);
      const index = prompts.findIndex((prompt) => prompt.id === promptId);
      if (index >= 0) {
        prompts.splice(index, 1);
      }
      const promptDeleteAck: DeleteAck = { id: promptId, deleted: true };
      await fulfillJson(ctx.route, promptDeleteAck);
      return true;
    }
    return false;
  };

  const handleBenchmarks: MockRouteHandler = async (ctx) => {
    if (ctx.path === "/api/v1/benchmarks/gate-report" && ctx.method === "POST") {
      await fulfillJson(ctx.route, overrides.gateReport ?? defaultGateReport);
      return true;
    }
    if (ctx.path === "/api/v1/benchmarks" && ctx.method === "GET") {
      await fulfillJson(ctx.route, benchmarksState);
      return true;
    }
    if (ctx.path === "/api/v1/benchmarks" && ctx.method === "POST") {
      await fulfillJson(ctx.route, { ...defaultBenchmark, id: "benchmark-created-1" });
      return true;
    }
    return handleBenchmarkDelete(ctx);
  };

  const handleBenchmarkDelete: MockRouteHandler = async (ctx) => {
    if (!segIs(ctx, "benchmarks", 4) || ctx.method !== "DELETE") {
      return false;
    }
    const benchmarkId = ctx.seg[3] ?? "";
    handle.deletedBenchmarkIds.push(benchmarkId);
    const index = benchmarksState.findIndex((benchmark) => benchmark.id === benchmarkId);
    if (index >= 0) {
      benchmarksState.splice(index, 1);
    }
    const benchmarkDeleteAck: DeleteAck = { id: benchmarkId, deleted: true };
    await fulfillJson(ctx.route, benchmarkDeleteAck);
    return true;
  };

  const handleKeys: MockRouteHandler = async (ctx) => {
    if (ctx.path === "/api/v1/keys" && ctx.method === "GET") {
      await fulfillJson(ctx.route, keysState);
      return true;
    }
    if (segIs(ctx, "keys", 4) && ctx.method === "DELETE") {
      const keyId = ctx.seg[3] ?? "";
      handle.deletedKeyIds.push(keyId);
      const index = keysState.findIndex((key) => key.id === keyId);
      if (index >= 0) {
        keysState.splice(index, 1);
      }
      const keyDeleteAck: DeleteAck = { id: keyId, deleted: true };
      await fulfillJson(ctx.route, keyDeleteAck);
      return true;
    }
    return false;
  };

  const handleUsage: MockRouteHandler = async (ctx) => {
    if (ctx.path === "/api/v1/usage" && ctx.method === "GET") {
      await fulfillJson(ctx.route, overrides.usage ?? defaultUsage);
      return true;
    }
    return false;
  };

  const handleTunes: MockRouteHandler = async (ctx) => {
    const tunes = overrides.tunes ?? defaultTunes;
    if (ctx.path === "/api/v1/tunes" && ctx.method === "GET") {
      await fulfillJson(ctx.route, tunes);
      return true;
    }
    return handleTuneItem(ctx, tunes);
  };

  const handleTuneItem = async (ctx: MockRouteCtx, tunes: TuneSnapshot[]): Promise<boolean> => {
    if (ctx.seg[2] !== "tunes") {
      return false;
    }
    const id = ctx.seg[3] ?? "";
    if (ctx.seg.length === 4 && ctx.method === "GET") {
      const found = tunes.find((t) => t.id === id);
      if (found === undefined) {
        return false;
      }
      await fulfillJson(ctx.route, found);
      return true;
    }
    if (ctx.seg.length === 4 && ctx.method === "PUT") {
      return handleTunePut(ctx, tunes, id);
    }
    if (ctx.seg.length === 5 && ctx.seg[4] === "restore" && ctx.method === "POST") {
      return handleTuneRestore(ctx, tunes, id);
    }
    return false;
  };

  const handleTuneRestore = async (
    ctx: MockRouteCtx,
    tunes: TuneSnapshot[],
    id: string,
  ): Promise<boolean> => {
    const current = tunes.find((t) => t.id === id);
    if (current === undefined || current.default === null) {
      return false;
    }
    await fulfillJson(ctx.route, {
      ...current,
      active: current.default,
      edited: false,
      default_updated: false,
    });
    return true;
  };

  const handleTunePut = async (
    ctx: MockRouteCtx,
    tunes: TuneSnapshot[],
    id: string,
  ): Promise<boolean> => {
    const body = ctx.body as TuneDocument | null;
    if (body === null || typeof body !== "object") {
      return false;
    }
    const current = tunes.find((t) => t.id === id);
    const active: TuneDocument = { ...body, id };
    const edited =
      current?.default !== null &&
      current?.default !== undefined &&
      JSON.stringify(active) !== JSON.stringify(current.default);
    await fulfillJson(ctx.route, {
      id,
      active,
      default: current?.default ?? active,
      edited,
      default_updated: false,
      seed_stamp: "a".repeat(64),
      quarantined: null,
    });
    return true;
  };

  const defaultAuthStatus: AuthStatus = {
    bind_loopback: true,
    auth_required: false,
    presented_tier: "loopback",
  };
  const handleAuthStatus: MockRouteHandler = async (ctx) => {
    if (ctx.path === "/api/v1/auth/status" && ctx.method === "GET") {
      const override = overrides.authStatus;
      const body =
        typeof override === "function"
          ? override(ctx.route.request())
          : (override ?? defaultAuthStatus);
      await fulfillJson(ctx.route, body);
      return true;
    }
    return false;
  };

  const GIB = 1024 ** 3;
  const defaultMemoryStatus: MemoryStatus = {
    configured_max_bytes: 110 * GIB,
    configured_reserve_bytes: 8 * GIB,
    configured_allocatable_bytes: 102 * GIB,
    live_pool_bytes: 96 * GIB,
    effective_allocatable_bytes: 96 * GIB,
    estimated_used_bytes: 8 * GIB,
    live_used_bytes: 12 * GIB,
    live_total_bytes: 96 * GIB,
    host_ram_gib: 96,
    headroom_bytes: 0,
  };
  const handleMemory: MockRouteHandler = async (ctx) => {
    if (ctx.path === "/api/v1/memory" && ctx.method === "GET") {
      await fulfillJson(ctx.route, overrides.memory ?? defaultMemoryStatus);
      return true;
    }
    return false;
  };
  const connectEndpoints = {
    models: "/v1/models",
    chat_completions: "/v1/chat/completions",
    responses: "/v1/responses",
    messages: "/v1/messages",
    embeddings: "/v1/embeddings",
    rerank: "/v1/rerank",
    audio_speech: "/v1/audio/speech",
    audio_transcriptions: "/v1/audio/transcriptions",
    audio_translations: "/v1/audio/translations",
    images_generations: "/v1/images/generations",
    images_edits: "/v1/images/edits",
    systemone: "/v1/systemone",
    classify: "/v1/classify",
  };
  const handleSettingsStatus: MockRouteHandler = async (ctx) => {
    if (ctx.path === "/api/v1/settings/status" && ctx.method === "GET") {
      await fulfillJson(ctx.route, {
        config_path: "/etc/strixd/config.toml",
        config_readable: true,
        running_port: 8080,
        configured_port: 8080,
        restart_required: false,
        secrets: { ui_token_set: false, api_key_set: false },
        auth: { bind_loopback: true, auth_required: false },
      });
      return true;
    }
    return false;
  };

  const handleLocalScan: MockRouteHandler = async (ctx) => {
    if (ctx.path === "/api/v1/models/scan" && ctx.method === "GET") {
      await fulfillJson(ctx.route, { scan_roots: [], entries: [], errors: [] });
      return true;
    }
    return false;
  };

  let startupModels: StartupModel[] = [{ model: SMOKE_ROUTE_ALIAS, primary: true }];
  const handleStartupModels: MockRouteHandler = async (ctx) => {
    if (ctx.path === "/api/v1/startup-models" && ctx.method === "GET") {
      await fulfillJson(ctx.route, { models: startupModels, outcomes: [] });
      return true;
    }
    if (ctx.path === "/api/v1/startup-models" && ctx.method === "PUT") {
      const rawModels = Array.isArray(ctx.body?.models) ? ctx.body.models : [];
      startupModels = rawModels
        .filter(
          (entry): entry is Record<string, unknown> =>
            typeof entry === "object" && entry !== null && typeof entry.model === "string",
        )
        .map((entry, index) => ({
          model: String(entry.model).trim(),
          ...(entry.primary === true || index === 0 ? { primary: true } : {}),
        }));
      await fulfillJson(ctx.route, { models: startupModels, requires_restart: true });
      return true;
    }
    return false;
  };

  const handleConnect: MockRouteHandler = async (ctx) => {
    if (ctx.path === "/api/v1/connect" && ctx.method === "GET") {
      const base = "http://localhost:4173";
      const records = routes.map((route) => ({
        alias: route.alias,
        assignment_name: route.assignment_name,
        recipe_id: route.recipe_id ?? null,
        engine: "llama-cpp",
        task: "llm",
        openai_base_url: `${base}/v1`,
        anthropic_base_url: base,
        endpoints: connectEndpoints,
        snippets: [
          {
            id: "curl",
            label: "curl",
            language: "bash",
            text: `curl -sS ${base}/v1/chat/completions -d '{"model":"${route.alias}"}'`,
          },
          {
            id: "openai_sdk",
            label: "OpenAI SDK",
            language: "python",
            text: `client.chat.completions.create(model="${route.alias}")`,
          },
        ],
      }));
      await fulfillJson(ctx.route, {
        base_url: base,
        endpoints: connectEndpoints,
        routes: records,
      });
      return true;
    }
    return false;
  };

  const handleRecipeFit: MockRouteHandler = async (ctx) => {
    if (
      ctx.seg.length === 5 &&
      ctx.seg[0] === "api" &&
      ctx.seg[1] === "v1" &&
      ctx.seg[2] === "recipes" &&
      ctx.seg[3] !== undefined &&
      ctx.seg[4] === "fit" &&
      ctx.method === "GET"
    ) {
      const id = decodeURIComponent(ctx.seg[3]);
      const fit = overrides.recipeFits?.[id] ?? {
        recipe_id: id,
        verdict: "fits",
        reason: "fits within the current memory budget",
        need_bytes: 8 * GIB,
        free_bytes: 54 * GIB,
        allocatable_bytes: 96 * GIB,
        context_advisory: null,
      };
      await fulfillJson(ctx.route, fit);
      return true;
    }
    return false;
  };

  const handlers: MockRouteHandler[] = [
    handleAuthStatus,
    handleMemory,
    handleStartupModels,
    handleLocalScan,
    handleSettingsStatus,
    handleConnect,
    handleRecipeFit,
    handleTelemetry,
    handleUsage,
    handleTunes,
    handleDoctor,
    handleSlotsList,
    handleSlotLogs,
    handleSlotActions,
    handleRecipesRunners,
    handleRoutes,
    handleDownloads,
    handleChats,
    handleChatMessages,
    handleChatGet,
    handleChatUpdate,
    handleChatDelete,
    handlePromptsCollection,
    handlePromptGet,
    handlePromptUpdateDelete,
    handleBenchmarks,
    handleKeys,
  ];

  await page.route("**/api/v1/**", async (route) => {
    const request = route.request();
    const url = new URL(request.url());
    const ctx: MockRouteCtx = {
      route,
      method: request.method(),
      path: url.pathname,
      seg: url.pathname.split("/").filter((part) => part.length > 0),
      query: url.searchParams,
      body: bodyJson(request),
    };
    for (const handler of handlers) {
      if (await handler(ctx)) {
        return;
      }
    }
    handle.unmocked.push(`${ctx.method} ${ctx.path}`);
    await fulfillJson(
      route,
      errorEnvelope(`Unmocked smoke request: ${ctx.method} ${ctx.path}`, "unmocked"),
      404,
    );
  });

  return handle;
}

interface FailRouteOptions {
  status?: number;
  message?: string;
  /// The spec's mock handle. When supplied, `pattern` is recorded
  /// in `handle.injectedFailurePatterns` so the guard exempts the
  /// resulting 500 resource report for THIS pattern only — an
  /// unregistered 500 to the same namespace still trips the guard.
  handle?: MockApiHandle;
}

/// Failure injection: register AFTER `installMockApi` (Playwright
/// runs the last-registered matching handler first, so this stub
/// wins). Answers with the gateway management error envelope
/// `{error:{message,type,code}}` so views render their QueryError.
export async function failRoute(
  page: Page,
  pattern: string,
  options: FailRouteOptions = {},
): Promise<void> {
  const status = options.status ?? 500;
  const message = options.message ?? `Smoke injected failure (${status})`;
  options.handle?.injectedFailurePatterns.push(pattern);
  await page.route(pattern, async (route) => {
    await fulfillJson(route, errorEnvelope(message, "smoke_injected"), status);
  });
}
