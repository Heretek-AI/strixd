import { useQuery } from "@tanstack/react-query";
import { useEffect, useRef, useState } from "react";
import { getSlotLogs, getSlots } from "../api";
import { viewHref } from "../app/links";
import { errorMessage } from "../lib/errors";
import { EmptyState } from "../ui/EmptyState";
import { SkeletonBlock, SkeletonRegion } from "../ui/Skeleton";
import { QueryError } from "./QueryError";

export function LogsView() {
  const slotsQuery = useQuery({
    queryKey: ["slots"],
    queryFn: getSlots,
    refetchInterval: 5000,
  });
  const [selectedSlotId, setSelectedSlotId] = useState("");
  // Owned here (not in SlotLogsPanel) so the setting survives the
  // panel unmounting while the Slot list is temporarily empty.
  const [autoScroll, setAutoScroll] = useState(true);

  const slots = slotsQuery.data?.slots ?? [];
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
    if (!slots.some((slot) => slot.id === selectedSlotId)) {
      setSelectedSlotId(firstSlotId);
    }
  }, [selectedSlotId, firstSlotId, slots]);

  return (
    <section aria-label="Logs">
      <h2 className="text-xl font-semibold">Logs</h2>
      <p className="mt-1 text-sm text-zinc-400">
        Per-Slot Engine output, refreshed every 2 seconds.
      </p>

      {slotsQuery.isPending ? <p className="mt-6 text-sm text-zinc-400">Loading Slots…</p> : null}
      {slotsQuery.isError ? (
        <div className="mt-6">
          <QueryError
            message={errorMessage(slotsQuery.error)}
            onRetry={() => slotsQuery.refetch()}
          />
        </div>
      ) : null}
      {slotsQuery.data !== undefined && slots.length === 0 ? (
        <EmptyState
          title="No Slots yet, so there are no logs to show."
          detail="Load a Slot first; its Engine output then appears here."
          action={
            <a
              href={viewHref("dashboard")}
              className="inline-block rounded-md bg-zinc-100 px-3 py-1.5 text-sm font-medium text-zinc-900"
            >
              Go to Dashboard
            </a>
          }
          className="mt-6"
        />
      ) : null}

      {slots.length > 0 ? (
        <SlotLogsPanel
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

function SlotLogsPanel({
  slots,
  selectedSlotId,
  onSelectSlot,
  autoScroll,
  onAutoScrollChange,
}: {
  slots: Array<{ id: string; recipe_id: string }>;
  selectedSlotId: string;
  onSelectSlot: (slotId: string) => void;
  autoScroll: boolean;
  onAutoScrollChange: (enabled: boolean) => void;
}) {
  const logRef = useRef<HTMLPreElement>(null);
  const logsQuery = useQuery({
    queryKey: ["slot-logs", selectedSlotId],
    queryFn: () => getSlotLogs(selectedSlotId),
    enabled: selectedSlotId.length > 0,
    refetchInterval: 2000,
  });
  const lines = logsQuery.data?.lines ?? [];

  return (
    <>
      <div className="mt-4 flex flex-wrap items-center gap-4">
        <label className="flex items-center gap-2 text-sm">
          <span className="text-zinc-400">Slot</span>
          <select
            aria-label="Slot"
            value={selectedSlotId}
            onChange={(event) => onSelectSlot(event.target.value)}
            className="rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
          >
            {slots.map((slot) => (
              <option key={slot.id} value={slot.id}>
                {slot.id} ({slot.recipe_id})
              </option>
            ))}
          </select>
        </label>
        <label className="flex items-center gap-2 text-sm text-zinc-300">
          <input
            type="checkbox"
            checked={autoScroll}
            onChange={(event) => onAutoScrollChange(event.target.checked)}
            className="h-4 w-4"
          />
          Auto-scroll
        </label>
        <span className="text-sm text-zinc-500">
          {lines.length} {lines.length === 1 ? "line" : "lines"}
        </span>
      </div>

      {logsQuery.isError ? (
        <div className="mt-4">
          <QueryError message={errorMessage(logsQuery.error)} onRetry={() => logsQuery.refetch()} />
        </div>
      ) : null}
      {/* Shared fixed-height container for skeleton, empty state,
          and populated logs alike, so pending -> loaded (including
          the empty response) never shifts the panel height. On an
          initial error there is no panel content to reserve for. */}
      {!logsQuery.isError || lines.length > 0 ? (
        <div className="mt-4 h-[32rem]">
          {logsQuery.isPending ? (
            <SkeletonRegion label="Loading logs…" className="h-full">
              <SkeletonBlock className="h-full w-full rounded-lg border border-zinc-800" />
            </SkeletonRegion>
          ) : null}
          {!logsQuery.isPending && lines.length > 0 ? (
            <pre
              ref={(element) => {
                logRef.current = element;
                if (element !== null && autoScroll) {
                  element.scrollTop = element.scrollHeight;
                }
              }}
              className="h-full overflow-auto rounded-lg border border-zinc-800 bg-zinc-900 p-4 font-mono text-xs whitespace-pre-wrap text-zinc-200"
            >
              {lines.join("\n")}
            </pre>
          ) : null}
          {!logsQuery.isPending && !logsQuery.isError && lines.length === 0 ? (
            <EmptyState
              title="No log lines yet for this Slot."
              className="flex h-full flex-col items-center justify-center"
            />
          ) : null}
        </div>
      ) : null}
    </>
  );
}
