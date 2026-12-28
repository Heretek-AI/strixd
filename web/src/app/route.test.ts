import { describe, expect, test } from "bun:test";
import { parseHash, type Route, toHash, VIEW_NAMES } from "./route";

// S-22 (issue #47) route contract. The cases below pin the
// documented decisions in route.ts: empty hash => dashboard (not a
// fallback), unknown view / extra segments => dashboard fallback
// with params dropped, malformed %-escapes fall back to the raw
// segment, trailing slashes normalized.

describe("parseHash", () => {
  test("empty hashes land on dashboard without the fallback flag", () => {
    const expected: Route = { view: "dashboard", params: {} };
    expect(parseHash("")).toEqual(expected);
    expect(parseHash("#")).toEqual(expected);
    expect(parseHash("#/")).toEqual(expected);
  });

  test("parses bare views for every registered name", () => {
    for (const view of VIEW_NAMES) {
      expect(parseHash(`#/${view}`)).toEqual({ view, params: {} });
    }
  });

  test("parses a single id segment and trailing slashes", () => {
    expect(parseHash("#/logs/slot-1")).toEqual({
      view: "logs",
      id: "slot-1",
      params: {},
    });
    expect(parseHash("#/logs/slot-1/")).toEqual({
      view: "logs",
      id: "slot-1",
      params: {},
    });
    expect(parseHash("#/logs///")).toEqual({ view: "logs", params: {} });
  });

  test("parses and decodes query params (last duplicate wins)", () => {
    expect(parseHash("#/logs?slot=slot-1")).toEqual({
      view: "logs",
      params: { slot: "slot-1" },
    });
    expect(parseHash("#/logs/slot-1?slot=slot-1")).toEqual({
      view: "logs",
      id: "slot-1",
      params: { slot: "slot-1" },
    });
    expect(parseHash("#/logs?x=1&x=2")).toEqual({ view: "logs", params: { x: "2" } });
    expect(parseHash("#/logs?slot=a+b%26c%3Dd")).toEqual({
      view: "logs",
      params: { slot: "a b&c=d" },
    });
    expect(parseHash("#/logs?slot=")).toEqual({
      view: "logs",
      params: { slot: "" },
    });
  });

  test("preserves __proto__ as an own param (last wins, no setter, survives toHash)", () => {
    // Regression (CodeQL js/remote-property-injection + CR):
    // params[key] = value invoked the inherited __proto__ setter
    // and silently dropped the parameter on serialization.
    const route = parseHash("#/logs?__proto__=first&x=1&__proto__=second");
    expect(Object.hasOwn(route.params, "__proto__")).toBe(true);
    expect(route.params.__proto__).toBe("second");
    expect(Object.getPrototypeOf(route.params)).toBe(Object.prototype);
    expect(({} as Record<string, string>).x).toBeUndefined();
    expect(toHash(route)).toBe("#/logs?__proto__=second&x=1");
    expect(parseHash(toHash(route)).params.__proto__).toBe("second");
  });

  test("decodes id segments, falling back to raw on malformed escapes", () => {
    expect(parseHash("#/logs/a%20b")).toEqual({ view: "logs", id: "a b", params: {} });
    expect(parseHash("#/logs/%zz")).toEqual({ view: "logs", id: "%zz", params: {} });
  });

  test("unknown views fall back to dashboard and drop params/id", () => {
    const expected: Route = { view: "dashboard", params: {}, fallback: true };
    expect(parseHash("#/bogus")).toEqual(expected);
    expect(parseHash("#/bogus?slot=slot-1")).toEqual(expected);
    expect(parseHash("#/bogus/some-id?slot=slot-1")).toEqual(expected);
    expect(parseHash("#/%zz")).toEqual(expected);
  });

  test("removed chat/prompts views fall back to dashboard like any unknown view (#255)", () => {
    const expected: Route = { view: "dashboard", params: {}, fallback: true };
    expect(parseHash("#/chat")).toEqual(expected);
    expect(parseHash("#/chat/chat-1")).toEqual(expected);
    expect(parseHash("#/chat?prompt=p1")).toEqual(expected);
    expect(parseHash("#/prompts")).toEqual(expected);
    expect(parseHash("#/prompts/prompt-1")).toEqual(expected);
  });

  test("extra segments beyond id fall back to dashboard", () => {
    expect(parseHash("#/logs/a/b")).toEqual({
      view: "dashboard",
      params: {},
      fallback: true,
    });
    expect(parseHash("#/logs/a/b?slot=slot-1")).toEqual({
      view: "dashboard",
      params: {},
      fallback: true,
    });
  });
});

describe("toHash", () => {
  test("builds minimal forms (no trailing ? or / when absent)", () => {
    expect(toHash({ view: "dashboard" })).toBe("#/dashboard");
    expect(toHash({ view: "logs", params: {} })).toBe("#/logs");
    expect(toHash({ view: "logs", id: "" })).toBe("#/logs");
    expect(toHash({ view: "logs", id: "slot-1" })).toBe("#/logs/slot-1");
    expect(toHash({ view: "logs", params: { slot: "slot-1" } })).toBe("#/logs?slot=slot-1");
  });

  test("encodes id and params via encodeURIComponent / URLSearchParams", () => {
    expect(toHash({ view: "logs", id: "a b" })).toBe("#/logs/a%20b");
    expect(toHash({ view: "logs", id: "a/b" })).toBe("#/logs/a%2Fb");
    expect(toHash({ view: "logs", params: { slot: "a b&c=d" } })).toBe("#/logs?slot=a+b%26c%3Dd");
  });
});

describe("parseHash/toHash round-trip", () => {
  const cases: Array<{
    input: { view: Route["view"]; id?: string; params?: Record<string, string> };
    expected: Route;
  }> = [
    ...VIEW_NAMES.map((view) => ({
      input: { view },
      expected: { view, params: {} } satisfies Route,
    })),
    {
      input: { view: "logs", id: "slot-1" },
      expected: { view: "logs", id: "slot-1", params: {} },
    },
    {
      input: { view: "logs", id: "a/b?c" },
      expected: { view: "logs", id: "a/b?c", params: {} },
    },
    {
      input: { view: "logs", params: { slot: "slot-1" } },
      expected: { view: "logs", params: { slot: "slot-1" } },
    },
    {
      input: { view: "logs", id: "slot-1", params: { slot: "café & thé" } },
      expected: { view: "logs", id: "slot-1", params: { slot: "café & thé" } },
    },
    {
      input: { view: "logs", params: { prompt: "", q: "x y" } },
      expected: { view: "logs", params: { prompt: "", q: "x y" } },
    },
  ];

  test("parseHash(toHash(route)) returns the normalized route", () => {
    for (const { input, expected } of cases) {
      expect(parseHash(toHash(input))).toEqual(expected);
    }
  });
});
