// Token storage (bearer token in localStorage or sessionStorage) and
// the chars/4 token-count estimate. Pure moves from api.ts (S-51);
// behaviour-identical for the default localStorage path.
import { notifyTokenChanged } from "./authEvents";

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
  return `v1:${encodeURIComponent(token)}`;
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

/// Bearer-token shape accepted for storage: URL/base64/hex-safe
/// printable ASCII only (API keys / UI tokens are opaque, but never
/// need markup, quotes, whitespace, or control characters). Anything
/// else is rejected rather than stored verbatim.
const TOKEN_PATTERN = /^[A-Za-z0-9._~+/=:-]+$/;

export function isValidToken(token: string): boolean {
  const trimmed = token.trim();
  return trimmed.length > 0 && trimmed.length <= 4096 && TOKEN_PATTERN.test(trimmed);
}

export function saveToken(token: string, options: { sessionOnly?: boolean } = {}): boolean {
  const trimmed = token.trim();
  // Inline allowlist guard immediately before browser storage: Sonar
  // tssecurity:S8475 (and defense in depth) requires the value written
  // to be provably restricted, not merely checked through a helper.
  if (trimmed.length === 0 || trimmed.length > 4096 || !TOKEN_PATTERN.test(trimmed)) {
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
    notifyTokenChanged();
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
  notifyTokenChanged();
}

/// Token estimate via the documented heuristic: character count
/// (Unicode code points, matching the CLI bench) divided by 4,
/// rounded up. An estimate, never a tokenizer count.
export function estimateTokens(text: string): number {
  return Math.ceil(Array.from(text).length / 4);
}
