import { afterEach, describe, expect, test } from "bun:test";
import {
  activateToastUndo,
  clearToasts,
  dismissToast,
  getToasts,
  pushToast,
  subscribeToasts,
} from "./toast";

afterEach(() => {
  clearToasts();
});

describe("toast store undo-once (W2-10/#166)", () => {
  test("undo fires exactly once; second activation and dismiss are no-ops", () => {
    let undos = 0;
    let expires = 0;
    const id = pushToast({
      message: 'Deleted benchmark "Smoke benchmark"',
      undoLabel: "Undo",
      onUndo: () => {
        undos += 1;
      },
      onExpire: () => {
        expires += 1;
      },
    });
    expect(getToasts()).toEqual([
      { id, message: 'Deleted benchmark "Smoke benchmark"', kind: "info", undoLabel: "Undo" },
    ]);
    expect(activateToastUndo(id)).toBe(true);
    expect(activateToastUndo(id)).toBe(false);
    expect(dismissToast(id)).toBe(false);
    expect(undos).toBe(1);
    expect(expires).toBe(0);
    expect(getToasts()).toEqual([]);
  });

  test("dismiss settles as expire exactly once and never undos", () => {
    let undos = 0;
    let expires = 0;
    const id = pushToast({
      message: "Deleted benchmark",
      undoLabel: "Undo",
      onUndo: () => {
        undos += 1;
      },
      onExpire: () => {
        expires += 1;
      },
    });
    expect(dismissToast(id)).toBe(true);
    expect(dismissToast(id)).toBe(false);
    expect(activateToastUndo(id)).toBe(false);
    expect(undos).toBe(0);
    expect(expires).toBe(1);
    expect(getToasts()).toEqual([]);
  });

  test("timer expiry settles as expire exactly once", async () => {
    let expires = 0;
    pushToast({
      message: "Deleted key",
      undoLabel: "Undo",
      onExpire: () => {
        expires += 1;
      },
      durationMs: 20,
    });
    await new Promise((resolve) => setTimeout(resolve, 60));
    expect(expires).toBe(1);
    expect(getToasts()).toEqual([]);
  });

  test("subscribers observe pushes and settles until unsubscribed", () => {
    let notifications = 0;
    const unsubscribe = subscribeToasts(() => {
      notifications += 1;
    });
    const id = pushToast({ message: "Deleted benchmark" });
    expect(notifications).toBe(1);
    unsubscribe();
    dismissToast(id);
    expect(notifications).toBe(1);
  });
});
