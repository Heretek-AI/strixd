import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { authHeaderWord, doctorHeaderWord } from "../App";
import type { DoctorReport, Slot, SlotTombstone } from "../api";
import { clearToken, saveToken } from "../lib/token";
import { click, mount, settle } from "../test/mount";
import {
  DashboardView,
  DeadSlotsPanel,
  DoctorBanner,
  MemoryBudgetPanel,
  SlotCard,
} from "./DashboardView";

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

function check(name: string, status: "pass" | "warn" | "fail") {
  return {
    name,
    id: name,
    status,
    severity: status === "fail" ? "critical" : "ok",
    confidence: "high",
    detail: "",
    evidence: [],
    next_steps: [],
    fixable: false,
  } as DoctorReport["checks"][number];
}

function reportWith(...checks: DoctorReport["checks"]): DoctorReport {
  return {
    ok: checks.every((c) => c.status !== "fail"),
    amd_card: "card1",
    checks,
  };
}

describe("DoctorBanner severities", () => {
  test("pass renders the ok section", async () => {
    const view = mount(<DoctorBanner report={reportWith(check("kfd", "pass"))} />);
    try {
      await settle();
      expect(view.container.textContent).toContain("Doctor checks pass");
    } finally {
      view.unmount();
    }
  });

  test("warn renders the warning alert naming the check", async () => {
    const view = mount(<DoctorBanner report={reportWith(check("ttm", "warn"))} />);
    try {
      await settle();
      const alert = view.container.querySelector('[role="alert"]');
      expect(alert?.textContent).toContain("ttm");
      expect(alert?.querySelector('a[href*="logs"]')).not.toBeNull();
    } finally {
      view.unmount();
    }
  });

  test("fail renders the failing alert naming the check", async () => {
    const view = mount(<DoctorBanner report={reportWith(check("kfd", "fail"))} />);
    try {
      await settle();
      const alert = view.container.querySelector('[role="alert"]');
      expect(alert?.textContent).toContain("kfd");
      expect(alert?.querySelector('a[href*="logs"]')).not.toBeNull();
    } finally {
      view.unmount();
    }
  });
});

const SLOT: Slot = {
  id: "slot-1",
  recipe_id: "llama",
  engine: "llama-cpp",
  state: "running",
  pinned: false,
  estimated_ram_bytes: 1_000_000,
  last_used_at_unix_ms: 0,
};

function withClient(element: React.ReactElement) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  });
  return <QueryClientProvider client={client}>{element}</QueryClientProvider>;
}

describe("SlotCard pin mutation", () => {
  const originalFetch = globalThis.fetch;
  afterEach(() => {
    globalThis.fetch = originalFetch;
  });

  test("pin button disables while the mutation is pending", async () => {
    globalThis.fetch = (() => new Promise<Response>(() => {})) as unknown as typeof fetch;
    const view = mount(withClient(<SlotCard slot={SLOT} />));
    try {
      const pin = [...view.container.querySelectorAll("button")].find((b) =>
        b.textContent?.includes("Pin"),
      ) as HTMLButtonElement;
      expect(pin).toBeTruthy();
      expect(pin.disabled).toBe(false);
      click(pin);
      await settle(10);
      expect(pin.disabled).toBe(true);
    } finally {
      view.unmount();
    }
  });

  test("pin failure renders the action error and re-enables", async () => {
    globalThis.fetch = (async () =>
      ({
        ok: false,
        status: 500,
        json: async () => ({
          error: { message: "pin broke", type: "api_error", code: "internal" },
        }),
      }) as Response) as unknown as typeof fetch;
    const view = mount(withClient(<SlotCard slot={SLOT} />));
    try {
      const pin = [...view.container.querySelectorAll("button")].find((b) =>
        b.textContent?.includes("Pin"),
      ) as HTMLButtonElement;
      click(pin);
      await settle();
      expect(view.container.textContent).toContain("pin broke");
      expect(pin.disabled).toBe(false);
    } finally {
      view.unmount();
    }
  });
});

describe("doctorHeaderWord", () => {
  test("maps query states to honest header words", () => {
    expect(doctorHeaderWord({ isPending: true, isError: false, data: undefined })).toBe(
      "Gateway · Checking…",
    );
    expect(doctorHeaderWord({ isPending: false, isError: true, data: undefined })).toBe(
      "Gateway · Doctor unreachable",
    );
    expect(
      doctorHeaderWord({
        isPending: false,
        isError: false,
        data: reportWith(check("kfd", "fail")),
      }),
    ).toBe("Gateway · Doctor failing");
    expect(
      doctorHeaderWord({
        isPending: false,
        isError: false,
        data: reportWith(check("ttm", "warn")),
      }),
    ).toBe("Gateway · Doctor warnings");
    expect(
      doctorHeaderWord({
        isPending: false,
        isError: false,
        data: reportWith(check("kfd", "pass")),
      }),
    ).toBe("Gateway · checks pass");
  });
});

describe("authHeaderWord", () => {
  test("maps access posture to honest header labels", () => {
    expect(authHeaderWord(undefined, true)).toBe("Checking…");
    expect(authHeaderWord(undefined, false)).toBe("Auth unknown");
    expect(
      authHeaderWord(
        { bind_loopback: true, auth_required: false, presented_tier: "loopback" },
        false,
      ),
    ).toBe("Local access");
    expect(
      authHeaderWord(
        { bind_loopback: false, auth_required: true, presented_tier: "ui_token" },
        false,
      ),
    ).toBe("Signed in");
    expect(
      authHeaderWord(
        { bind_loopback: false, auth_required: true, presented_tier: "api_key" },
        false,
      ),
    ).toBe("API key");
    expect(
      authHeaderWord(
        { bind_loopback: false, auth_required: true, presented_tier: "api_key_admin" },
        false,
      ),
    ).toBe("Admin key");
    expect(
      authHeaderWord(
        { bind_loopback: false, auth_required: true, presented_tier: "unauthenticated" },
        false,
      ),
    ).toBe("Sign in");
  });
});

describe("MemoryBudgetPanel segmented bar", () => {
  test("renders per-Slot segments with named estimated legend", async () => {
    const view = mount(
      <MemoryBudgetPanel
        slots={[SLOT, { ...SLOT, id: "slot-2", estimated_ram_bytes: 3_000_000 }]}
        isPending={false}
        isError={false}
        error={null}
        onRetry={() => {}}
      />,
    );
    try {
      await settle();
      expect(view.container.textContent).toContain("estimated across 2 Slots");
      expect(view.container.textContent).toContain("slot-1");
      expect(view.container.textContent).toContain("slot-2");
      const bar = view.container.querySelector('[role="img"]');
      expect(bar?.getAttribute("aria-label")).toContain("slot-1");
      expect(bar?.children.length).toBe(2);
    } finally {
      view.unmount();
    }
  });
});

describe("SlotCard failure surfacing (S-77)", () => {
  test("stalled badge, breaker badges, and Logs deep link render for a live Slot", async () => {
    const slot: Slot = {
      ...SLOT,
      stalled: true,
      breaker: {
        slot_id: "slot-1",
        failures: 2,
        parked: false,
        retry_after_secs: 42,
        last_failure_ms: 1_700_000_000_000,
      },
    };
    const view = mount(withClient(<SlotCard slot={slot} />));
    try {
      await settle();
      expect(view.container.textContent).toContain("stalled — health probes failing");
      expect(view.container.textContent).toContain(
        "Crash-loop breaker backoff — retry in 42s (2 load failures)",
      );
      const logs = view.container.querySelector('a[href="#/logs?slot=slot-1"]');
      expect(logs).not.toBeNull();
      expect(logs?.textContent).toContain("Logs");
      // Distinct accessible name so the nav "Logs" link stays
      // unambiguous (failure-injection e2e regression).
      expect(logs?.getAttribute("aria-label")).toBe("Logs for Slot slot-1");
    } finally {
      view.unmount();
    }
  });

  test("parked and half-open breaker copy mirrors the gate states", async () => {
    const parked = mount(
      withClient(
        <SlotCard
          slot={{
            ...SLOT,
            breaker: {
              slot_id: "slot-1",
              failures: 5,
              parked: true,
              retry_after_secs: 300,
              last_failure_ms: 1_700_000_000_000,
            },
          }}
        />,
      ),
    );
    try {
      await settle();
      expect(parked.container.textContent).toContain("Crash-loop breaker parked (5 load failures)");
    } finally {
      parked.unmount();
    }
    const halfOpen = mount(
      withClient(
        <SlotCard
          slot={{
            ...SLOT,
            breaker: {
              slot_id: "slot-1",
              failures: 1,
              parked: false,
              retry_after_secs: null,
              last_failure_ms: 1_700_000_000_000,
            },
          }}
        />,
      ),
    );
    try {
      await settle();
      expect(halfOpen.container.textContent).toContain(
        "Crash-loop breaker: 1 load failures (retry allowed)",
      );
    } finally {
      halfOpen.unmount();
    }
  });

  test("breaker null (unknown) renders no breaker badge at all", async () => {
    const view = mount(withClient(<SlotCard slot={{ ...SLOT, breaker: null }} />));
    try {
      await settle();
      expect(view.container.textContent).not.toContain("Crash-loop breaker");
      expect(view.container.textContent).not.toContain("stalled — health probes failing");
    } finally {
      view.unmount();
    }
  });

  test("failed Slot shows failure_reason, no live actions, no Logs link", async () => {
    const view = mount(
      withClient(
        <SlotCard slot={{ ...SLOT, state: "failed", failure_reason: "daemon_restart" }} />,
      ),
    );
    try {
      await settle();
      expect(view.container.textContent).toContain("Failed: daemon_restart");
      expect(view.container.textContent).toContain("Logs no longer available");
      const buttons = [...view.container.querySelectorAll("button")].map((b) => b.textContent);
      expect(buttons.some((text) => text?.includes("Pin"))).toBe(false);
      expect(buttons.some((text) => text?.includes("Unload"))).toBe(false);
      expect(view.container.querySelector('a[href*="logs"]')).toBeNull();
    } finally {
      view.unmount();
    }
  });
});

describe("DeadSlotsPanel (S-77)", () => {
  const TOMBSTONE: SlotTombstone = {
    slot_id: "slot-dead",
    recipe_id: "recipes/test",
    last_error: "child exited: exit status: 1",
    died_at_ms: 1_700_000_500_000,
    exit_status: "exit status: 1",
    flap_count: 3,
  };

  test("renders tombstone fields with flap count and no Logs link", async () => {
    const view = mount(<DeadSlotsPanel tombstones={[TOMBSTONE]} />);
    try {
      await settle();
      expect(view.container.textContent).toContain("slot-dead");
      expect(view.container.textContent).toContain("recipes/test");
      expect(view.container.textContent).toContain("child exited: exit status: 1");
      expect(view.container.textContent).toContain("flap count 3");
      expect(view.container.textContent).toContain("Logs no longer available");
      expect(view.container.querySelector('a[href*="logs"]')).toBeNull();
    } finally {
      view.unmount();
    }
  });

  test("renders nothing when there are no tombstones", async () => {
    const view = mount(<DeadSlotsPanel tombstones={[]} />);
    try {
      await settle();
      expect(view.container.textContent).toBe("");
    } finally {
      view.unmount();
    }
  });
});

describe("Dashboard telemetry re-auth (#254)", () => {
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

  test("a token change restarts the telemetry stream with the new bearer", async () => {
    saveToken("inference-key");
    const telemetryAuthHeaders: string[] = [];
    const json = (body: unknown, status = 200) =>
      new Response(JSON.stringify(body), {
        status,
        headers: { "content-type": "application/json" },
      });
    const fixtures: Record<string, unknown> = {
      "/api/v1/doctor": {
        checks: [
          {
            name: "AMD card",
            id: "amd_gpu_card",
            status: "pass",
            severity: "ok",
            confidence: "high",
            detail: "found AMD card card0 (vendor 0x1002, gfx1151)",
            evidence: [],
            next_steps: [],
            fixable: false,
          },
        ],
        ok: true,
        amd_card: "card0",
      },
      "/api/v1/memory": {
        configured_max_bytes: 1000,
        configured_reserve_bytes: 100,
        configured_allocatable_bytes: 900,
        live_pool_bytes: 1000,
        effective_allocatable_bytes: 900,
        estimated_used_bytes: 0,
        live_used_bytes: 0,
        live_total_bytes: 1000,
        host_ram_gib: 96,
        headroom_bytes: 0,
      },
      "/api/v1/slots": { slots: [], tombstones: [] },
      "/api/v1/usage": {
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
      },
    };
    const telemetryFrame = {
      gpu_busy_percent: 12,
      vram_used_bytes: 1024,
      gtt_used_bytes: 512,
      edge_temp_millicelsius: 55_000,
      vram_total_bytes: 2048,
      gtt_total_bytes: 2048,
      junction_temp_millicelsius: 65_000,
      sclk_mhz: 2900,
    };
    globalThis.fetch = (async (input: unknown, init?: RequestInit) => {
      const url = String(input);
      if (url.includes("/api/v1/telemetry/stream")) {
        telemetryAuthHeaders.push(new Headers(init?.headers).get("authorization") ?? "");
        if (telemetryAuthHeaders.length === 1) {
          return json({ error: { message: "forbidden", type: "auth", code: "forbidden" } }, 403);
        }
        return new Response(`data: ${JSON.stringify(telemetryFrame)}\n\n`, {
          status: 200,
          headers: { "content-type": "text/event-stream" },
        });
      }
      const fixtureKey = Object.keys(fixtures).find((path) => url.includes(path));
      return json(fixtureKey === undefined ? [] : fixtures[fixtureKey]);
    }) as unknown as typeof fetch;

    const view = mount(withClient(<DashboardView />));
    try {
      await settle();
      expect(view.container.textContent).toContain(
        "Telemetry unavailable: Telemetry request failed (403)",
      );
      act(() => {
        saveToken("ui-token");
      });
      await settle();
      expect(telemetryAuthHeaders).toEqual(["Bearer inference-key", "Bearer ui-token"]);
      expect(view.container.textContent).toContain("12%");
      expect(view.container.textContent).not.toContain("Telemetry unavailable");
    } finally {
      view.unmount();
    }
  });
});
