import { useQuery } from "@tanstack/react-query";
import { useEffect, useRef, useState } from "react";
import { type DoctorReport, getDoctor, getSlotLogs, getSlots, type Slot } from "../api";
import { viewHref } from "../app/links";
import { useRoute } from "../app/route";
import { downloadText } from "../lib/download";
import { Button } from "../ui/Button";
import { DiagnosticsButton } from "../ui/DiagnosticsButton";
import { EmptyState } from "../ui/EmptyState";
import { SkeletonBlock, SkeletonRegion } from "../ui/Skeleton";
import { QueryError } from "./QueryError";

export function LogsView() {
  const slotsQuery = useQuery({
    queryKey: ["slots"],
    queryFn: getSlots,
    refetchInterval: 5000,
  });
  const doctorQuery = useQuery({ queryKey: ["doctor"], queryFn: getDoctor });
  // S-77 deep link (`#/logs?slot=<id>` via links.slotLogsHref):
  // honoured once per distinct param value, so a manual toolbar
  // change afterwards is not overridden by later polls.
  const [route] = useRoute();
  const requestedSlotId = route.params.slot ?? "";
  const [selectedSlotId, setSelectedSlotId] = useState(requestedSlotId);
  const appliedRequestedRef = useRef("");
  // Owned here (not in SlotLogsPanel) so the setting survives the
  // panel unmounting while the Slot list is temporarily empty.
  const [autoScroll, setAutoScroll] = useState(true);

  // S-77: persisted `failed` Slots (merged into the DTO) have no
  // live log ring to show — only live Slots are selectable here.
  const slots = (slotsQuery.data?.slots ?? []).filter((slot) => slot.state !== "failed");
  const firstSlotId = slots.length > 0 ? slots[0].id : "";

  // Reconcile selection against the live Slot list: keep the
  // current id while it exists; otherwise select the first
  // available id, or clear when the list is empty.
  useEffect(() => {
    if (slots.length === 0) {
      if (selectedSlotId.length > 0) {
        setSelectedSlotId("");
      }
      return;
    }
    if (
      requestedSlotId.length > 0 &&
      requestedSlotId !== appliedRequestedRef.current &&
      slots.some((slot) => slot.id === requestedSlotId)
    ) {
      appliedRequestedRef.current = requestedSlotId;
      if (selectedSlotId !== requestedSlotId) {
        setSelectedSlotId(requestedSlotId);
      }
      return;
    }
    if (!slots.some((slot) => slot.id === selectedSlotId)) {
      setSelectedSlotId(firstSlotId);
    }
  }, [selectedSlotId, firstSlotId, slots, requestedSlotId]);

  return (
    <section aria-label="Logs">
      <h2 className="text-xl font-semibold">Logs</h2>
      <p className="mt-1 text-sm text-mute">Per-Slot Engine output, refreshed every 2 seconds.</p>

      {slotsQuery.isPending ? <p className="mt-6 text-sm text-mute">Loading Slots…</p> : null}
      {slotsQuery.isError ? (
        <div className="mt-6">
          <QueryError error={slotsQuery.error} onRetry={() => slotsQuery.refetch()} />
        </div>
      ) : null}
      {slotsQuery.data !== undefined && slots.length === 0 ? (
        <EmptyState
          title="No Slots yet, so there are no logs to show."
          detail="Load a Slot first; its Engine output then appears here."
          action={
            <a
              href={viewHref("dashboard")}
              className="inline-block rounded-md bg-inverse px-3 py-1.5 text-sm font-medium text-inverse-fg"
            >
              Go to Dashboard
            </a>
          }
          className="mt-6"
        />
      ) : null}

      {slots.length > 0 ? (
        <SlotLogsPanel
          doctor={doctorQuery.data ?? null}
          slots={slots}
          selectedSlotId={selectedSlotId}
          onSelectSlot={setSelectedSlotId}
          autoScroll={autoScroll}
          onAutoScrollChange={setAutoScroll}
        />
      ) : null}
    </section>
  );
}

/// Client-side line filter for the Logs search box (S-54):
/// case-insensitive substring over already-fetched lines;
/// an empty query returns every line. The query cache is
/// never mutated — filtering is render-only.
export function filterLogLines(lines: string[], query: string): string[] {
  const needle = query.trim().toLowerCase();
  if (needle.length === 0) {
    return lines;
  }
  return lines.filter((line) => line.toLowerCase().includes(needle));
}

function LogsToolbar({
  slots,
  selectedSlotId,
  onSelectSlot,
  search,
  onSearch,
  paused,
  onTogglePause,
  wrap,
  onToggleWrap,
  autoScroll,
  onAutoScrollChange,
  visibleCount,
  totalCount,
  onDownload,
}: {
  slots: Array<{ id: string; recipe_id: string }>;
  selectedSlotId: string;
  onSelectSlot: (slotId: string) => void;
  search: string;
  onSearch: (value: string) => void;
  paused: boolean;
  onTogglePause: () => void;
  wrap: boolean;
  onToggleWrap: (enabled: boolean) => void;
  autoScroll: boolean;
  onAutoScrollChange: (enabled: boolean) => void;
  visibleCount: number;
  totalCount: number;
  onDownload: () => void;
}) {
  const filtering = search.trim().length > 0;
  return (
    <div className="mt-4 flex flex-wrap items-center gap-4">
      <label className="flex items-center gap-2 text-sm">
        <span className="text-mute">Slot</span>
        <select
          aria-label="Slot"
          value={selectedSlotId}
          onChange={(event) => onSelectSlot(event.target.value)}
          className="rounded-md border border-line-strong bg-bg px-3 py-2 text-fg"
        >
          {slots.map((slot) => (
            <option key={slot.id} value={slot.id}>
              {slot.id} ({slot.recipe_id})
            </option>
          ))}
        </select>
      </label>
      <label className="flex items-center gap-2 text-sm">
        <span className="text-mute">Search</span>
        <input
          type="search"
          aria-label="Search log lines"
          value={search}
          onChange={(event) => onSearch(event.target.value)}
          placeholder="Filter lines…"
          className="w-44 rounded-md border border-line-strong bg-bg px-3 py-2 text-fg"
        />
      </label>
      <Button variant="ghost" onClick={onTogglePause}>
        {paused ? "Resume" : "Pause"}
      </Button>
      <label className="flex items-center gap-2 text-sm text-fg-3">
        <input
          type="checkbox"
          checked={wrap}
          onChange={(event) => onToggleWrap(event.target.checked)}
          className="h-4 w-4"
        />
        Wrap
      </label>
      <label className="flex items-center gap-2 text-sm text-fg-3">
        <input
          type="checkbox"
          checked={autoScroll}
          onChange={(event) => onAutoScrollChange(event.target.checked)}
          className="h-4 w-4"
        />
        Auto-scroll
      </label>
      <Button variant="ghost" disabled={visibleCount === 0} onClick={onDownload}>
        Download
      </Button>
      <span className="text-sm text-faint">
        {filtering
          ? `${visibleCount} of ${totalCount} lines`
          : `${totalCount} ${totalCount === 1 ? "line" : "lines"}`}
      </span>
    </div>
  );
}

function SlotLogsPanel({
  doctor,
  slots,
  selectedSlotId,
  onSelectSlot,
  autoScroll,
  onAutoScrollChange,
}: {
  doctor: DoctorReport | null;
  slots: Slot[];
  selectedSlotId: string;
  onSelectSlot: (slotId: string) => void;
  autoScroll: boolean;
  onAutoScrollChange: (enabled: boolean) => void;
}) {
  const logRef = useRef<HTMLPreElement>(null);
  // S-54 toolbar state: search text + pause + wrap. Pause stops
  // the 2s refetch (and with it autoscroll churn) so scroll-up
  // reading is not fought; both reset when the Slot changes
  // (render-phase adjustment, React's documented pattern).
  const [search, setSearch] = useState("");
  const [paused, setPaused] = useState(false);
  const [wrap, setWrap] = useState(true);
  const [prevSlotId, setPrevSlotId] = useState(selectedSlotId);
  if (prevSlotId !== selectedSlotId) {
    setPrevSlotId(selectedSlotId);
    setPaused(false);
    setSearch("");
  }
  const logsQuery = useQuery({
    queryKey: ["slot-logs", selectedSlotId],
    queryFn: () => getSlotLogs(selectedSlotId),
    enabled: selectedSlotId.length > 0,
    refetchInterval: paused ? false : 2000,
  });
  const lines = logsQuery.data?.lines ?? [];
  const visibleLines = filterLogLines(lines, search);

  return (
    <>
      <LogsToolbar
        slots={slots}
        selectedSlotId={selectedSlotId}
        onSelectSlot={onSelectSlot}
        search={search}
        onSearch={setSearch}
        paused={paused}
        onTogglePause={() => setPaused((value) => !value)}
        wrap={wrap}
        onToggleWrap={setWrap}
        autoScroll={autoScroll}
        onAutoScrollChange={onAutoScrollChange}
        visibleCount={visibleLines.length}
        totalCount={lines.length}
        onDownload={() =>
          downloadText(`strixd-logs-${selectedSlotId}.log`, visibleLines.join("\n"), "text/plain")
        }
      />
      <div className="mt-3">
        <DiagnosticsButton
          doctor={doctor}
          slots={slots}
          getLines={async () => ({ slotId: selectedSlotId, lines: visibleLines })}
        />
      </div>

      {logsQuery.isError ? (
        <div className="mt-4">
          <QueryError error={logsQuery.error} onRetry={() => logsQuery.refetch()} />
        </div>
      ) : null}
      {/* Shared fixed-height container for skeleton, empty state,
          and populated logs alike, so pending -> loaded (including
          the empty response) never shifts the panel height. On an
          initial error there is no panel content to reserve for. */}
      <LogsPanelBody
        isPending={logsQuery.isPending}
        isError={logsQuery.isError}
        lines={lines}
        visibleLines={visibleLines}
        search={search}
        wrap={wrap}
        autoScroll={autoScroll}
        paused={paused}
        logRef={logRef}
      />
    </>
  );
}

function LogsPanelBody({
  isPending,
  isError,
  lines,
  visibleLines,
  search,
  wrap,
  autoScroll,
  paused,
  logRef,
}: {
  isPending: boolean;
  isError: boolean;
  lines: string[];
  visibleLines: string[];
  search: string;
  wrap: boolean;
  autoScroll: boolean;
  paused: boolean;
  logRef: React.RefObject<HTMLPreElement | null>;
}) {
  if (isError && lines.length === 0) {
    return null;
  }
  return (
    <div className="mt-4 h-[32rem]">
      {isPending ? (
        <SkeletonRegion label="Loading logs…" className="h-full">
          <SkeletonBlock className="h-full w-full rounded-lg border border-line" />
        </SkeletonRegion>
      ) : null}
      {!isPending && visibleLines.length > 0 ? (
        <pre
          ref={(element) => {
            logRef.current = element;
            if (element !== null && autoScroll && !paused) {
              element.scrollTop = element.scrollHeight;
            }
          }}
          className={`h-full overflow-auto rounded-lg border border-line bg-surface p-4 font-mono text-xs text-fg-2 ${
            wrap ? "whitespace-pre-wrap" : "whitespace-pre"
          }`}
        >
          {visibleLines.join("\n")}
        </pre>
      ) : null}
      {!isPending && !isError && lines.length === 0 ? (
        <EmptyState
          title="No log lines yet for this Slot."
          className="flex h-full flex-col items-center justify-center"
        />
      ) : null}
      {!isPending && lines.length > 0 && visibleLines.length === 0 ? (
        <EmptyState
          filtered
          title={`No log lines match "${search.trim()}".`}
          detail="Clear the search to see all lines."
          className="flex h-full flex-col items-center justify-center"
        />
      ) : null}
    </div>
  );
}
