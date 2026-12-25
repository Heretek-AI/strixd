import { afterEach, describe, expect, test } from "bun:test";
import { QueryClient } from "@tanstack/react-query";
import { activateToastUndo, clearToasts, dismissToast, getToasts } from "../ui/toast";
import { enqueueDeferredDelete, removeFromQueryList } from "./deferredDelete";

afterEach(() => {
  clearToasts();
});

async function drain(): Promise<void> {
  for (let i = 0; i < 5; i++) {
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
}

describe("deferred delete (W2-10/#166)", () => {
  test("removeFromQueryList drops only the targeted row", () => {
    const queryClient = new QueryClient();
    queryClient.setQueryData(["prompts"], [{ id: "a" }, { id: "b" }]);
    removeFromQueryList(queryClient, ["prompts"], "a");
    expect(queryClient.getQueryData(["prompts"])).toEqual([{ id: "b" }]);
  });

  test("undo cancels the commit and restores visibility; commit never runs", async () => {
    let commits = 0;
    let restores = 0;
    const id = enqueueDeferredDelete({
      message: 'Deleted prompt "Smoke prompt"',
      commit: async () => {
        commits += 1;
      },
      onRestored: () => {
        restores += 1;
      },
    });
    expect(activateToastUndo(id)).toBe(true);
    await drain();
    expect(commits).toBe(0);
    expect(restores).toBe(1);
  });

  test("dismiss commits exactly once", async () => {
    let commits = 0;
    const id = enqueueDeferredDelete({
      message: "Deleted benchmark",
      commit: async () => {
        commits += 1;
      },
    });
    expect(dismissToast(id)).toBe(true);
    await drain();
    expect(commits).toBe(1);
  });

  test("failed commit restores the item and reports an honest error toast", async () => {
    let restores = 0;
    const id = enqueueDeferredDelete({
      message: "Deleted chat",
      commit: async () => {
        throw new Error("chat delete unavailable");
      },
      onRestored: () => {
        restores += 1;
      },
    });
    expect(dismissToast(id)).toBe(true);
    await drain();
    expect(restores).toBe(1);
    const toasts = getToasts();
    expect(toasts).toHaveLength(1);
    expect(toasts[0].kind).toBe("error");
    expect(toasts[0].message).toContain("Delete failed");
    expect(toasts[0].message).toContain("chat delete unavailable");
    expect(toasts[0].message).toContain("restored");
  });
});
