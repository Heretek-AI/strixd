import type { QueryClient } from "@tanstack/react-query";
import { pushToast } from "../ui/toast";
import { errorMessage } from "./errors";

/// Optimistically drops one row from a cached list query so a
/// deferred delete is visible immediately; Undo (or a failed
/// commit) restores visibility by invalidating the query.
export function removeFromQueryList<T extends { id: string }>(
  queryClient: QueryClient,
  queryKey: readonly unknown[],
  id: string,
): void {
  queryClient.setQueryData<T[]>(queryKey, (previous) => previous?.filter((item) => item.id !== id));
}

/// How long a deleted item stays restorable (W2-10/#166 undo
/// window). The DELETE request is deferred until the window
/// closes (expiry) or the user dismisses the toast, so Undo
/// never has to recreate a destroyed row — for API keys the
/// plaintext secret could not be recreated anyway.
const UNDO_WINDOW_MS = 8_000;

interface DeferredDeleteOptions {
  /// Toast copy, e.g. `Deleted benchmark "Smoke benchmark"`.
  message: string;
  /// Runs when the undo window closes without an Undo.
  commit: () => Promise<void>;
  /// Restores the item's visibility: runs on Undo, and again
  /// when the deferred commit fails (the item is back).
  onRestored?: () => void | Promise<void>;
  durationMs?: number;
}

/// Enqueues a deferred delete behind an Undo toast and returns
/// the toast id. Commit failures stay honest: the item is
/// restored and an error toast reports the failure — never a
/// fake success.
export function enqueueDeferredDelete(options: DeferredDeleteOptions): number {
  return pushToast({
    message: options.message,
    undoLabel: "Undo",
    durationMs: options.durationMs ?? UNDO_WINDOW_MS,
    onUndo: () => {
      void options.onRestored?.();
    },
    onExpire: () => {
      void options.commit().catch((error: unknown) => {
        void options.onRestored?.();
        pushToast({
          message: `Delete failed: ${errorMessage(error)}. The item was restored.`,
          kind: "error",
        });
      });
    },
  });
}
