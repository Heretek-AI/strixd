// Token storage (localStorage bearer token) and the chars/4
// token-count estimate. Pure moves from api.ts (S-51);
// behaviour-identical.

const TOKEN_KEY = "strixd-token";

export function storedToken(): string | null {
  try {
    return localStorage.getItem(TOKEN_KEY);
  } catch {
    return null;
  }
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

export function saveToken(token: string): boolean {
  const trimmed = token.trim();
  if (!isValidToken(trimmed)) {
    return false;
  }
  try {
    localStorage.setItem(TOKEN_KEY, trimmed);
    return true;
  } catch {
    return false;
  }
}

export function clearToken(): void {
  try {
    localStorage.removeItem(TOKEN_KEY);
  } catch {
    return;
  }
}

/// Token estimate via the documented heuristic: character count
/// (Unicode code points, matching the CLI bench) divided by 4,
/// rounded up. An estimate, never a tokenizer count.
export function estimateTokens(text: string): number {
  return Math.ceil(Array.from(text).length / 4);
}
