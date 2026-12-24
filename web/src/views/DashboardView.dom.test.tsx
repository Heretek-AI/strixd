import { afterEach, describe, expect, test } from "bun:test";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { doctorHeaderWord } from "../App";
import type { DoctorReport, Slot } from "../api";
import { click, mount, settle } from "../test/mount";
import { DoctorBanner, MemoryBudgetPanel, SlotCard } from "./DashboardView";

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
    ).toBe("Gateway · Doctor checks pass");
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
