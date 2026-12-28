import { useCallback, useEffect, useState } from "react";

// S-22 hash routing (issue #47): the view lives in the URL fragment
// as `#/<view>[/<id>]?k=v&k2=v2`, so refresh/back/deep-links preserve
// it and the hash never reaches the gateway (SPA fallback serves
// index.html; zero Rust change).
//
// Parsing decisions (pinned by route.test.ts):
// - "" / "#" / "#/" (no segments) => dashboard, NOT a fallback (the
//   shell does not rewrite an absent hash on cold load).
// - Unknown view name, or more than two path segments
//   (`#/chat/a/b`), => dashboard with `fallback: true` and params/id
//   DROPPED; App replaces the hash with `#/dashboard` (no extra
//   history entry).
// - `id` is a single path segment; a malformed percent escape falls
//   back to the raw segment instead of throwing.
// - Trailing/duplicate slashes are normalized away (#/chat// ==
//   #/chat).
// - Params parse via URLSearchParams (duplicate keys: last wins);
//   toHash encodes via URLSearchParams in insertion order.

export const VIEW_NAMES = [
  "dashboard",
  "models",
  "playground",
  "runners",
  "routes",
  "tunes",
  "logs",
  "chat",
  "prompts",
  "benchmarks",
] as const;

export type ViewName = (typeof VIEW_NAMES)[number];

export interface Route {
  view: ViewName;
  id?: string;
  params: Record<string, string>;
  /// True only when parsing fell back to dashboard for an unknown
  /// view or extra segments (see header). Absent on the happy path.
  fallback?: boolean;
}

function dashboardFallback(): Route {
  return { view: "dashboard", params: {}, fallback: true };
}

function safeDecode(segment: string): string {
  try {
    return decodeURIComponent(segment);
  } catch {
    return segment;
  }
}

function isViewName(value: string): value is ViewName {
  return (VIEW_NAMES as readonly string[]).includes(value);
}

export function parseHash(hash: string): Route {
  const fragment = hash.startsWith("#") ? hash.slice(1) : hash;
  const queryIndex = fragment.indexOf("?");
  const pathPart = queryIndex >= 0 ? fragment.slice(0, queryIndex) : fragment;
  const queryPart = queryIndex >= 0 ? fragment.slice(queryIndex + 1) : "";
  // Object.fromEntries defines own properties (never invokes the
  // inherited __proto__ setter), so a `__proto__` param is stored
  // and survives serialization; duplicate keys keep last-wins.
  const params: Record<string, string> = Object.fromEntries(new URLSearchParams(queryPart));
  const segments = pathPart.split("/").filter((segment) => segment.length > 0);
  if (segments.length === 0) {
    return { view: "dashboard", params };
  }
  if (segments.length > 2) {
    return dashboardFallback();
  }
  const view = safeDecode(segments[0] ?? "");
  if (!isViewName(view)) {
    return dashboardFallback();
  }
  const idSegment = segments[1];
  if (idSegment === undefined) {
    return { view, params };
  }
  return { view, id: safeDecode(idSegment), params };
}

export function toHash(route: {
  view: ViewName;
  id?: string;
  params?: Record<string, string>;
}): string {
  const path =
    route.id !== undefined && route.id.length > 0
      ? `#/${route.view}/${encodeURIComponent(route.id)}`
      : `#/${route.view}`;
  const params = route.params ?? {};
  const query = new URLSearchParams(params).toString();
  return query.length > 0 ? `${path}?${query}` : path;
}

/// Hash-route state for the shell: parses `location.hash` once,
/// follows `hashchange` (back/forward and anchor clicks), and
/// exposes `navigate`. A push navigation assigns `location.hash`
/// (identical hash is a no-op, so back-stack never gains duplicate
/// entries). A `replace` navigation uses `history.replaceState`
/// (which fires no `hashchange`) and updates state directly — used
/// to strip consumed params and to clean up fallback URLs without
/// extra history entries.
export function useRoute(): readonly [
  Route,
  (
    route: { view: ViewName; id?: string; params?: Record<string, string> },
    opts?: { replace?: boolean },
  ) => void,
] {
  const [route, setRoute] = useState<Route>(() => parseHash(window.location.hash));

  useEffect(() => {
    const onHashChange = (): void => {
      setRoute(parseHash(window.location.hash));
    };
    window.addEventListener("hashchange", onHashChange);
    return () => window.removeEventListener("hashchange", onHashChange);
  }, []);

  const navigate = useCallback(
    (
      next: { view: ViewName; id?: string; params?: Record<string, string> },
      opts?: { replace?: boolean },
    ): void => {
      const hash = toHash(next);
      if (hash === window.location.hash) {
        return;
      }
      if (opts?.replace === true) {
        window.history.replaceState(null, "", hash);
        setRoute(parseHash(hash));
      } else {
        window.location.hash = hash;
      }
    },
    [],
  );

  return [route, navigate] as const;
}
