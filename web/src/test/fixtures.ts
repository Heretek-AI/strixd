import type { AuthStatus, DoctorReport, UsageRollup } from "../api";
import { clearToken } from "../lib/token";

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

export function installMemoryStorage(): void {
  const globalStore = globalThis as unknown as Record<string, unknown>;
  globalStore.localStorage = memoryStorage();
  globalStore.sessionStorage = memoryStorage();
  clearToken();
}

export function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  });
}

type DoctorCheck = DoctorReport["checks"][number];

export function doctorCheck(
  name: string,
  id: string,
  detail: string,
  overrides: Partial<DoctorCheck> = {},
): DoctorCheck {
  return {
    name,
    id,
    status: "pass",
    severity: "ok",
    confidence: "high",
    detail,
    evidence: [],
    next_steps: [],
    fixable: false,
    ...overrides,
  };
}

export function doctorReport(amdCard: string | null, checks: DoctorCheck[]): DoctorReport {
  return {
    checks,
    ok: checks.every((check) => check.status !== "fail"),
    amd_card: amdCard,
  };
}

export function authStatus(overrides: Partial<AuthStatus> = {}): AuthStatus {
  return {
    bind_loopback: false,
    auth_required: true,
    presented_tier: "unauthenticated",
    ...overrides,
  };
}

export const emptyUsageRollup: UsageRollup = {
  sample_count: 0,
  ok_count: 0,
  error_count: 0,
  cancelled_count: 0,
  prompt_tokens: 0,
  completion_tokens: 0,
  total_tokens: 0,
  upstream_count: 0,
  unknown_count: 0,
  avg_ttft_ms: null,
  avg_duration_ms: null,
  tokens_source: "upstream",
  buckets: [],
  bucket_ms: 86_400_000,
};

export function smokeRunnersManifest(
  nightly: {
    version: string;
    url: string;
    sha256?: string;
  } | null,
) {
  return {
    schema: "strixd.runners.v1",
    rocm_base: {
      target: "gfx1151",
      source_index: "smoke",
      channels: { nightly: null, verified: null },
    },
    runners: [
      {
        id: "runner-smoke",
        engine: "llama-cpp",
        upstream_repo: "smoke/upstream",
        configuration: "smoke config",
        recipe_dir: "recipes/smoke",
        supports: { draft_kinds: [], accel: "accel0" },
        channels: { nightly, verified: null },
      },
    ],
  };
}
