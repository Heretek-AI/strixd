import { installMockApi, type MockApiHandle, type MockApiOverrides } from "../fixtures/mockApi";
import { expect, test } from "../fixtures/test";
import { openNavView } from "../helpers/nav";
import { expectNoSidewaysScroll } from "../helpers/viewports";

/// Per-spec mock overrides through the fixture override path
/// (fixtures/test.ts): the auto-guard asserts THIS handle's
/// unmocked list, unlike a second installMockApi call in a test.
function mockTest(overrides: MockApiOverrides) {
  return test.extend<{ mockApi: MockApiHandle }>({
    mockApi: async ({ page }, use) => {
      const handle = await installMockApi(page, overrides);
      await use(handle);
    },
  });
}

// #253: with zero Routes the Routes & API view falls back to the
// generic OpenAI/Anthropic snippet cards. Their `<pre>` blocks must
// scroll inside the card rather than widening the whole document
// past a 390px phone viewport.
mockTest({ routes: [] })(
  "routes fallback connect snippets stay inside the 390px viewport",
  async ({ page }) => {
    await page.goto("/#/routes");
    await expect(
      page.getByRole("heading", { name: "Routes & API", exact: true }),
    ).toBeVisible();
    await expect(page.getByText("OpenAI snippet")).toBeVisible();
    await expect(page.getByText("Anthropic snippet")).toBeVisible();

    const widths = await page.evaluate(() => ({
      innerWidth: window.innerWidth,
      htmlScrollWidth: document.documentElement.scrollWidth,
      bodyScrollWidth: document.body.scrollWidth,
    }));
    expect(widths.htmlScrollWidth, JSON.stringify(widths)).toBeLessThanOrEqual(widths.innerWidth);
    expect(widths.bodyScrollWidth, JSON.stringify(widths)).toBeLessThanOrEqual(widths.innerWidth);
    await expectNoSidewaysScroll(page);
  },
);

test("every current nav view fits the viewport width", async ({ page }) => {
  await page.goto("/");
  await expect(page.getByRole("heading", { name: "Dashboard", exact: true })).toBeVisible();
  for (const label of [
    "Models & Recipes",
    "Playground",
    "Runners",
    "Routes & API",
    "Tunes",
    "Logs",
    "Benchmarks",
  ]) {
    await openNavView(page, label);
    await expectNoSidewaysScroll(page);
  }
});
