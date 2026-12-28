import { describe, expect, test } from "bun:test";
import { slotLogsHref, viewHref } from "./links";

// S-22 (issue #47): links.ts is the sole internal cross-link
// builder; these pin its output shapes (route.ts owns encoding).

describe("viewHref", () => {
  test("builds view, view/id, and view?params hrefs", () => {
    expect(viewHref("logs")).toBe("#/logs");
    expect(viewHref("logs", "slot-1")).toBe("#/logs/slot-1");
    expect(viewHref("logs", undefined, { slot: "slot-1" })).toBe("#/logs?slot=slot-1");
    expect(viewHref("logs", "slot-1", { slot: "slot-1" })).toBe("#/logs/slot-1?slot=slot-1");
  });
});

describe("slotLogsHref", () => {
  test("carries the Slot id into Logs", () => {
    expect(slotLogsHref("slot-smoke-1")).toBe("#/logs?slot=slot-smoke-1");
    expect(slotLogsHref("a b")).toBe("#/logs?slot=a+b");
  });
});
