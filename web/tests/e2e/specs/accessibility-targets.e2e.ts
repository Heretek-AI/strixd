import { expect, test } from "../fixtures/test";
import { openNavView } from "../helpers/nav";
import { expectNoSidewaysScroll } from "../helpers/viewports";

/// #256: visible interactive controls keep at least a 44×44px target
/// (WCAG 2.5.5/2.5.8 guidance) at both smoke viewports, and the
/// responsive layout still fits horizontally.
const VIEWS = [
  "Dashboard",
  "Models & Recipes",
  "Playground",
  "Runners",
  "Routes & API",
  "Tunes",
  "Logs",
  "Benchmarks",
] as const;

test("every visible interactive target is at least 44x44 across all views", async ({ page }) => {
  await page.goto("/");
  await expect(page.getByRole("heading", { name: "Dashboard", exact: true })).toBeVisible();

  for (const [index, label] of VIEWS.entries()) {
    if (index > 0) {
      await openNavView(page, label);
    }
    await expectNoSidewaysScroll(page);
    const undersized = await page.evaluate(() => {
      const selector = "button, a, input, select, textarea, [role='button']";
      const offenders: Array<{
        tag: string;
        text: string;
        width: number;
        height: number;
      }> = [];
      for (const element of document.querySelectorAll(selector)) {
        const htmlElement = element as HTMLElement;
        if (htmlElement.closest('[aria-hidden="true"], .sr-only') !== null) {
          continue;
        }
        const style = getComputedStyle(htmlElement);
        if (style.display === "none" || style.visibility === "hidden") {
          continue;
        }
        const rect = htmlElement.getBoundingClientRect();
        if (rect.width === 0 || rect.height === 0) {
          continue;
        }
        if (rect.width < 44 || rect.height < 44) {
          offenders.push({
            tag: htmlElement.tagName.toLowerCase(),
            text: (htmlElement.getAttribute("aria-label") ?? htmlElement.textContent ?? "")
              .trim()
              .slice(0, 40),
            width: Math.round(rect.width * 10) / 10,
            height: Math.round(rect.height * 10) / 10,
          });
        }
      }
      return offenders;
    });
    expect(undersized, `${label} undersized targets`).toEqual([]);
  }
});

test("checkboxes restore native appearance and keep 44px targets in forced-colors", async ({
  page,
}) => {
  await page.emulateMedia({ forcedColors: "active" });
  await page.goto("/");
  await expect(page.getByRole("heading", { name: "Dashboard", exact: true })).toBeVisible();
  await openNavView(page, "Logs");
  const checkbox = page.getByRole("checkbox", { name: "Wrap", exact: true });
  await expect(checkbox).toBeVisible();
  const state = await checkbox.evaluate((element) => {
    const style = getComputedStyle(element);
    const rect = element.getBoundingClientRect();
    return { appearance: style.appearance, width: rect.width, height: rect.height };
  });
  expect(state.appearance).not.toBe("none");
  expect(state.width).toBeGreaterThanOrEqual(44);
  expect(state.height).toBeGreaterThanOrEqual(44);
  await checkbox.uncheck();
  const unchecked = await checkbox.screenshot();
  await checkbox.check();
  expect(await checkbox.isChecked()).toBe(true);
  const checked = await checkbox.screenshot();
  expect(unchecked.equals(checked)).toBe(false);
});
