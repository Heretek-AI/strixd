import { toHash, type ViewName } from "./route";

// S-22: sole builder for internal cross-links. Every in-app `href`
// to a hash route goes through here (grep-auditable: no raw
// `#/<view>` literals elsewhere in new code), so encoding rules
// live in exactly one place (`toHash` in route.ts).

export function viewHref(view: ViewName, id?: string, params?: Record<string, string>): string {
  return toHash({ view, id, params });
}

/// Prompts -> Chat handoff link: carries the Prompt Library entry
/// id in the route (`#/chat?prompt=<id>`); ChatView fetches it by
/// id and applies it as the selected prompt.
export function promptHref(promptId: string): string {
  return viewHref("chat", undefined, { prompt: promptId });
}

/// Dashboard -> Logs deep link (S-77): carries the Slot id in the
/// route (`#/logs?slot=<id>`); LogsView honours it as the initial
/// selection when that Slot is live. Dead/failed Slots must not
/// use this helper — they render "logs no longer available".
export function slotLogsHref(slotId: string): string {
  return viewHref("logs", undefined, { slot: slotId });
}
