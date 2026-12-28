import { describe, expect, test } from "bun:test";
import { AREAS } from "./areas";
import { VIEW_NAMES } from "./route";

// S-22 (issue #47) registry contract: AREAS is the single nav/view
// source, so its names must stay in lockstep with route.ts's parse
// allowlist (VIEW_NAMES) and its labels must remain the pre-S-22
// NAV_ITEMS labels, verbatim.

describe("AREAS registry", () => {
  test("names match the route allowlist in the same order", () => {
    expect(AREAS.map((area) => area.name)).toEqual([...VIEW_NAMES]);
  });

  test("labels are the previous nav labels, verbatim", () => {
    expect(AREAS.map((area) => area.label)).toEqual([
      "Dashboard",
      "Models & Recipes",
      "Playground",
      "Runners",
      "Routes & API",
      "Tunes",
      "Logs",
      "Benchmarks",
    ]);
  });

  test("out-of-scope Chat and Prompt Library areas are pruned (#255)", () => {
    const names: readonly string[] = AREAS.map((area) => area.name);
    expect(names).not.toContain("chat");
    expect(names).not.toContain("prompts");
    expect(VIEW_NAMES as readonly string[]).not.toContain("chat");
    expect(VIEW_NAMES as readonly string[]).not.toContain("prompts");
  });

  test("every area carries a renderable view component", () => {
    for (const area of AREAS) {
      expect(typeof area.View).toBe("function");
    }
  });
});
