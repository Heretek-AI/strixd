import { useQuery } from "@tanstack/react-query";
import { useEffect, useRef, useState } from "react";
import { getSlotLogs, getSlots } from "../api";
import { errorMessage } from "../lib/errors";
import { QueryError } from "./QueryError";

export function LogsView() {
  const slotsQuery = useQuery({
    queryKey: ["slots"],
    queryFn: getSlots,
    refetchInterval: 5000,
  });
  const [selectedSlotId, setSelectedSlotId] = useState("");
  const [autoScroll, setAutoScroll] = useState(true);
  const logRef = useRef<HTMLPreElement>(null);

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

  const logsQuery = useQuery({
    queryKey: ["slot-logs", selectedSlotId],
    queryFn: () => getSlotLogs(selectedSlotId),
    enabled: selectedSlotId.length > 0,
    refetchInterval: 2000,
  });

  const lines = logsQuery.data?.lines ?? [];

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
        <p className="mt-6 text-sm text-zinc-400">No Slots yet, so there are no logs to show.</p>
      ) : null}

      {slots.length > 0 ? (
        <>
          <div className="mt-4 flex flex-wrap items-center gap-4">
            <label className="flex items-center gap-2 text-sm">
              <span className="text-zinc-400">Slot</span>
              <select
                aria-label="Slot"
                value={selectedSlotId}
                onChange={(event) => setSelectedSlotId(event.target.value)}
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
                onChange={(event) => setAutoScroll(event.target.checked)}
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
              <QueryError
                message={errorMessage(logsQuery.error)}
                onRetry={() => logsQuery.refetch()}
              />
            </div>
          ) : null}
          {!logsQuery.isError && lines.length === 0 ? (
            <p className="mt-4 text-sm text-zinc-400">No log lines yet for this Slot.</p>
          ) : null}
          <pre
            ref={(element) => {
              logRef.current = element;
              if (element !== null && autoScroll) {
                element.scrollTop = element.scrollHeight;
              }
            }}
            className="mt-4 max-h-[32rem] overflow-auto rounded-lg border border-zinc-800 bg-zinc-900 p-4 font-mono text-xs whitespace-pre-wrap text-zinc-200"
          >
            {lines.join("\n")}
          </pre>
        </>
      ) : null}
    </section>
  );
}
