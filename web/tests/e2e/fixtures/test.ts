import { test as baseTest } from "@playwright/test";
import { assertGuardClean, attachGuard, type GuardCollector } from "../helpers/guard";
import { installMockApi, type MockApiHandle } from "./mockApi";

interface HarnessFixtures {
  mockApi: MockApiHandle;
  guard: GuardCollector;
}

/// Extended `test` every spec imports: installs the route-mock API
/// and attaches the console/pageerror/off-origin guard BEFORE the
/// test body runs, then asserts the guard collections (and the
/// mock's unmocked-request list) are empty at teardown. The guard
/// fixture depends on `mockApi` so its teardown runs while the
/// mock handle is still alive.
///
/// Override path (README "Adding a route" #3): declare
/// `test.extend` LOCALLY in the spec file with a fixture that
/// calls `installMockApi(page, overrides)` ONCE and provides that
/// handle as `mockApi` (same name/shape) — the auto-guard then
/// watches the override handle's `unmocked` and
/// `injectedFailurePatterns`. Calling `installMockApi` a second
/// time inside a spec creates a NEW handle the auto-guard never
/// asserts on (and a `failRoute(..., { handle })` against it would
/// trip teardown on the fixture handle's empty pattern list).
export const test = baseTest.extend<HarnessFixtures>({
  mockApi: async ({ page }, use) => {
    const handle = await installMockApi(page);
    await use(handle);
  },
  guard: [
    async ({ page, mockApi }, use, testInfo) => {
      const baseURL = testInfo.project.use.baseURL ?? "http://127.0.0.1:4173";
      const collector = attachGuard(page, new URL(baseURL).origin, mockApi.injectedFailurePatterns);
      await use(collector);
      if (collector.autoAssert) {
        assertGuardClean(collector, mockApi.unmocked);
      }
    },
    { auto: true },
  ],
});

export { expect } from "@playwright/test";
