// Global auth signals (PB-01): API/stream requests that receive 401
// notify the shell once so it can open the single AuthGate instead of
// rendering a "Token required" QueryError for every query. Token
// storage changes emit a separate signal so authenticated streams
// (notably Dashboard telemetry) restart with the new credential
// instead of staying stuck on the previous token's 403/401.

type Listener = () => void;

const unauthorizedListeners = new Set<Listener>();
const tokenChangeListeners = new Set<Listener>();
let tokenRevision = 0;

export function subscribeUnauthorized(listener: Listener): () => void {
  unauthorizedListeners.add(listener);
  return () => {
    unauthorizedListeners.delete(listener);
  };
}

export function notifyUnauthorized(): void {
  for (const listener of unauthorizedListeners) {
    listener();
  }
}

export function subscribeTokenChange(listener: Listener): () => void {
  tokenChangeListeners.add(listener);
  return () => {
    tokenChangeListeners.delete(listener);
  };
}

export function tokenChangeRevision(): number {
  return tokenRevision;
}

export function notifyTokenChanged(): void {
  tokenRevision += 1;
  for (const listener of tokenChangeListeners) {
    listener();
  }
}
