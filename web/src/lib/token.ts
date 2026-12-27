// Token storage (bearer token in localStorage or sessionStorage) and
// the chars/4 token-count estimate. Pure moves from api.ts (S-51);
// behaviour-identical for the default localStorage path.

const TOKEN_KEY = "strixd-token";

function storageValue(storage: Storage): string | null {
  try {
    return storage.getItem(TOKEN_KEY);
  } catch {
    return null;
  }
}

function decodeStoredToken(raw: string | null): string | null {
  if (raw === null) {
    return null;
  }
  if (!raw.startsWith("v1:")) {
    return raw;
  }
  try {
    return decodeURIComponent(raw.slice(3));
  } catch {
    return null;
  }
}

function encodeStoredToken(token: string): string {
  return `v1:${encodeURIComponent(token).replace(/'/g, "%27")}`;
}

export function storedToken(): string | null {
  const session = typeof sessionStorage === "undefined" ? null : storageValue(sessionStorage);
  if (session !== null) {
    return decodeStoredToken(session);
  }
  return typeof localStorage === "undefined" ? null : decodeStoredToken(storageValue(localStorage));
}

export function hasStoredToken(): boolean {
  const token = storedToken();
  return token !== null && token.trim().length > 0;
}

/// Bearer-token shape accepted for storage: printable ASCII
/// without whitespace or control characters (API keys / UI tokens
/// are opaque and never need spaces or non-ASCII bytes). Anything
/// else is rejected rather than stored verbatim.
const TOKEN_PATTERN = /^[!-~]+$/;

export function isValidToken(token: string): boolean {
  const trimmed = token.trim();
  return trimmed.length > 0 && trimmed.length <= 4096 && TOKEN_PATTERN.test(trimmed);
}

export function saveToken(token: string, options: { sessionOnly?: boolean } = {}): boolean {
  const trimmed = token.trim();
  if (!isValidToken(trimmed)) {
    return false;
  }
  const sessionOnly = options.sessionOnly === true;
  const stored = encodeStoredToken(trimmed);
  try {
    if (sessionOnly) {
      sessionStorage.setItem(TOKEN_KEY, stored);
      localStorage.removeItem(TOKEN_KEY);
    } else {
      localStorage.setItem(TOKEN_KEY, stored);
      sessionStorage.removeItem(TOKEN_KEY);
    }
    return true;
  } catch {
    return false;
  }
}

export function clearToken(): void {
  try {
    localStorage.removeItem(TOKEN_KEY);
  } catch {
    // ignore storage failures
  }
  try {
    sessionStorage.removeItem(TOKEN_KEY);
  } catch {
    // ignore storage failures
  }
}

/// Token estimate via the documented heuristic: character count
/// (Unicode code points, matching the CLI bench) divided by 4,
/// rounded up. An estimate, never a tokenizer count.
export function estimateTokens(text: string): number {
  return Math.ceil(Array.from(text).length / 4);
}
