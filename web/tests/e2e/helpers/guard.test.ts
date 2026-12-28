import { describe, expect, test } from "bun:test";
import { assertGuardClean, type GuardCollector, isInjectedFailureConsoleError } from "./guard";

const TEXT_500 =
  "Failed to load resource: the server responded with a status of 500 (Internal Server Error)";
const TEXT_404 = "Failed to load resource: the server responded with a status of 404 (Not Found)";
const BASE = "http://127.0.0.1:4173";

function collectorWith(overrides: Partial<GuardCollector> = {}): GuardCollector {
  return {
    consoleErrors: [],
    pageErrors: [],
    offOriginRequests: [],
    autoAssert: true,
    disableAutoAssert() {},
    ...overrides,
  };
}

describe("isInjectedFailureConsoleError", () => {
  test("exempts a 500 only for a pattern registered via failRoute", () => {
    expect(
      isInjectedFailureConsoleError(TEXT_500, `${BASE}/api/v1/doctor`, ["**/api/v1/doctor"]),
    ).toBe(true);
    expect(isInjectedFailureConsoleError(TEXT_500, `${BASE}/api/v1/doctor`, [])).toBe(false);
    expect(
      isInjectedFailureConsoleError(TEXT_500, `${BASE}/api/v1/doctor`, ["**/api/v1/slots"]),
    ).toBe(false);
  });

  test("an unregistered /v1/ 500 is not exempt (proxy-500 regression)", () => {
    // Pre-fix the exemption was pathname-only: any 500 on /v1/ or
    // /api/v1/ passed, so a proxy 500 for an unmocked /v1/models
    // request slipped through with an empty unmocked list.
    expect(isInjectedFailureConsoleError(TEXT_500, `${BASE}/v1/models`, [])).toBe(false);
    expect(isInjectedFailureConsoleError(TEXT_500, `${BASE}/v1/models`, ["**/api/v1/doctor"])).toBe(
      false,
    );
    expect(isInjectedFailureConsoleError(TEXT_500, `${BASE}/v1/models`, ["**/v1/**"])).toBe(true);
  });

  test("wildcard registered patterns match nested paths", () => {
    expect(
      isInjectedFailureConsoleError(TEXT_500, `${BASE}/api/v1/slots/1/logs`, ["**/api/v1/**"]),
    ).toBe(true);
    expect(
      isInjectedFailureConsoleError(TEXT_500, `${BASE}/v1/chat/completions`, [
        "**/v1/chat/completions",
      ]),
    ).toBe(true);
  });

  test("non-500 reports and app console errors are never exempt", () => {
    expect(
      isInjectedFailureConsoleError(TEXT_404, `${BASE}/api/v1/doctor`, ["**/api/v1/doctor"]),
    ).toBe(false);
    expect(
      isInjectedFailureConsoleError("deliberate smoke guard trip", `${BASE}/api/v1/doctor`, [
        "**/api/v1/doctor",
      ]),
    ).toBe(false);
    expect(
      isInjectedFailureConsoleError(TEXT_500, `${BASE}/assets/index.js`, ["**/api/v1/**"]),
    ).toBe(false);
  });

  test("an unparseable resource URL is never exempt", () => {
    expect(isInjectedFailureConsoleError(TEXT_500, "not a url", ["**/**"])).toBe(false);
  });

  // CodeRabbit PR #115 (round 2): the guard converter must mirror
  // Playwright's glob semantics (playwright-core globToRegexPattern):
  // `{a,b}` is alternation and `?` is a LITERAL char, not a wildcard.
  test("brace alternatives match like Playwright registration", () => {
    const pattern = ["**/api/v1/{doctor,slots}"];
    expect(isInjectedFailureConsoleError(TEXT_500, `${BASE}/api/v1/doctor`, pattern)).toBe(true);
    expect(isInjectedFailureConsoleError(TEXT_500, `${BASE}/api/v1/slots`, pattern)).toBe(true);
    expect(isInjectedFailureConsoleError(TEXT_500, `${BASE}/api/v1/benchmarks`, pattern)).toBe(
      false,
    );
    expect(isInjectedFailureConsoleError(TEXT_500, `${BASE}/api/v1/doctor`, [])).toBe(false);
  });

  test("? is a literal, not a single-char wildcard", () => {
    const pattern = ["**/api/v1/s?ots"];
    expect(isInjectedFailureConsoleError(TEXT_500, `${BASE}/api/v1/s?ots`, pattern)).toBe(true);
    expect(isInjectedFailureConsoleError(TEXT_500, `${BASE}/api/v1/slots`, pattern)).toBe(false);
  });

  // CodeRabbit PR #115 (round 3): Playwright's globToRegexPattern
  // (playwright-core 1.66.1, `literalToRegexPattern`) emits
  // `(?:char|encodeURIComponent(char))` for chars matching
  // /[ "<>\u0080-\u{10ffff}]/u, so a pattern holding é/space/"/</> must
  // match the percent-encoded pathname a real request carries.
  test("patterns with non-ASCII/reserved chars match encoded URLs", () => {
    const cafe = ["**/api/v1/benchmarks/café"];
    expect(
      isInjectedFailureConsoleError(TEXT_500, `${BASE}/api/v1/benchmarks/caf%C3%A9`, cafe),
    ).toBe(true);
    expect(isInjectedFailureConsoleError(TEXT_500, `${BASE}/api/v1/benchmarks/café`, cafe)).toBe(
      true,
    );
    expect(isInjectedFailureConsoleError(TEXT_500, `${BASE}/api/v1/benchmarks/cafe`, cafe)).toBe(
      false,
    );
    const spaced = ["**/api/v1/my benchmarks"];
    expect(isInjectedFailureConsoleError(TEXT_500, `${BASE}/api/v1/my%20benchmarks`, spaced)).toBe(
      true,
    );
    expect(isInjectedFailureConsoleError(TEXT_500, `${BASE}/api/v1/my benchmarks`, spaced)).toBe(
      true,
    );
    expect(isInjectedFailureConsoleError(TEXT_500, `${BASE}/api/v1/mybenchmarks`, spaced)).toBe(
      false,
    );
    for (const [raw, encoded] of [
      ['"', "%22"],
      ["<", "%3C"],
      [">", "%3E"],
    ] as const) {
      const pattern = [`**/api/v1/a${raw}b`];
      expect(isInjectedFailureConsoleError(TEXT_500, `${BASE}/api/v1/a${encoded}b`, pattern)).toBe(
        true,
      );
      expect(isInjectedFailureConsoleError(TEXT_500, `${BASE}/api/v1/a${raw}b`, pattern)).toBe(
        true,
      );
      expect(isInjectedFailureConsoleError(TEXT_500, `${BASE}/api/v1/aXb`, pattern)).toBe(false);
    }
  });

  test("invalid brace patterns never match (Playwright rejects them)", () => {
    expect(
      isInjectedFailureConsoleError(TEXT_500, `${BASE}/api/v1/doctor`, [
        "**/api/v1/{doctor,{slots}}",
      ]),
    ).toBe(false);
    expect(
      isInjectedFailureConsoleError(TEXT_500, `${BASE}/api/v1/doctor`, ["**/api/v1/doctor}"]),
    ).toBe(false);
    expect(
      isInjectedFailureConsoleError(TEXT_500, `${BASE}/api/v1/doctor`, ["**/api/v1/{doctor"]),
    ).toBe(false);
  });
});

describe("assertGuardClean (negative control)", () => {
  test("passes when every collection is empty", () => {
    expect(() => assertGuardClean(collectorWith(), [])).not.toThrow();
  });

  test("throws on a deliberate console error", () => {
    const collector = collectorWith({ consoleErrors: ["deliberate smoke guard trip"] });
    expect(() => assertGuardClean(collector, [])).toThrow();
  });

  test("throws on unmocked gateway requests", () => {
    expect(() => assertGuardClean(collectorWith(), ["GET /v1/models"])).toThrow();
  });

  test("throws on page errors and off-origin requests", () => {
    expect(() => assertGuardClean(collectorWith({ pageErrors: ["boom"] }), [])).toThrow();
    expect(() =>
      assertGuardClean(collectorWith({ offOriginRequests: ["https://evil.example/x"] }), []),
    ).toThrow();
  });
});
