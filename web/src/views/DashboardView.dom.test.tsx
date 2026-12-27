import { afterEach, describe, expect, test } from "bun:test";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { authHeaderWord, doctorHeaderWord } from "../App";
import type { DoctorReport, Slot, SlotTombstone } from "../api";
import { click, mount, settle } from "../test/mount";
import { DeadSlotsPanel, DoctorBanner, MemoryBudgetPanel, SlotCard } from "./DashboardView";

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
