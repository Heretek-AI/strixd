import { useSyncExternalStore } from "react";
import { activateToastUndo, dismissToast, getToasts, subscribeToasts } from "./toast";

/// Toast viewport (W2-10/#166): the single rendering of the
/// toast store, mounted once in `App`. The container is an
/// `aria-live="polite"` region so pushed messages (including
/// Undo affordances) are announced; each toast also carries
/// `role="status"`. Undo fires exactly once via the store's
/// settle-once guard; Dismiss settles the toast as expired
/// (committing a deferred delete).
export function ToastViewport() {
  const toasts = useSyncExternalStore(subscribeToasts, getToasts);
  if (toasts.length === 0) {
    return null;
  }
  return (
    <div
      aria-live="polite"
      className="fixed right-4 bottom-20 z-50 flex w-[min(24rem,calc(100vw-2rem))] flex-col gap-2 md:bottom-4"
    >
      {toasts.map((toast) => (
        <div
          key={toast.id}
          role="status"
          className="flex items-start gap-3 rounded-lg border border-line bg-surface p-3 text-sm shadow-lg"
        >
          <span className={toast.kind === "error" ? "flex-1 text-err" : "flex-1 text-fg-2"}>
            {toast.message}
          </span>
          {toast.undoLabel !== null ? (
            <button
              type="button"
              onClick={() => activateToastUndo(toast.id)}
              className="rounded-md bg-inverse px-3 py-1.5 text-sm font-medium text-inverse-fg"
            >
              {toast.undoLabel}
            </button>
          ) : null}
          <button
            type="button"
            aria-label={`Dismiss notification: ${toast.message}`}
            onClick={() => dismissToast(toast.id)}
            className="rounded-md bg-raised px-3 py-1.5 text-sm text-fg-2 hover:bg-hover"
          >
            Dismiss
          </button>
        </div>
      ))}
    </div>
  );
}
