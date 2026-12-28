import { jsonResponse, smokeRunnersManifest } from "./fixtures";

export const GATE_SHA = "a".repeat(64);
export const GATE_LANE = "rocm-gfx1151";
export const GATE_DEVICE = "card0";
export const GATE_WORKLOAD = { kind: "chat", prompt_tokens: 128, gen_tokens: 64 };
export const GATE_WORKLOAD_JSON = JSON.stringify(GATE_WORKLOAD);
export const GATE_CORRECTNESS = { prompt: "2+2?", passed: true, budget_tokens: 64 };

export const validGateReportPayload = {
  runner_id: "gufo-rocm-gfx1151",
  version: "1.2.3",
  sha256: GATE_SHA,
  url: "https://example.com/gufo.deb",
  result: "pass",
  outcome: "ok",
  lane: GATE_LANE,
  device: GATE_DEVICE,
  workload: GATE_WORKLOAD,
  correctness: GATE_CORRECTNESS,
  runner_image_digest: GATE_SHA,
};

const gateRoutesResponse = [
  { alias: "smoke-route", assignment_name: "smoke-route", recipe_id: "recipe-smoke" },
];

const gateRunnersResponse = smokeRunnersManifest({
  version: "v1.0.0",
  url: "https://example.invalid/runner-smoke.deb",
  sha256: GATE_SHA,
});

export function benchmarkGateFetch(
  onGateReport: (body: Record<string, unknown>) => Response,
  runners: ReturnType<typeof smokeRunnersManifest> = gateRunnersResponse,
): typeof fetch {
  return ((input: unknown, init?: RequestInit): Promise<Response> => {
    try {
      const url = String(input);
      if (url.includes("/api/v1/benchmarks/gate-report")) {
        const rawBody = init?.body;
        const body =
          typeof rawBody === "string" ? (JSON.parse(rawBody) as Record<string, unknown>) : {};
        return Promise.resolve(onGateReport(body));
      }
      if (url.includes("/api/v1/routes")) {
        return Promise.resolve(jsonResponse(gateRoutesResponse));
      }
      if (url.includes("/api/v1/runners")) {
        return Promise.resolve(jsonResponse(runners));
      }
      return Promise.resolve(jsonResponse([]));
    } catch (error: unknown) {
      return Promise.reject(error instanceof Error ? error : new Error(String(error)));
    }
  }) as unknown as typeof fetch;
}
