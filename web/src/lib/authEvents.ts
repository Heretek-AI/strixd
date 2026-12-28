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

function subscribe(listeners: Set<Listener>, listener: Listener): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

function notify(listeners: Set<Listener>): void {
  for (const listener of listeners) {
    listener();
  }
}

export function subscribeUnauthorized(listener: Listener): () => void {
  return subscribe(unauthorizedListeners, listener);
}

export function notifyUnauthorized(): void {
  notify(unauthorizedListeners);
}

export function subscribeTokenChange(listener: Listener): () => void {
  return subscribe(tokenChangeListeners, listener);
}

export function tokenChangeRevision(): number {
  return tokenRevision;
}

export function notifyTokenChanged(): void {
  tokenRevision += 1;
  notify(tokenChangeListeners);
}
