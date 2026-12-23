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
    expect(parseHash("#/chat/chat-1")).toEqual({
      view: "chat",
      id: "chat-1",
      params: {},
    });
    expect(parseHash("#/chat/chat-1/")).toEqual({
      view: "chat",
      id: "chat-1",
      params: {},
    });
    expect(parseHash("#/logs///")).toEqual({ view: "logs", params: {} });
  });

  test("parses and decodes query params (last duplicate wins)", () => {
    expect(parseHash("#/chat?prompt=p1")).toEqual({
      view: "chat",
      params: { prompt: "p1" },
    });
    expect(parseHash("#/chat/chat-1?prompt=p1")).toEqual({
      view: "chat",
      id: "chat-1",
      params: { prompt: "p1" },
    });
    expect(parseHash("#/logs?x=1&x=2")).toEqual({ view: "logs", params: { x: "2" } });
    expect(parseHash("#/chat?prompt=a+b%26c%3Dd")).toEqual({
      view: "chat",
      params: { prompt: "a b&c=d" },
    });
    expect(parseHash("#/chat?prompt=")).toEqual({
      view: "chat",
      params: { prompt: "" },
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
    expect(parseHash("#/chat/a%20b")).toEqual({ view: "chat", id: "a b", params: {} });
    expect(parseHash("#/chat/%zz")).toEqual({ view: "chat", id: "%zz", params: {} });
  });

  test("unknown views fall back to dashboard and drop params/id", () => {
    const expected: Route = { view: "dashboard", params: {}, fallback: true };
    expect(parseHash("#/bogus")).toEqual(expected);
    expect(parseHash("#/bogus?prompt=p1")).toEqual(expected);
    expect(parseHash("#/bogus/some-id?prompt=p1")).toEqual(expected);
    expect(parseHash("#/%zz")).toEqual(expected);
  });

  test("extra segments beyond id fall back to dashboard", () => {
    expect(parseHash("#/chat/a/b")).toEqual({
      view: "dashboard",
      params: {},
      fallback: true,
    });
    expect(parseHash("#/chat/a/b?prompt=p1")).toEqual({
      view: "dashboard",
      params: {},
      fallback: true,
    });
  });
});

describe("toHash", () => {
  test("builds minimal forms (no trailing ? or / when absent)", () => {
    expect(toHash({ view: "dashboard" })).toBe("#/dashboard");
    expect(toHash({ view: "chat", params: {} })).toBe("#/chat");
    expect(toHash({ view: "chat", id: "" })).toBe("#/chat");
    expect(toHash({ view: "chat", id: "chat-1" })).toBe("#/chat/chat-1");
    expect(toHash({ view: "chat", params: { prompt: "p1" } })).toBe("#/chat?prompt=p1");
  });

  test("encodes id and params via encodeURIComponent / URLSearchParams", () => {
    expect(toHash({ view: "chat", id: "a b" })).toBe("#/chat/a%20b");
    expect(toHash({ view: "chat", id: "a/b" })).toBe("#/chat/a%2Fb");
    expect(toHash({ view: "chat", params: { prompt: "a b&c=d" } })).toBe(
      "#/chat?prompt=a+b%26c%3Dd",
    );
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
      input: { view: "chat", id: "chat-1" },
      expected: { view: "chat", id: "chat-1", params: {} },
    },
    {
      input: { view: "chat", id: "a/b?c" },
      expected: { view: "chat", id: "a/b?c", params: {} },
    },
    {
      input: { view: "chat", params: { prompt: "p1" } },
      expected: { view: "chat", params: { prompt: "p1" } },
    },
    {
      input: { view: "chat", id: "chat-1", params: { prompt: "café & thé" } },
      expected: { view: "chat", id: "chat-1", params: { prompt: "café & thé" } },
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
