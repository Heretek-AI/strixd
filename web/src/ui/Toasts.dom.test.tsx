import { afterEach, describe, expect, test } from "bun:test";
import { click, mount, settle } from "../test/mount";
import { ToastViewport } from "./Toasts";
import { clearToasts, pushToast } from "./toast";

afterEach(() => {
  clearToasts();
});

function buttonByText(container: HTMLElement, text: string): HTMLButtonElement {
  const found = [...container.querySelectorAll("button")].find((b) =>
    b.textContent?.includes(text),
  );
  if (found === undefined) {
    throw new Error(`button not found: ${text}`);
  }
  return found as HTMLButtonElement;
}

describe("ToastViewport (W2-10/#166)", () => {
  test("aria-live announces the toast; Undo button fires onUndo exactly once", async () => {
    let undos = 0;
    let expires = 0;
    pushToast({
      message: 'Deleted benchmark "Smoke benchmark"',
      undoLabel: "Undo",
      onUndo: () => {
        undos += 1;
      },
      onExpire: () => {
        expires += 1;
      },
    });
    const view = mount(<ToastViewport />);
    try {
      await settle();
      const liveRegion = view.container.querySelector('[aria-live="polite"]');
      expect(liveRegion).not.toBeNull();
      expect(liveRegion?.textContent).toContain('Deleted benchmark "Smoke benchmark"');

      const undo = buttonByText(view.container, "Undo");
      click(undo);
      // Second activation on the same (now detached) button must
      // be a no-op: the store settled synchronously on the first.
      click(undo);
      await settle();
      expect(undos).toBe(1);
      expect(expires).toBe(0);
      expect(view.container.textContent).not.toContain("Smoke benchmark");
    } finally {
      view.unmount();
    }
  });

  test("Dismiss runs the expire path (commits a deferred delete)", async () => {
    let expires = 0;
    pushToast({
      message: "Deleted benchmark",
      undoLabel: "Undo",
      onExpire: () => {
        expires += 1;
      },
    });
    const view = mount(<ToastViewport />);
    try {
      await settle();
      click(buttonByText(view.container, "Dismiss"));
      await settle();
      expect(expires).toBe(1);
      expect(view.container.textContent).not.toContain("Deleted benchmark");
    } finally {
      view.unmount();
    }
  });
});
