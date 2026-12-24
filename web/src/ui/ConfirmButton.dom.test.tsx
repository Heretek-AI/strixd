import { describe, expect, test } from "bun:test";
import { act } from "react";
import { click, mount, settle } from "../test/mount";
import { ConfirmButton } from "./ConfirmButton";
import { ConfirmDialog } from "./ConfirmDialog";

function buttonByText(container: HTMLElement, text: string): HTMLButtonElement {
  const found = [...container.querySelectorAll("button")].find((b) =>
    b.textContent?.includes(text),
  );
  if (found === undefined) {
    throw new Error(`button not found: ${text}`);
  }
  return found as HTMLButtonElement;
}

describe("ConfirmButton dialog mode (S-53)", () => {
  test("open -> confirm runs onConfirm once and closes (cancel is a no-op)", async () => {
    let confirmed = 0;
    const view = mount(
      <ConfirmButton
        label="Unload"
        confirmLabel="Unload slot-1?"
        consequence="The Engine process stops."
        onConfirm={() => confirmed++}
      />,
    );
    try {
      await settle();
      click(buttonByText(view.container, "Unload"));
      await settle();
      const dialog = view.container.querySelector("dialog") as HTMLDialogElement;
      expect(dialog).not.toBeNull();
      expect(dialog.open).toBe(true);
      expect(dialog.textContent).toContain("Unload slot-1?");
      expect(dialog.textContent).toContain("The Engine process stops.");

      click(buttonByText(view.container, "Cancel"));
      await settle();
      expect(confirmed).toBe(0);
      expect(dialog.open).toBe(false);

      click(buttonByText(view.container, "Unload"));
      await settle();
      click(buttonByText(view.container, "Unload slot-1?"));
      await settle();
      expect(confirmed).toBe(1);
      expect(dialog.open).toBe(false);
    } finally {
      view.unmount();
    }
  });

  test("Escape while pending is locked (dialog stays open)", async () => {
    let cancels = 0;
    const view = mount(
      <ConfirmDialog
        open
        title="Unload slot-1?"
        confirmLabel="Unload"
        pending
        onConfirm={() => {}}
        onCancel={() => cancels++}
      />,
    );
    try {
      await settle();
      const dialog = view.container.querySelector("dialog") as HTMLDialogElement;
      expect(dialog.open).toBe(true);
      const confirm = buttonByText(view.container, "Unload");
      expect(confirm.disabled).toBe(true);
      act(() => {
        dialog.dispatchEvent(new window.Event("cancel", { bubbles: true, cancelable: true }));
      });
      await settle();
      expect(cancels).toBe(0);
      expect(dialog.open).toBe(true);
    } finally {
      view.unmount();
    }
  });

  test("Escape when not pending closes via onCancel", async () => {
    let cancels = 0;
    const view = mount(
      <ConfirmDialog
        open
        title="Unload slot-1?"
        confirmLabel="Unload"
        onConfirm={() => {}}
        onCancel={() => cancels++}
      />,
    );
    try {
      await settle();
      const dialog = view.container.querySelector("dialog") as HTMLDialogElement;
      act(() => {
        dialog.dispatchEvent(new window.Event("cancel", { bubbles: true, cancelable: true }));
      });
      await settle();
      expect(cancels).toBe(1);
    } finally {
      view.unmount();
    }
  });
});
