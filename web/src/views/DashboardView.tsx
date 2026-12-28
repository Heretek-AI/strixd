import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { type ReactNode, useEffect, useState } from "react";
import {
  type DoctorReport,
  getDoctor,
  getMemoryStatus,
  getSlotLogs,
  getSlots,
  type MemoryStatus,
  pinSlot,
  type Slot,
  type SlotBreakerState,
  type SlotTombstone,
  streamTelemetry,
  type TelemetrySnapshot,
  unloadSlot,
} from "../api";
import { slotLogsHref, viewHref } from "../app/links";
import { subscribeTokenChange } from "../lib/authEvents";
import { errorMessage } from "../lib/errors";
import {
  doctorSeverity,
  formatBytes,
  formatTemp,
  percentUsed,
  totalEstimatedBytes,
} from "../lib/format";
import { Button } from "../ui/Button";
import { ConfirmButton } from "../ui/ConfirmButton";
import { DiagnosticsButton } from "../ui/DiagnosticsButton";
import { EmptyState } from "../ui/EmptyState";
import { Progress } from "../ui/Progress";
import { SkeletonBlock, SkeletonRegion } from "../ui/Skeleton";
import { QueryError } from "./QueryError";
import { UsagePanel } from "./UsagePanel";

export function formatMemoryGiB(bytes: number): string {
  const gib = bytes / (1024 * 1024 * 1024);
  return `${gib.toFixed(1)} GiB`;
}
function useTelemetry(): { snapshot: TelemetrySnapshot | null; error: string | null } {
  const [snapshot, setSnapshot] = useState<TelemetrySnapshot | null>(null);
  const [error, setError] = useState<string | null>(null);
  // #254: re-authentication changes the stored bearer token without
  // reloading the shell; restart the telemetry stream with the new
  // credential instead of leaving the old 403 error stuck forever.
  const [tokenRevision, setTokenRevision] = useState(0);
  useEffect(() => subscribeTokenChange(() => setTokenRevision((current) => current + 1)), []);

  useEffect(() => {
    const controller = new AbortController();
    let cancelled = false;
    const revision = tokenRevision;
    setError(null);
    setSnapshot(null);
    streamTelemetry(controller.signal, (next) => {
      if (!cancelled && revision === tokenRevision) {
        setSnapshot(next);
        setError(null);
      }
    })
      .then(() => {
        // A clean end-of-body (or null body) also ends the stream:
        // without this, a close before the first sample leaves the
        // waiting skeleton up forever. Generic message — the close
        // may equally happen after samples (readings then go stale).
        if (!cancelled && revision === tokenRevision) {
          setError("Telemetry stream closed.");
        }
      })
      .catch((error_: unknown) => {
        if (!cancelled && revision === tokenRevision) {
          // Keep the last-good snapshot (if any) and surface the
          // failure so the panel does not spin in "waiting" forever.
          setError(errorMessage(error_));
        }
      });
    return () => {
      cancelled = true;
      controller.abort();
    };
  }, [tokenRevision]);

  return { snapshot, error };
}
export function DoctorBanner({
  report,
  onRecheck,
}: {
  report: DoctorReport;
  onRecheck?: () => void;
}) {
  const severity = doctorSeverity(report);
  const failed = report.checks.filter((check) => check.status === "fail");
  const warned = report.checks.filter((check) => check.status === "warn");
  const failedCard = report.amd_card ?? "none";
  const recheckRow =
    onRecheck !== undefined ? (
      <div className="mt-2">
        <Button variant="ghost" onClick={onRecheck}>
          Check again
        </Button>
      </div>
    ) : null;
  const checkRow = (check: (typeof failed)[number]) => (
    <li key={check.name} className="flex items-baseline justify-between gap-2">
      <span>
        {check.name}
        {check.detail.length > 0 ? `: ${check.detail}` : ""}
      </span>
      <a href={viewHref("logs")} className="shrink-0 underline">
        Logs
      </a>
    </li>
  );
  if (severity === "fail") {
    return (
      <div
        // biome-ignore lint/a11y/noNoninteractiveTabindex: scrollable region must be keyboard-focusable (axe scrollable-region-focusable; Safari adds no tab stop)
        tabIndex={0}
        className="max-h-full overflow-auto rounded-lg border border-err-line bg-err-subtle/40 p-4 text-sm text-err-2"
        role="alert"
      >
        <p className="font-medium">Doctor checks are failing (AMD card: {failedCard}).</p>
        {failed.length > 0 ? (
          <ul className="mt-1 grid gap-1">{failed.map(checkRow)}</ul>
        ) : (
          <p className="mt-1">The Doctor report is not ok.</p>
        )}
        {recheckRow}
      </div>
    );
  }
  if (severity === "warn") {
    return (
      <div
        // biome-ignore lint/a11y/noNoninteractiveTabindex: scrollable region must be keyboard-focusable (axe scrollable-region-focusable; Safari adds no tab stop)
        tabIndex={0}
        className="max-h-full overflow-auto rounded-lg border border-warn-line bg-warn-subtle/40 p-4 text-sm text-warn-fg"
        role="alert"
      >
        <p className="font-medium">Doctor checks have warnings (AMD card: {failedCard}).</p>
        {warned.length > 0 ? <ul className="mt-1 grid gap-1">{warned.map(checkRow)}</ul> : null}
        {recheckRow}
      </div>
    );
  }
  return (
    <section
      // biome-ignore lint/a11y/noNoninteractiveTabindex: scrollable region must be keyboard-focusable (axe scrollable-region-focusable; Safari adds no tab stop)
      tabIndex={0}
      aria-label="Doctor report"
      className="max-h-full overflow-auto rounded-lg border border-line bg-surface p-4 text-sm text-fg-3"
    >
      <p>Doctor checks pass (AMD card: {failedCard}).</p>
      {recheckRow}
    </section>
  );
}
function MetricBar({
  label,
  used,
  total,
}: {
  label: string;
  used: number | null;
  total: number | null;
}) {
  const percent = percentUsed(used, total);
  const usedLabel = used === null ? "—" : formatBytes(used);
  const totalLabel = total === null ? "—" : formatBytes(total);
  return (
    <div>
      <div className="flex items-baseline justify-between gap-2 text-sm">
        <span className="text-mute">{label}</span>
        <span className="text-fg-2">
          {usedLabel} / {totalLabel}
          {percent !== null ? ` (${percent}%)` : ""}
        </span>
      </div>
      <Progress className="mt-2" label={`${label} used`} percent={percent} />
    </div>
  );
}
function TelemetryPanel({
  snapshot,
  telemetryError,
}: Readonly<{
  snapshot: TelemetrySnapshot | null;
  telemetryError: string | null;
}>) {
  const gpuBusy = snapshot?.gpu_busy_percent ?? null;
  const sclk = snapshot?.sclk_mhz ?? null;
  let content: ReactNode;
  if (snapshot === null && telemetryError !== null) {
    // Min-height matches the skeleton/loaded body (mt-4 + two
    // metric bars + detail grid) so pending -> error does not
    // shrink the panel; longer messages grow beyond it.
    content = (
      <div className="mt-4 min-h-[12.25rem] 2xl:min-h-[9rem]">
        <p className="text-sm text-err" role="alert">
          Telemetry unavailable: {telemetryError}
        </p>
      </div>
    );
  } else if (snapshot === null) {
    content = (
      <SkeletonRegion label="Waiting for telemetry…">
        <div className="mt-4 grid gap-4" aria-hidden="true">
          <div>
            <div className="flex items-baseline justify-between gap-2">
              <SkeletonBlock className="h-5 w-10" />
              <SkeletonBlock className="h-5 w-32" />
            </div>
            <SkeletonBlock className="mt-2 h-2 rounded-full" />
          </div>
          <div>
            <div className="flex items-baseline justify-between gap-2">
              <SkeletonBlock className="h-5 w-10" />
              <SkeletonBlock className="h-5 w-32" />
            </div>
            <SkeletonBlock className="mt-2 h-2 rounded-full" />
          </div>
          {/* 2xl breakpoint: measured "Junction temp" wraps at
              md/lg widths (e.g. 1024px) in four columns but fits
              in two; skeleton and loaded dl share the class. */}
          <dl className="grid grid-cols-2 gap-x-4 gap-y-3 text-sm 2xl:grid-cols-4">
            <div>
              <SkeletonBlock className="h-4 w-16" />
              <SkeletonBlock className="mt-1 h-5 w-12" />
            </div>
            <div>
              <SkeletonBlock className="h-4 w-16" />
              <SkeletonBlock className="mt-1 h-5 w-12" />
            </div>
            <div>
              <SkeletonBlock className="h-4 w-20" />
              <SkeletonBlock className="mt-1 h-5 w-12" />
            </div>
            <div>
              <SkeletonBlock className="h-4 w-16" />
              <SkeletonBlock className="mt-1 h-5 w-16" />
            </div>
          </dl>
        </div>
      </SkeletonRegion>
    );
  } else {
    content = (
      <>
        {telemetryError !== null ? (
          <p className="mt-4 text-sm text-warn" role="alert">
            Telemetry stream failed — showing last readings ({telemetryError})
          </p>
        ) : null}
        <div className="mt-4 grid gap-4">
          <MetricBar
            label="VRAM"
            used={snapshot.vram_used_bytes}
            total={snapshot.vram_total_bytes}
          />
          <MetricBar label="GTT" used={snapshot.gtt_used_bytes} total={snapshot.gtt_total_bytes} />
          <dl className="grid grid-cols-2 gap-x-4 gap-y-3 text-sm 2xl:grid-cols-4">
            <div>
              <dt className="text-faint">GPU busy</dt>
              <dd className="text-fg-2">{gpuBusy === null ? "—" : `${gpuBusy}%`}</dd>
            </div>
            <div>
              <dt className="text-faint">Edge temp</dt>
              <dd className="text-fg-2">{formatTemp(snapshot.edge_temp_millicelsius)}</dd>
            </div>
            <div>
              <dt className="text-faint">Junction temp</dt>
              <dd className="text-fg-2">{formatTemp(snapshot.junction_temp_millicelsius)}</dd>
            </div>
            <div>
              <dt className="text-faint">Core clock</dt>
              <dd className="text-fg-2">{sclk === null ? "—" : `${sclk} MHz`}</dd>
            </div>
          </dl>
        </div>
      </>
    );
  }
  return (
    <section aria-label="Telemetry" className="slate rounded-sm border border-line bg-surface p-4">
      <h3 className="font-medium">Telemetry</h3>
      {content}
    </section>
  );
}
function stateBadgeClass(state: string): string {
  if (state === "running") {
    return "bg-ok-subtle text-ok";
  }
  if (state === "failed") {
    return "bg-err-deep text-err-2";
  }
  if (state === "starting" || state === "pending") {
    return "bg-warn-line text-warn-fg";
  }
  return "bg-raised text-fg-3";
}
/// Crash-loop breaker badge copy (S-77): mirrors the scheduler
/// gate states — parked is terminal until an operator reset,
/// backoff counts down to a half-open trial, and an expired
/// backoff reads as retry-allowed (never "healthy").
function breakerBadgeText(breaker: SlotBreakerState): string {
  if (breaker.parked) {
    return `Crash-loop breaker parked (${breaker.failures} load failures)`;
  }
  if (breaker.retry_after_secs !== null) {
    return `Crash-loop breaker backoff — retry in ${breaker.retry_after_secs}s (${breaker.failures} load failures)`;
  }
  return `Crash-loop breaker: ${breaker.failures} load failures (retry allowed)`;
}

function SlotBadges({ slot }: { slot: Slot }) {
  const badges: { text: string; className: string }[] = [];
  if (slot.stalled === true) {
    badges.push({
      text: "stalled — health probes failing",
      className: "bg-warn-line text-warn-fg",
    });
  }
  const breaker = slot.breaker ?? null;
  if (breaker !== null) {
    badges.push({
      text: breakerBadgeText(breaker),
      className: breaker.parked ? "bg-err-deep text-err-2" : "bg-warn-line text-warn-fg",
    });
  }
  if (badges.length === 0) {
    return null;
  }
  return (
    <div className="mt-2 flex flex-wrap gap-2">
      {badges.map((badge) => (
        <span key={badge.text} className={`rounded-full px-2 py-0.5 text-xs ${badge.className}`}>
          {badge.text}
        </span>
      ))}
    </div>
  );
}

export function SlotCard({ slot }: { slot: Slot }) {
  const queryClient = useQueryClient();
  const pinMutation = useMutation({
    mutationFn: (pinned: boolean) => pinSlot(slot.id, pinned),
    onSuccess: async () => {
      await queryClient.invalidateQueries({ queryKey: ["slots"] });
    },
  });
  const unloadMutation = useMutation({
    mutationFn: () => unloadSlot(slot.id),
    onSuccess: async () => {
      await queryClient.invalidateQueries({ queryKey: ["slots"] });
    },
  });
  const actionError = pinMutation.isError
    ? errorMessage(pinMutation.error)
    : unloadMutation.isError
      ? errorMessage(unloadMutation.error)
      : null;
  // S-77: persisted `failed` Slots are merged into this list for
  // visibility only — pin/unload act on live Slots, and a dead
  // Slot's log ring no longer exists.
  const failed = slot.state === "failed";

  return (
    <article className="rounded-lg border border-line bg-surface p-4">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h4
          // biome-ignore lint/a11y/noNoninteractiveTabindex: truncated value must be keyboard/touch revealable; focus expands it
          tabIndex={0}
          className="min-w-0 flex-1 truncate font-medium text-fg focus:overflow-visible focus:whitespace-normal"
          title={slot.id}
        >
          {slot.id}
        </h4>
        <span className={`rounded-full px-2 py-0.5 text-xs ${stateBadgeClass(slot.state)}`}>
          {slot.state}
        </span>
      </div>
      <SlotBadges slot={slot} />
      <dl className="mt-3 grid grid-cols-2 gap-x-4 gap-y-2 text-sm">
        <div className="min-w-0">
          <dt className="text-faint">Engine</dt>
          <dd
            // biome-ignore lint/a11y/noNoninteractiveTabindex: truncated value must be keyboard/touch revealable; focus expands it
            tabIndex={0}
            className="truncate text-fg-2 focus:overflow-visible focus:whitespace-normal"
            title={slot.engine}
          >
            {slot.engine}
          </dd>
        </div>
        <div className="min-w-0">
          <dt className="text-faint">Recipe</dt>
          <dd
            // biome-ignore lint/a11y/noNoninteractiveTabindex: truncated value must be keyboard/touch revealable; focus expands it
            tabIndex={0}
            className="truncate text-fg-2 focus:overflow-visible focus:whitespace-normal"
            title={slot.recipe_id}
          >
            {slot.recipe_id}
          </dd>
        </div>
        <div>
          <dt className="text-faint">Estimated memory</dt>
          <dd className="text-fg-2">{formatMemoryGiB(slot.estimated_ram_bytes)}</dd>
        </div>
        <div>
          <dt className="text-faint">Pinned</dt>
          <dd className="text-fg-2">{slot.pinned ? "★ pinned" : "not pinned"}</dd>
        </div>
      </dl>
      {failed ? (
        <p className="mt-3 text-sm text-err">
          Failed{slot.failure_reason ? `: ${slot.failure_reason}` : ": unknown reason"}. Logs no
          longer available for this Slot.
        </p>
      ) : null}
      {actionError !== null ? (
        <p className="mt-3 text-sm text-err" role="alert">
          {actionError}
        </p>
      ) : null}
      {!failed ? (
        <div className="mt-3 flex flex-wrap gap-2">
          <button
            type="button"
            disabled={pinMutation.isPending}
            onClick={() => pinMutation.mutate(!slot.pinned)}
            className="rounded-md bg-raised px-3 py-1.5 text-sm text-fg-2 hover:bg-hover disabled:opacity-50"
          >
            {slot.pinned ? "Unpin" : "Pin"}
          </button>
          <ConfirmButton
            label="Unload"
            confirmLabel={`Unload Slot ${slot.id}?`}
            consequence="Stops the Engine process now; the Recipe stays in the catalog and can load again on the next request."
            disabled={unloadMutation.isPending}
            onConfirm={() => unloadMutation.mutate()}
            className="rounded-md bg-raised px-3 py-1.5 text-sm text-fg-2 hover:bg-hover disabled:opacity-50"
          />
          <a
            href={slotLogsHref(slot.id)}
            aria-label={`Logs for Slot ${slot.id}`}
            className="rounded-md bg-raised px-3 py-1.5 text-sm text-fg-2 hover:bg-hover"
          >
            Logs
          </a>
        </div>
      ) : null}
    </article>
  );
}

function tombstoneExitText(tombstone: SlotTombstone): string {
  if (tombstone.exit_status !== undefined) {
    return tombstone.exit_status;
  }
  if (tombstone.exit_code !== undefined) {
    return `exit code ${tombstone.exit_code}`;
  }
  if (tombstone.exit_signal !== undefined) {
    return `signal ${tombstone.exit_signal}`;
  }
  return "unknown";
}

/// Dead-Slot tombstones (S-77): watchdog-retained records of
/// Slots that died and were pruned, with cause and flap count.
/// Tombstoned Slots have no live log ring, so no Logs link is
/// offered — the card says so instead of linking nowhere.
export function DeadSlotsPanel({ tombstones }: { tombstones: SlotTombstone[] }) {
  if (tombstones.length === 0) {
    return null;
  }
  return (
    <section aria-label="Dead Slots" className="mt-8">
      <h3 className="text-lg font-medium">Recently dead Slots</h3>
      <p className="mt-1 text-sm text-mute">
        These Slots died and were pruned by the watchdog. Logs for them are no longer available.
      </p>
      <div className="mt-4 grid gap-4 md:grid-cols-2">
        {tombstones.map((tombstone) => (
          <article
            key={`${tombstone.slot_id}-${tombstone.died_at_ms}`}
            className="rounded-lg border border-line bg-surface p-4"
          >
            <div className="flex flex-wrap items-center justify-between gap-2">
              <h4
                // biome-ignore lint/a11y/noNoninteractiveTabindex: truncated value must be keyboard/touch revealable; focus expands it
                tabIndex={0}
                className="min-w-0 flex-1 truncate font-medium text-fg focus:overflow-visible focus:whitespace-normal"
                title={tombstone.slot_id}
              >
                {tombstone.slot_id}
              </h4>
              <span className="rounded-full bg-err-deep px-2 py-0.5 text-xs text-err-2">
                flap count {tombstone.flap_count}
              </span>
            </div>
            <dl className="mt-3 grid grid-cols-2 gap-x-4 gap-y-2 text-sm">
              <div className="min-w-0">
                <dt className="text-faint">Recipe</dt>
                <dd className="truncate text-fg-2" title={tombstone.recipe_id ?? ""}>
                  {tombstone.recipe_id ?? "unknown"}
                </dd>
              </div>
              <div>
                <dt className="text-faint">Died</dt>
                <dd className="text-fg-2">{new Date(tombstone.died_at_ms).toISOString()}</dd>
              </div>
              <div className="min-w-0">
                <dt className="text-faint">Cause</dt>
                <dd className="truncate text-fg-2" title={tombstone.last_error}>
                  {tombstone.last_error}
                </dd>
              </div>
              <div>
                <dt className="text-faint">Exit</dt>
                <dd className="text-fg-2">{tombstoneExitText(tombstone)}</dd>
              </div>
            </dl>
            <p className="mt-3 text-sm text-faint">Logs no longer available.</p>
          </article>
        ))}
      </div>
    </section>
  );
}

function SlotCardSkeleton() {
  return (
    <article className="rounded-lg border border-line bg-surface p-4" aria-hidden="true">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <SkeletonBlock className="h-6 w-32" />
        <SkeletonBlock className="h-5 w-16 rounded-full" />
      </div>
      <dl className="mt-3 grid grid-cols-2 gap-x-4 gap-y-2 text-sm">
        <div>
          <SkeletonBlock className="h-4 w-12" />
          <SkeletonBlock className="mt-1 h-5 w-24" />
        </div>
        <div>
          <SkeletonBlock className="h-4 w-12" />
          <SkeletonBlock className="mt-1 h-5 w-24" />
        </div>
        <div>
          <SkeletonBlock className="h-4 w-28" />
          <SkeletonBlock className="mt-1 h-5 w-16" />
        </div>
        <div>
          <SkeletonBlock className="h-4 w-12" />
          <SkeletonBlock className="mt-1 h-5 w-20" />
        </div>
      </dl>
      <div className="mt-3 flex flex-wrap gap-2">
        <SkeletonBlock className="h-11 w-14 rounded-md" />
        <SkeletonBlock className="h-11 w-20 rounded-md" />
      </div>
    </article>
  );
}
const SEGMENT_CLASSES = [
  "bg-info-fill",
  "bg-ok-fill",
  "bg-warn-fill",
  "bg-err-fill",
  "bg-hover-strong",
];

export function MemoryBudgetPanel({
  slots,
  isPending,
  isError,
  error,
  onRetry,
  memory,
}: Readonly<{
  slots: Slot[];
  isPending: boolean;
  isError: boolean;
  error: unknown;
  onRetry: () => void;
  memory?: MemoryStatus;
}>) {
  const ceiling =
    memory !== undefined && memory.effective_allocatable_bytes > 0
      ? memory.effective_allocatable_bytes
      : null;
  const liveUsed = memory?.live_used_bytes ?? memory?.estimated_used_bytes ?? null;
  const free =
    ceiling !== null && liveUsed !== null
      ? Math.max(0, ceiling - Math.min(liveUsed, ceiling))
      : null;
  // Static explainer: rendered in both the pending and loaded
  // states (hidden only on error), so the pending skeleton only
  // has to reserve the data-dependent total line.
  const explainer = (
    <p className="mt-2 text-sm text-faint">
      {memory !== undefined && ceiling !== null && liveUsed !== null && free !== null
        ? `Memory ceiling: ${formatMemoryGiB(ceiling)} effective (${formatMemoryGiB(memory.configured_max_bytes)} configured, ${formatMemoryGiB(memory.configured_reserve_bytes)} reserve) · ${formatMemoryGiB(liveUsed)} live used · ${formatMemoryGiB(free)} free.`
        : "Memory ceiling unavailable — only the estimated total from live Slots is shown."}
    </p>
  );
  let body: ReactNode;
  if (isPending) {
    body = (
      <>
        <SkeletonRegion label="Loading Slots…">
          {/* Reserve only the data-dependent first paragraph
              (mt-2 + one text-sm line); the static explainer
              renders below in both states, so pending -> loaded
              keeps the same total height at every viewport width. */}
          <div className="mt-2 text-sm" aria-hidden="true">
            <SkeletonBlock className="h-5 w-56" />
          </div>
          {/* Reserve the segmented bar + one legend row (S-55)
              so pending -> loaded keeps the same panel height
              for the common single-Slot case. */}
          <div className="mt-3 h-3" aria-hidden="true">
            <SkeletonBlock className="h-3 w-full rounded-full" />
          </div>
          <div className="mt-2" aria-hidden="true">
            <SkeletonBlock className="h-4 w-40" />
          </div>
        </SkeletonRegion>
        {explainer}
      </>
    );
  } else if (isError) {
    body = (
      <div className="mt-3">
        <QueryError error={error} onRetry={onRetry} />
      </div>
    );
  } else {
    const total = totalEstimatedBytes(slots);
    const barTotal = ceiling ?? total;
    const extraLive =
      ceiling !== null && memory?.live_used_bytes != null
        ? Math.max(0, memory.live_used_bytes - total)
        : 0;
    body = (
      <>
        <p className="mt-2 text-sm text-fg-3">
          {formatMemoryGiB(total)} estimated across {slots.length}{" "}
          {slots.length === 1 ? "Slot" : "Slots"}.
        </p>
        {total > 0 ? (
          <>
            <div
              className="mt-3 flex h-3 overflow-hidden rounded-sm border border-line"
              role="img"
              aria-label={`Estimated memory by Slot: ${slots
                .map((slot) => `${slot.id} ${formatMemoryGiB(slot.estimated_ram_bytes)}`)
                .join(", ")}${
                ceiling !== null && liveUsed !== null && free !== null
                  ? `; effective ceiling ${formatMemoryGiB(ceiling)}, live used ${formatMemoryGiB(liveUsed)}, free ${formatMemoryGiB(free)}`
                  : ""
              }`}
            >
              {slots.map((slot, index) => (
                <div
                  key={slot.id}
                  className={SEGMENT_CLASSES[index % SEGMENT_CLASSES.length]}
                  style={{
                    width: `${Math.min(100, (slot.estimated_ram_bytes / barTotal) * 100)}%`,
                  }}
                />
              ))}
              {extraLive > 0 ? (
                <div
                  className="bg-hover-strong"
                  style={{ width: `${Math.min(100, (extraLive / barTotal) * 100)}%` }}
                />
              ) : null}
            </div>
            <ul className="mt-2 grid gap-1 text-xs text-fg-3">
              {slots.map((slot, index) => (
                <li key={slot.id} className="flex items-center gap-2">
                  <span
                    aria-hidden="true"
                    className={`h-2 w-2 shrink-0 rounded-full ${SEGMENT_CLASSES[index % SEGMENT_CLASSES.length]}`}
                  />
                  <span>
                    {slot.id} — {formatMemoryGiB(slot.estimated_ram_bytes)} estimated (
                    {Math.round((slot.estimated_ram_bytes / total) * 100)}%)
                  </span>
                </li>
              ))}
            </ul>
          </>
        ) : null}
        {explainer}
      </>
    );
  }
  return (
    <section
      aria-label="Memory Budget"
      className="slate rounded-sm border border-line bg-surface p-4"
    >
      <h3 className="font-medium">Memory Budget</h3>
      {body}
    </section>
  );
}

export function DashboardView() {
  const doctorQuery = useQuery({ queryKey: ["doctor"], queryFn: getDoctor });
  const memoryQuery = useQuery({ queryKey: ["memory"], queryFn: getMemoryStatus });
  const slotsQuery = useQuery({
    queryKey: ["slots"],
    queryFn: getSlots,
    refetchInterval: 5000,
  });
  const telemetry = useTelemetry();
  const slots = slotsQuery.data?.slots ?? [];
  // S-77: persisted `failed` Slots ride the same DTO list for
  // visibility; Memory Budget totals and the empty check count
  // live Slots only (a failed Slot consumes no memory).
  const liveSlots = slots.filter((slot) => slot.state !== "failed");
  const tombstones = slotsQuery.data?.tombstones ?? [];

  return (
    <section aria-label="Dashboard">
      <h2 className="font-display text-2xl font-bold tracking-[0.06em] text-fg uppercase">
        Dashboard
      </h2>

      {/* Shared bounded region for pending/error/loaded: fixed
          height (98px at phone width, 78px at md+) covering the
          healthy/warn/fail banners and the QueryError, so
          pending -> loaded never shifts. Longer detail lists and
          long error messages scroll inside the region (banner and
          error carry max-h-full overflow-auto) instead of growing
          it or being clipped. The region itself scrolls when a
          failed refetch stacks the error above the cached banner. */}
      {/* p-1 insets the scrollable region so the 4px focus-visible
          ring (2px outline + 2px offset in index.css) of the
          full-width banner/error is not clipped at its edges. */}
      <div className="mt-4 h-[6.125rem] overflow-auto p-1 md:h-[4.875rem]">
        {doctorQuery.isPending ? (
          <SkeletonRegion label="Loading Doctor report…">
            <div
              className="rounded-lg border border-line bg-surface p-4 text-sm"
              aria-hidden="true"
            >
              <SkeletonBlock className="h-5 w-64 max-w-full" />
            </div>
          </SkeletonRegion>
        ) : null}
        {doctorQuery.isError ? (
          <div className="max-h-full overflow-auto p-1">
            <QueryError error={doctorQuery.error} onRetry={() => doctorQuery.refetch()} />
          </div>
        ) : null}
        {doctorQuery.data !== undefined ? (
          <DoctorBanner report={doctorQuery.data} onRecheck={() => void doctorQuery.refetch()} />
        ) : null}
      </div>

      <div className="mt-3">
        <DiagnosticsButton
          doctor={doctorQuery.data ?? null}
          slots={slots}
          tombstones={tombstones}
          getLines={async () => {
            const first = liveSlots[0];
            if (first === undefined) {
              return { slotId: "", lines: [] };
            }
            const logs = await getSlotLogs(first.id);
            return { slotId: first.id, lines: logs.lines };
          }}
        />
      </div>

      <div className="mt-6 grid gap-6 lg:grid-cols-2">
        <TelemetryPanel snapshot={telemetry.snapshot} telemetryError={telemetry.error} />

        <MemoryBudgetPanel
          slots={liveSlots}
          isPending={slotsQuery.isPending}
          isError={slotsQuery.isError}
          error={slotsQuery.error}
          onRetry={() => slotsQuery.refetch()}
          memory={memoryQuery.data}
        />
      </div>

      <UsagePanel />

      <h3 className="mt-8 text-lg font-medium">Slots</h3>
      {slotsQuery.isPending ? (
        <SkeletonRegion label="Loading Slot list" className="mt-4">
          {/* One skeleton card: the loaded Slot count is unknown while
              pending, and a single row matches the first loaded row's
              height at every viewport (no CLS pending -> loaded). */}
          <div className="grid gap-4 md:grid-cols-2">
            <SlotCardSkeleton />
          </div>
        </SkeletonRegion>
      ) : null}
      {slotsQuery.isError ? (
        <div className="mt-3">
          <QueryError error={slotsQuery.error} onRetry={() => slotsQuery.refetch()} />
        </div>
      ) : null}
      {slotsQuery.data !== undefined && liveSlots.length === 0 ? (
        <EmptyState
          title="No Slots are loaded."
          detail="A Slot loads when a request needs a Recipe's Engine."
          action={
            <a
              href={viewHref("models")}
              className="inline-block rounded-md bg-inverse px-3 py-1.5 text-sm font-medium text-inverse-fg"
            >
              Browse Recipes
            </a>
          }
          className="mt-3"
        />
      ) : null}
      <div className="mt-4 grid gap-4 md:grid-cols-2">
        {slots.map((slot) => (
          <SlotCard key={slot.id} slot={slot} />
        ))}
      </div>

      <DeadSlotsPanel tombstones={tombstones} />
    </section>
  );
}
