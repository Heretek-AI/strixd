import { expect, type Page } from "@playwright/test";

/// The two smoke viewports (issue #46 / Hal0 `helpers/viewports.ts`
/// pattern): a desktop window and a phone-width window. Specs run
/// once per Playwright project (`chromium-1440`, `chromium-390` in
/// `playwright.config.ts`), which is what enforces these sizes —
/// this helper only names them and provides the overflow assertion.
export const VIEWPORTS = {
  desktop: { width: 1440, height: 900 },
  mobile: { width: 390, height: 844 },
} as const;

/// Fails when the document is wider than the window (sideways scroll
/// on the shell). A failure here is a real layout finding, never a
/// reason to weaken the assertion.
export async function expectNoSidewaysScroll(page: Page): Promise<void> {
  const sizes = await page.evaluate(() => ({
    scrollWidth: document.documentElement.scrollWidth,
    innerWidth: window.innerWidth,
  }));
  expect(
    sizes.scrollWidth,
    `no sideways scroll: scrollWidth ${sizes.scrollWidth} <= innerWidth ${sizes.innerWidth}`,
  ).toBeLessThanOrEqual(sizes.innerWidth);
}
