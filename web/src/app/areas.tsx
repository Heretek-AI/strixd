import { useState } from "react";
import { COPY } from "../copy";
import {
  BenchmarksView,
  ChatView,
  DashboardView,
  LogsView,
  ModelsView,
  PlaygroundView,
  PromptsView,
  RoutesView,
  RunnersView,
  TunesView,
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
  { name: "dashboard", label: COPY.nav.dashboard, View: DashboardView },
  { name: "models", label: COPY.nav.models, View: ModelsView },
  { name: "playground", label: COPY.nav.playground, View: PlaygroundView },
  { name: "runners", label: COPY.nav.runners, View: RunnersView },
  { name: "routes", label: COPY.nav.routes, View: RoutesView },
  { name: "tunes", label: COPY.nav.tunes, View: TunesView },
  { name: "logs", label: COPY.nav.logs, View: LogsView },
  { name: "chat", label: COPY.nav.chat, View: ChatView },
  { name: "prompts", label: COPY.nav.prompts, View: PromptsView },
  { name: "benchmarks", label: COPY.nav.benchmarks, View: BenchmarksView },
] as const;

// ViewName itself is defined once in route.ts (derived from its
// VIEW_NAMES allowlist); AREAS names are pinned to that allowlist
// by areas.test.ts, and NavList below consumes the route type.

const ACTIVE_LINK_CLASS =
  "rounded-sm border-l-2 border-blood bg-raised px-3 py-2 text-left font-mono text-xs uppercase tracking-[0.12em] font-medium text-fg";
const IDLE_LINK_CLASS =
  "rounded-sm border-l-2 border-transparent px-3 py-2 text-left font-mono text-xs uppercase tracking-[0.12em] text-mute hover:border-line-strong hover:bg-surface hover:text-fg transition-colors";

/// The one nav markup generator for both shell navs: anchors via
/// links.viewHref (hash navigation, not buttons), `aria-current`
/// on the active area's link in BOTH navs.
/// Phone bottom bar primary slots (S-52, issue #71): four
/// areas + a More button opening the drawer with the rest.
/// Order is the product call from the issue, not AREAS order.
const PHONE_PRIMARY = ["dashboard", "models", "chat", "logs"] as const;

const PHONE_ACTIVE_CLASS =
  "flex min-h-11 flex-1 items-center justify-center rounded-md bg-inverse text-xs font-medium text-inverse-fg";
const PHONE_IDLE_CLASS =
  "flex min-h-11 flex-1 items-center justify-center rounded-md text-xs text-fg-3";

/// Fixed phone bottom bar (S-52): 4 primary links + More drawer
/// for the remaining areas; safe-area inset padding, ≥44px
/// targets, `aria-current` on the active slot (More carries it
/// when the current area lives in the drawer). Rendered only
/// below `md:` — desktop keeps the aside NavList.
export function PhoneBar({ currentView }: { currentView: ViewName }) {
  const [moreOpen, setMoreOpen] = useState(false);
  const byName = new Map(AREAS.map((area) => [area.name, area]));
  const primary = PHONE_PRIMARY.flatMap((name) => {
    const area = byName.get(name);
    return area === undefined ? [] : [area];
  });
  const secondary = AREAS.filter(
    (area) => !(PHONE_PRIMARY as readonly string[]).includes(area.name),
  );
  const inMore = secondary.some((area) => area.name === currentView);
  return (
    <div className="fixed inset-x-0 bottom-0 z-20 md:hidden">
      {moreOpen ? (
        <nav aria-label="More" className="flex flex-col border-t border-line bg-surface px-2 py-2">
          {secondary.map((area) => (
            <a
              key={area.name}
              href={viewHref(area.name)}
              aria-current={area.name === currentView ? "page" : undefined}
              onClick={() => setMoreOpen(false)}
              className={`flex min-h-11 items-center rounded-md px-3 py-2 text-sm ${
                area.name === currentView ? "bg-inverse font-medium text-inverse-fg" : "text-fg-3"
              }`}
            >
              {area.label}
            </a>
          ))}
        </nav>
      ) : null}
      <nav
        aria-label="Primary phone"
        className="flex gap-1 border-t border-line bg-bg/95 px-2 pt-1 pb-[max(0.25rem,env(safe-area-inset-bottom))]"
      >
        {primary.map((area) => (
          <a
            key={area.name}
            href={viewHref(area.name)}
            aria-current={area.name === currentView ? "page" : undefined}
            onClick={() => setMoreOpen(false)}
            className={area.name === currentView ? PHONE_ACTIVE_CLASS : PHONE_IDLE_CLASS}
          >
            {COPY.navShort[area.name as keyof typeof COPY.navShort] ?? area.label}
          </a>
        ))}
        <button
          type="button"
          aria-expanded={moreOpen}
          aria-current={inMore ? "page" : undefined}
          onClick={() => setMoreOpen((open) => !open)}
          className={inMore ? PHONE_ACTIVE_CLASS : PHONE_IDLE_CLASS}
        >
          {COPY.actions.more}
        </button>
      </nav>
    </div>
  );
}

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
