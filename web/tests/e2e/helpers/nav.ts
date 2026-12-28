import type { Page } from "@playwright/test";

/// Nav entry labels that live directly on the phone bottom bar
/// under short names (S-52); every other area is behind "More".
const PHONE_SHORT: Record<string, string> = {
  Dashboard: "Dashboard",
  "Models & Recipes": "Models",
  Playground: "Playground",
  Logs: "Logs",
};

export function isPhoneViewport(page: Page): boolean {
  return (page.viewportSize()?.width ?? 1440) < 768;
}

/// Open a view by its full nav label at any viewport: desktop
/// aside link, phone-bar primary link (short label), or phone
/// More drawer (secondary areas).
export async function openNavView(page: Page, label: string): Promise<void> {
  if (!isPhoneViewport(page)) {
    await page.getByRole("link", { name: label, exact: true }).filter({ visible: true }).click();
    return;
  }
  const short = PHONE_SHORT[label];
  if (short !== undefined) {
    await page.getByRole("link", { name: short, exact: true }).filter({ visible: true }).click();
    return;
  }
  await page.getByRole("button", { name: "More" }).click();
  await page.getByRole("link", { name: label, exact: true }).filter({ visible: true }).click();
}
