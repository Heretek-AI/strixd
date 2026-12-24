import { GlobalWindow } from "happy-dom";
import type { ReactElement } from "react";
import { act } from "react";
import { createRoot } from "react-dom/client";

/// DOM test harness (S-49, issue #68): a happy-dom window mounted
/// once per test file, React roots rendered inside `act`, and
/// settle-waits instead of fixed sleeps. Ported shape from
/// Hal0's mount/settle helpers, minus dual-generation seeding.

const happyWindow = new GlobalWindow({ url: "http://localhost/" });
const g = globalThis as unknown as Record<string, unknown>;
for (const key of [
  "window",
  "document",
  "navigator",
  "HTMLElement",
  "HTMLInputElement",
  "HTMLTextAreaElement",
  "HTMLButtonElement",
  "Element",
  "Node",
  "Text",
  "DocumentFragment",
  "SVGElement",
  "MouseEvent",
  "KeyboardEvent",
  "Event",
  "CustomEvent",
  "getComputedStyle",
  "requestAnimationFrame",
  "cancelAnimationFrame",
]) {
  if (key in happyWindow) {
    g[key] = (happyWindow as unknown as Record<string, unknown>)[key];
  }
}
g.window = happyWindow;
g.document = happyWindow.document;
g.IS_REACT_ACT_ENVIRONMENT = true;

interface Mounted {
  container: HTMLElement;
  unmount: () => void;
}

export function mount(element: ReactElement): Mounted {
  const container = document.createElement("div");
  document.body.appendChild(container);
  const root = createRoot(container);
  act(() => {
    root.render(element);
  });
  return {
    container,
    unmount: () => {
      act(() => {
        root.unmount();
      });
      container.remove();
    },
  };
}

/// Bounded microtask/timer drain: resolves once effects and
/// pending promises have settled (max `ticks` macrotasks), so
/// specs never sleep fixed durations.
export async function settle(ticks = 50): Promise<void> {
  for (let i = 0; i < ticks; i++) {
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    const pending =
      document.querySelectorAll("[data-pending]").length > 0 ||
      document.querySelector("button[disabled]") !== null;
    if (!pending) {
      // One extra drain for trailing microtasks after last render.
      await act(async () => {
        await Promise.resolve();
      });
      return;
    }
  }
}

export function click(element: Element): void {
  act(() => {
    element.dispatchEvent(
      new happyWindow.MouseEvent("click", { bubbles: true, cancelable: true }) as unknown as Event,
    );
  });
}
