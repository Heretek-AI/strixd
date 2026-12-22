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

export function attachGuard(page: Page, baseOrigin: string): GuardCollector {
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
    // Narrow allowlist: Chromium's own "Failed to load resource"
    // report for a deliberately injected 500 (`failRoute`). The
    // mock layer answers every other request 200 (404 only for
    // unmocked paths, which the unmocked-list assert catches), so
    // this pattern can only match the injection itself — app
    // `console.error` calls and other resource failures still trip.
    if (
      /^Failed to load resource: the server responded with a status of 500 \(Internal Server Error\)$/.test(
        text,
      )
    ) {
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
