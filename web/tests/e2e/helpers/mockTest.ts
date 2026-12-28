import { installMockApi, type MockApiHandle, type MockApiOverrides } from "../fixtures/mockApi";
import { test } from "../fixtures/test";

/// Per-spec mock overrides through the fixture override path
/// (fixtures/test.ts): the auto-guard asserts THIS handle's
/// unmocked list, unlike a second installMockApi call in a test.
export function mockTest(overrides: MockApiOverrides) {
  return test.extend<{ mockApi: MockApiHandle }>({
    mockApi: async ({ page }, use) => {
      const handle = await installMockApi(page, overrides);
      await use(handle);
    },
  });
}
