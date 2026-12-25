// Single toast store (W2-10/#166, Hal0 `ui/toastStore.ts` shape):
// one module-level store, `useSyncExternalStore`-ready, with
// undo-once semantics. A toast settles exactly once — via Undo
// (`activateToastUndo`), via expiry/dismiss (`dismissToast`), or
// never (sticky). Once settled it is removed synchronously BEFORE
// its callback runs, so a second Undo activation (double click,
// keyboard repeat, racing expiry) is always a no-op.

type ToastKind = "info" | "error";

interface ToastSnapshot {
  id: number;
  message: string;
  kind: ToastKind;
  undoLabel: string | null;
}

interface StoredToast {
  snapshot: ToastSnapshot;
  onUndo: (() => void) | null;
  onExpire: (() => void) | null;
  settled: boolean;
}

interface PushToastInput {
  message: string;
  kind?: ToastKind;
  undoLabel?: string;
  onUndo?: () => void;
  onExpire?: () => void;
  durationMs?: number;
}

let stored: StoredToast[] = [];
let snapshot: ToastSnapshot[] = [];
let nextId = 1;
const listeners = new Set<() => void>();
const timers = new Map<number, ReturnType<typeof setTimeout>>();

function emit(): void {
  snapshot = stored.map((toast) => toast.snapshot);
  for (const listener of listeners) {
    listener();
  }
}

function settle(id: number, action: "undo" | "expire"): boolean {
  const toast = stored.find((candidate) => candidate.snapshot.id === id);
  if (toast === undefined || toast.settled) {
    return false;
  }
  toast.settled = true;
  const timer = timers.get(id);
  if (timer !== undefined) {
    clearTimeout(timer);
    timers.delete(id);
  }
  stored = stored.filter((candidate) => candidate.snapshot.id !== id);
  emit();
  const callback = action === "undo" ? toast.onUndo : toast.onExpire;
  callback?.();
  return true;
}

export function subscribeToasts(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function getToasts(): ToastSnapshot[] {
  return snapshot;
}

export function pushToast(input: PushToastInput): number {
  const id = nextId;
  nextId += 1;
  stored = [
    ...stored,
    {
      snapshot: {
        id,
        message: input.message,
        kind: input.kind ?? "info",
        undoLabel: input.undoLabel ?? null,
      },
      onUndo: input.onUndo ?? null,
      onExpire: input.onExpire ?? null,
      settled: false,
    },
  ];
  emit();
  if (input.durationMs !== undefined && input.durationMs > 0) {
    timers.set(
      id,
      setTimeout(() => {
        settle(id, "expire");
      }, input.durationMs),
    );
  }
  return id;
}

/// Settles a toast as expired (dismiss button, auto-expiry):
/// runs `onExpire` exactly once. Returns false when the toast
/// was already settled.
export function dismissToast(id: number): boolean {
  return settle(id, "expire");
}

/// Activates a toast's Undo exactly once: runs `onUndo`, never
/// `onExpire`. A second activation (or one racing expiry) is a
/// no-op returning false.
export function activateToastUndo(id: number): boolean {
  return settle(id, "undo");
}

/// Test/cleanup escape hatch: drops every toast and timer
/// WITHOUT running settle callbacks.
export function clearToasts(): void {
  for (const timer of timers.values()) {
    clearTimeout(timer);
  }
  timers.clear();
  stored = [];
  emit();
}
