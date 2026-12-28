import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { jsonResponse, smokeRunnersManifest } from "../test/fixtures";
import {
  benchmarkGateFetch,
  GATE_CORRECTNESS,
  GATE_DEVICE,
  GATE_LANE,
  GATE_SHA,
  GATE_WORKLOAD,
  GATE_WORKLOAD_JSON,
} from "../test/gateFixtures";
import {
  fieldByLabel,
  setControlValue as setFieldValue,
  stubObjectUrl,
  submitFormElement,
  withClient,
} from "../test/helpers";
import { click, mount, settle } from "../test/mount";
import { BenchmarksView } from "./BenchmarksView";

async function submitExportForm(container: HTMLElement): Promise<void> {
  const form = [...container.querySelectorAll("form")].find((candidate) =>
    candidate.textContent?.includes("Export verified gate report"),
  );
  if (form === undefined) {
    throw new Error("gate export form not found");
  }
  await submitFormElement(form);
}

describe("BenchmarksView gate-report export (#259)", () => {
  const originalFetch = globalThis.fetch;
  let restoreUrl = () => {};

  beforeEach(() => {
    restoreUrl = stubObjectUrl("blob:benchmark-gate-report");
  });

  afterEach(() => {
    globalThis.fetch = originalFetch;
    restoreUrl();
  });

  test("pass export sends S-38 evidence fields and renders the echoed report", async () => {
    const posted: Record<string, unknown>[] = [];
    globalThis.fetch = benchmarkGateFetch((body) => {
      posted.push(body);
      return jsonResponse({
        schema: "strixd.verified-gate.v1",
        evaluated_at: "2026-12-28T00:00:00+00:00",
        ...body,
      });
    });

    const view = mount(withClient(<BenchmarksView />));
    try {
      await settle();
      const exportButton = [...view.container.querySelectorAll("button")].find(
        (button) => button.textContent === "Export gate report",
      ) as HTMLButtonElement;
      expect(exportButton).toBeDefined();
      const passButton = [...view.container.querySelectorAll("button")].find(
        (button) => button.textContent === "Pass",
      ) as HTMLButtonElement;
      click(passButton);
      await settle();

      // Pass without evidence is refused client-side before any POST.
      await submitExportForm(view.container);
      await settle();
      expect(posted).toHaveLength(0);
      expect(view.container.textContent).toContain("Lane is required");

      setFieldValue(fieldByLabel(view.container, "Gate lane"), GATE_LANE);
      setFieldValue(fieldByLabel(view.container, "Gate device"), GATE_DEVICE);
      setFieldValue(fieldByLabel(view.container, "Gate workload JSON"), GATE_WORKLOAD_JSON);
      setFieldValue(fieldByLabel(view.container, "Correctness prompt"), GATE_CORRECTNESS.prompt);
      setFieldValue(
        fieldByLabel(view.container, "Correctness budget tokens"),
        String(GATE_CORRECTNESS.budget_tokens),
      );
      const passedBox = view.container.querySelector(
        '[aria-label="Correctness passed"]',
      ) as HTMLInputElement;
      click(passedBox);
      await settle();
      expect((fieldByLabel(view.container, "Runner image digest") as HTMLInputElement).value).toBe(
        GATE_SHA,
      );
      expect(exportButton.disabled).toBe(false);

      await submitExportForm(view.container);
      await settle();
      expect(posted).toHaveLength(1);
      const payload = posted[0] ?? {};
      expect(payload.result).toBe("pass");
      expect(payload.outcome).toBe("ok");
      expect(payload.lane).toBe(GATE_LANE);
      expect(payload.device).toBe(GATE_DEVICE);
      expect(payload.workload).toEqual(GATE_WORKLOAD);
      expect(payload.correctness).toEqual(GATE_CORRECTNESS);
      expect(payload.runner_image_digest).toBe(GATE_SHA);
      expect(view.container.textContent).toContain("Gate report preview");
      expect(view.container.textContent).toContain("runner_image_digest");
    } finally {
      view.unmount();
    }
  });

  test("changing the Runner resets correctness confirmation and digest", async () => {
    const secondSha = "b".repeat(64);
    const runners = smokeRunnersManifest({
      version: "v1.0.0",
      url: "https://example.invalid/runner-smoke.deb",
      sha256: GATE_SHA,
    });
    const secondRunner = runners.runners[0];
    if (secondRunner === undefined) {
      throw new Error("smoke runners fixture missing entry");
    }
    runners.runners.push({
      ...secondRunner,
      id: "runner-second",
      channels: {
        nightly: {
          version: "v2.0.0",
          url: "https://example.invalid/runner-second.deb",
          sha256: secondSha,
        },
        verified: null,
      },
    });
    globalThis.fetch = benchmarkGateFetch(() => jsonResponse({}), runners);

    const view = mount(withClient(<BenchmarksView />));
    try {
      await settle();
      setFieldValue(fieldByLabel(view.container, "Gate lane"), GATE_LANE);
      setFieldValue(fieldByLabel(view.container, "Gate device"), GATE_DEVICE);
      setFieldValue(fieldByLabel(view.container, "Gate workload JSON"), GATE_WORKLOAD_JSON);
      setFieldValue(fieldByLabel(view.container, "Correctness prompt"), GATE_CORRECTNESS.prompt);
      setFieldValue(
        fieldByLabel(view.container, "Correctness budget tokens"),
        String(GATE_CORRECTNESS.budget_tokens),
      );
      const passedBox = view.container.querySelector(
        '[aria-label="Correctness passed"]',
      ) as HTMLInputElement;
      click(passedBox);
      await settle();
      expect(passedBox.checked).toBe(true);
      expect((fieldByLabel(view.container, "Runner image digest") as HTMLInputElement).value).toBe(
        GATE_SHA,
      );

      setFieldValue(fieldByLabel(view.container, "Gate Runner"), "runner-second");
      await settle();
      expect((fieldByLabel(view.container, "Runner image digest") as HTMLInputElement).value).toBe(
        secondSha,
      );
      expect(passedBox.checked).toBe(false);
    } finally {
      view.unmount();
    }
  });

  test("malformed workload JSON is rejected before posting", async () => {
    let posts = 0;
    globalThis.fetch = benchmarkGateFetch(() => {
      posts += 1;
      return jsonResponse({});
    });

    const view = mount(withClient(<BenchmarksView />));
    try {
      await settle();
      setFieldValue(fieldByLabel(view.container, "Gate workload JSON"), "[1,2,3]");
      await submitExportForm(view.container);
      await settle();
      expect(posts).toBe(0);
      expect(view.container.textContent).toContain("Workload must be a JSON object.");
    } finally {
      view.unmount();
    }
  });
});
