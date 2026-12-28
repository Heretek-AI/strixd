import { describe, expect, test } from "bun:test";
import { click, mount, settle } from "../test/mount";
import { PhoneBar } from "./areas";

function navByLabel(container: HTMLElement, label: string): Element | null {
  return (
    [...container.querySelectorAll("nav")].find((n) => n.getAttribute("aria-label") === label) ??
    null
  );
}

describe("PhoneBar (S-52)", () => {
  test("renders 4 primary links + More, active marked", async () => {
    const view = mount(<PhoneBar currentView="models" />);
    try {
      await settle();
      const bar = navByLabel(view.container, "Primary phone");
      expect(bar).not.toBeNull();
      const links = [...(bar as Element).querySelectorAll("a")];
      expect(links.map((a) => a.textContent)).toEqual(["Dashboard", "Models", "Chat", "Logs"]);
      const active = links.find((a) => a.getAttribute("aria-current") === "page");
      expect(active?.textContent).toBe("Models");
      const more = [...(bar as Element).querySelectorAll("button")][0];
      expect(more.textContent).toBe("More");
      expect(more.getAttribute("aria-expanded")).toBe("false");
      expect(navByLabel(view.container, "More")).toBeNull();
    } finally {
      view.unmount();
    }
  });

  test("More expands the drawer with the remaining areas", async () => {
    const view = mount(<PhoneBar currentView="dashboard" />);
    try {
      await settle();
      const bar = navByLabel(view.container, "Primary phone") as Element;
      const more = [...bar.querySelectorAll("button")][0];
      click(more);
      await settle();
      expect(more.getAttribute("aria-expanded")).toBe("true");
      const drawer = navByLabel(view.container, "More");
      expect(drawer).not.toBeNull();
      const rows = [...(drawer as Element).querySelectorAll("a")].map((a) => a.textContent);
      expect(rows).toEqual([
        "Playground",
        "Runners",
        "Routes & API",
        "Tunes",
        "Prompts",
        "Benchmarks",
      ]);
    } finally {
      view.unmount();
    }
  });

  test("current secondary area marks More, drawer link click closes", async () => {
    const view = mount(<PhoneBar currentView="benchmarks" />);
    try {
      await settle();
      const bar = navByLabel(view.container, "Primary phone") as Element;
      const more = [...bar.querySelectorAll("button")][0];
      expect(more.getAttribute("aria-current")).toBe("page");
      click(more);
      await settle();
      const drawerLink = [
        ...(navByLabel(view.container, "More") as Element).querySelectorAll("a"),
      ][3];
      click(drawerLink);
      await settle();
      expect(navByLabel(view.container, "More")).toBeNull();
      expect(more.getAttribute("aria-expanded")).toBe("false");
    } finally {
      view.unmount();
    }
  });
});
