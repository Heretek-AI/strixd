// Global auth signal (PB-01): API/stream requests that receive 401
// notify the shell once so it can open the single AuthGate instead of
// rendering a "Token required" QueryError for every query.

type UnauthorizedListener = () => void;

const listeners = new Set<UnauthorizedListener>();

export function subscribeUnauthorized(listener: UnauthorizedListener): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function notifyUnauthorized(): void {
  for (const listener of listeners) {
    listener();
  }
}
