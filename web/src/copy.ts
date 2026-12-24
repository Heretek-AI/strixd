/// Web copy seam (S-48, issue #67): shared UI strings in one
/// typed place so wording changes land in a single diff and
/// tests can pin them. Seam only — no i18n runtime; per-view
/// copy modules can split out of here later without call-site
/// churn beyond imports.

// Nav labels keyed by area name (app/areas.tsx registry).
const NAV_COPY = {
  dashboard: "Dashboard",
  models: "Models & Recipes",
  runners: "Runners",
  routes: "Routes & API",
  logs: "Logs",
  chat: "Chat",
  prompts: "Prompts",
  benchmarks: "Benchmarks",
} as const;

export const COPY = {
  nav: NAV_COPY,
  actions: {
    retry: "Retry",
  },
  states: {
    loading: "Loading…",
    notAvailable: "Not available",
    tokenRequired: "Token required",
    storeNotConfigured:
      "Store not configured. Start strixd with a data directory (STATE_DIRECTORY, XDG_DATA_HOME, or HOME) and retry.",
  },
} as const;
