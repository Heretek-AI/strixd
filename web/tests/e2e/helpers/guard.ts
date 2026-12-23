import { expect, type Page } from "@playwright/test";

/// Auto-guard collector (S-21): every spec runs with these listeners
/// attached before its first navigation. Teardown fails the spec when
/// any collection is non-empty (unless a spec explicitly disables the
/// auto-assert via `guard.disableAutoAssert()`, as the guard-proof
/// spec does while it asserts on the collection itself).
export interface GuardCollector {
  readonly consoleErrors: string[];
  readonly pageErrors: string[];
  readonly offOriginRequests: string[];
  autoAssert: boolean;
  disableAutoAssert(): void;
}

const INJECTED_500_TEXT =
  /^Failed to load resource: the server responded with a status of 500 \(Internal Server Error\)$/;

/// Port of Playwright's `globToRegexPattern` (playwright-core
/// 1.66.1) for a pathname/URL target: `*` matches within a segment,
/// `**` across segments (`**/` also matches zero segments), `{a,b}`
/// is alternation (nested/unmatched braces throw, as Playwright
/// does at registration — here the pattern simply never matches),
/// `\` escapes the next char literally, and `?` is a LITERAL char
/// (Playwright has no single-char wildcard).
interface GlobScan {
  chars: string[];
  index: number;
  inGroup: boolean;
}

/// Token for a `*`/`**` run starting at `scan.index` (Playwright: a
/// lone `*` stays in-segment; `**` crosses segments, and `**/`
/// also matches zero segments when preceded by `/`).
function starToken(scan: GlobScan): string {
  const charBefore = scan.chars[scan.index - 1];
  let starCount = 1;
  while (scan.chars[scan.index + 1] === "*") {
    starCount++;
    scan.index++;
  }
  if (starCount === 1) {
    return "([^/]*)";
  }
  if (scan.chars[scan.index + 1] === "/") {
    scan.index++;
    return charBefore === "/" ? "((.+/)|)" : "(.*/)";
  }
  return "(.*)";
}

/// Token for one non-star char; returns null for an invalid brace
/// (nested `{`, unmatched `}`, or — checked by the caller — an
/// unclosed group), mirroring Playwright's registration errors.
function charToken(scan: GlobScan, ch: string): string | null {
  if (ch === "{") {
    if (scan.inGroup) {
      return null;
    }
    scan.inGroup = true;
    return "(";
  }
  if (ch === "}") {
    if (!scan.inGroup) {
      return null;
    }
    scan.inGroup = false;
    return ")";
  }
  if (ch === "," && scan.inGroup) {
    return "|";
  }
  return escapeLiteral(ch);
}

function globToRegExpSource(pattern: string): string | null {
  const tokens: string[] = ["^"];
  const scan: GlobScan = { chars: [...pattern], index: 0, inGroup: false };
  while (scan.index < scan.chars.length) {
    const ch = scan.chars[scan.index] ?? "";
    if (ch === "\\" && scan.index + 1 < scan.chars.length) {
      scan.index++;
      tokens.push(escapeLiteral(scan.chars[scan.index] ?? ""));
    } else if (ch === "*") {
      tokens.push(starToken(scan));
    } else {
      const token = charToken(scan, ch);
      if (token === null) {
        return null;
      }
      tokens.push(token);
    }
    scan.index++;
  }
  return scan.inGroup ? null : `${tokens.join("")}$`;
}

function escapeLiteral(ch: string): string {
  // `?`/`*` must be escaped too: they reach here as literals (the
  // caller handles real wildcards first), and an unescaped `?` would
  // become a regex quantifier instead of matching a literal `?`.
  if (/[.+^${}()|[\]\\?*]/.test(ch)) {
    return `\\${ch}`;
  }
  // Playwright parity (`literalToRegexPattern`): chars matching
  // /[ "<>\u0080-\u{10ffff}]/u also match their percent-encoded form,
  // since a request URL's pathname holds e.g. `caf%C3%A9`, never raw
  // `é`. Playwright guards this with `char.isWellFormed()` (ES2024,
  // absent from this repo's ES2022 lib); `encodeURIComponent` throws
  // URIError on exactly the ill-formed (lone-surrogate) inputs that
  // guard rejects, so try/catch is the equivalent guard here.
  if (/[ "<>\u0080-\u{10ffff}]/u.test(ch)) {
    try {
      return `(?:${ch}|${encodeURIComponent(ch)})`;
    } catch {
      return ch;
    }
  }
  return ch;
}

function globMatches(pattern: string, value: string): boolean {
  const source = globToRegExpSource(pattern);
  if (source === null) {
    return false;
  }
  try {
    return new RegExp(source).test(value);
  } catch {
    return false;
  }
}

/// Narrow exemption predicate (exported for unit tests): Chromium's
/// browser-generated 500 report is exempt ONLY when its resource
/// matches a pattern a spec deliberately registered through
/// `failRoute(..., { handle })` (recorded in the handle's
/// `injectedFailurePatterns`, shared live with the collector).
/// A pathname-only check could not tell an injected 500 from a
/// real proxy/network 500 to the same `/api/v1/` or `/v1/` path,
/// so no namespace prefix is exempt on its own. Any other console
/// error — app `console.error` calls, 404s, unregistered 500s —
/// is collected and trips the guard at teardown.
export function isInjectedFailureConsoleError(
  text: string,
  resourceUrl: string,
  injectedFailurePatterns: readonly string[],
): boolean {
  if (!INJECTED_500_TEXT.test(text)) {
    return false;
  }
  let pathname: string;
  try {
    pathname = new URL(resourceUrl).pathname;
  } catch {
    return false;
  }
  // Match the pathname first (the usual `**/api/v1/...` shape), then
  // the full URL string — Playwright globs test against the full
  // URL, so a literal `?` in a pattern (a query separator in a URL)
  // is only visible there.
  return injectedFailurePatterns.some(
    (pattern) => globMatches(pattern, pathname) || globMatches(pattern, resourceUrl),
  );
}

export function attachGuard(
  page: Page,
  baseOrigin: string,
  injectedFailurePatterns: readonly string[] = [],
): GuardCollector {
  const collector: GuardCollector = {
    consoleErrors: [],
    pageErrors: [],
    offOriginRequests: [],
    autoAssert: true,
    disableAutoAssert() {
      collector.autoAssert = false;
    },
  };
  page.on("console", (message) => {
    if (message.type() !== "error") {
      return;
    }
    const text = message.text();
    if (isInjectedFailureConsoleError(text, message.location().url, injectedFailurePatterns)) {
      return;
    }
    collector.consoleErrors.push(text);
  });
  page.on("pageerror", (error) => {
    collector.pageErrors.push(error.message);
  });
  page.on("request", (request) => {
    const url = request.url();
    if (url.startsWith("data:") || url.startsWith("blob:")) {
      return;
    }
    let origin: string;
    try {
      origin = new URL(url).origin;
    } catch {
      collector.offOriginRequests.push(url);
      return;
    }
    if (origin !== baseOrigin) {
      collector.offOriginRequests.push(url);
    }
  });
  return collector;
}

/// Teardown assertion: no console errors, no uncaught page errors,
/// no off-origin requests, and no unmocked gateway requests (the
/// last list is recorded by the mock API fixture, so a spec that
/// needs a new endpoint fails loudly instead of silently passing
/// against a 404 envelope).
export function assertGuardClean(collector: GuardCollector, unmockedRequests: string[]): void {
  expect(collector.consoleErrors, "guard: console errors").toEqual([]);
  expect(collector.pageErrors, "guard: uncaught page errors").toEqual([]);
  expect(collector.offOriginRequests, "guard: off-origin requests").toEqual([]);
  expect(unmockedRequests, "guard: unmocked gateway requests").toEqual([]);
}
