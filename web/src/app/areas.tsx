import {
  BenchmarksView,
  ChatView,
  DashboardView,
  LogsView,
  ModelsView,
  PromptsView,
  RoutesView,
  RunnersView,
} from "../views";
import { viewHref } from "./links";
import type { ViewName } from "./route";

// S-22 nav registry (issue #47): single source for the shell's
// areas — name, verbatim label, and view component. Both navs
// render from AREAS via NavList below (one markup generator, used
// twice), killing the duplicated desktop/mobile markup. Labels are
// the pre-S-22 NAV_ITEMS labels, verbatim (pinned by areas.test.ts,
// which also pins names to route.ts VIEW_NAMES order).
//
// Landmark decision: two <nav> landmarks on one page need distinct
// accessible names, so the desktop nav keeps aria-label="Primary"
// and the mobile nav is aria-label="Primary mobile".
export const AREAS = [
  { name: "dashboard", label: "Dashboard", View: DashboardView },
  { name: "models", label: "Models & Recipes", View: ModelsView },
  { name: "runners", label: "Runners", View: RunnersView },
  { name: "routes", label: "Routes & API", View: RoutesView },
  { name: "logs", label: "Logs", View: LogsView },
  { name: "chat", label: "Chat", View: ChatView },
  { name: "prompts", label: "Prompts", View: PromptsView },
  { name: "benchmarks", label: "Benchmarks", View: BenchmarksView },
] as const;

// ViewName itself is defined once in route.ts (derived from its
// VIEW_NAMES allowlist); AREAS names are pinned to that allowlist
// by areas.test.ts, and NavList below consumes the route type.

const ACTIVE_LINK_CLASS =
  "rounded-md bg-zinc-100 px-3 py-2 text-left text-sm font-medium text-zinc-900";
const IDLE_LINK_CLASS =
  "rounded-md px-3 py-2 text-left text-sm text-zinc-300 hover:bg-zinc-900 hover:text-zinc-100";

/// The one nav markup generator for both shell navs: anchors via
/// links.viewHref (hash navigation, not buttons), `aria-current`
/// on the active area's link in BOTH navs.
export function NavList({
  label,
  className,
  currentView,
}: {
  label: string;
  className: string;
  currentView: ViewName;
}) {
  return (
    <nav aria-label={label} className={className}>
      {AREAS.map((area) => (
        <a
          key={area.name}
          href={viewHref(area.name)}
          aria-current={area.name === currentView ? "page" : undefined}
          className={area.name === currentView ? ACTIVE_LINK_CLASS : IDLE_LINK_CLASS}
        >
          {area.label}
        </a>
      ))}
    </nav>
  );
}
