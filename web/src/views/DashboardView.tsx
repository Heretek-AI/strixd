import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { type ReactNode, useEffect, useState } from "react";
import {
  type DoctorReport,
  getDoctor,
  getSlots,
  pinSlot,
  type Slot,
  streamTelemetry,
  type TelemetrySnapshot,
  unloadSlot,
} from "../api";
import { viewHref } from "../app/links";
import { errorMessage } from "../lib/errors";
import {
  doctorSeverity,
  failingChecks,
  formatBytes,
  formatTemp,
  percentUsed,
  totalEstimatedBytes,
} from "../lib/format";
import { ConfirmButton } from "../ui/ConfirmButton";
import { EmptyState } from "../ui/EmptyState";
import { SkeletonBlock, SkeletonRegion } from "../ui/Skeleton";
import { QueryError } from "./QueryError";

export function formatMemoryGiB(bytes: number): string {
  const gib = bytes / (1024 * 1024 * 1024);
  return `${gib.toFixed(1)} GiB`;
}
function useTelemetry(): { snapshot: TelemetrySnapshot | null; error: string | null } {
  const [snapshot, setSnapshot] = useState<TelemetrySnapshot | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    const controller = new AbortController();
    let cancelled = false;
    streamTelemetry(controller.signal, (next) => {
      if (!cancelled) {
        setSnapshot(next);
        setError(null);
      }
    })
      .then(() => {
        // A clean end-of-body (or null body) also ends the stream:
        // without this, a close before the first sample leaves the
        // waiting skeleton up forever. Generic message — the close
        // may equally happen after samples (readings then go stale).
        if (!cancelled) {
          setError("Telemetry stream closed.");
        }
      })
      .catch((error_: unknown) => {
        if (!cancelled) {
          // Keep the last-good snapshot (if any) and surface the
          // failure so the panel does not spin in "waiting" forever.
          setError(errorMessage(error_));
        }
      });
    return () => {
      cancelled = true;
      controller.abort();
    };
  }, []);

  return { snapshot, error };
}
function DoctorBanner({ report }: { report: DoctorReport }) {
  const severity = doctorSeverity(report);
  const failed = failingChecks(report);
  const warned = report.checks
    .filter((check) => check.status === "warn")
    .map((check) => check.name);
  const failedCard = report.amd_card ?? "none";
  if (severity === "fail") {
    return (
      <div
        // biome-ignore lint/a11y/noNoninteractiveTabindex: scrollable region must be keyboard-focusable (axe scrollable-region-focusable; Safari adds no tab stop)
        tabIndex={0}
        className="max-h-full overflow-auto rounded-lg border border-red-900 bg-red-950/40 p-4 text-sm text-red-200"
        role="alert"
      >
        <p className="font-medium">Doctor checks are failing (AMD card: {failedCard}).</p>
        {failed.length > 0 ? <p className="mt-1">Failing checks: {failed.join(", ")}</p> : null}
        {!report.ok && failed.length === 0 ? (
          <p className="mt-1">The Doctor report is not ok.</p>
        ) : null}
      </div>
    );
  }
  if (severity === "warn") {
    return (
      <div
        // biome-ignore lint/a11y/noNoninteractiveTabindex: scrollable region must be keyboard-focusable (axe scrollable-region-focusable; Safari adds no tab stop)
        tabIndex={0}
        className="max-h-full overflow-auto rounded-lg border border-amber-900 bg-amber-950/40 p-4 text-sm text-amber-200"
        role="alert"
      >
        <p className="font-medium">Doctor checks have warnings (AMD card: {failedCard}).</p>
        {warned.length > 0 ? <p className="mt-1">Warning checks: {warned.join(", ")}</p> : null}
      </div>
    );
  }
  return (
    <section
      // biome-ignore lint/a11y/noNoninteractiveTabindex: scrollable region must be keyboard-focusable (axe scrollable-region-focusable; Safari adds no tab stop)
      tabIndex={0}
      aria-label="Doctor report"
      className="max-h-full overflow-auto rounded-lg border border-zinc-800 bg-zinc-900 p-4 text-sm text-zinc-300"
    >
      <p>Doctor checks pass (AMD card: {failedCard}).</p>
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
        <span className="text-zinc-400">{label}</span>
        <span className="text-zinc-200">
          {usedLabel} / {totalLabel}
          {percent !== null ? ` (${percent}%)` : ""}
        </span>
      </div>
      <div
        className="mt-2 h-2 overflow-hidden rounded-full bg-zinc-800"
        role="progressbar"
        aria-label={`${label} used`}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={percent ?? 0}
      >
        <div className="h-full bg-sky-500" style={{ width: `${percent ?? 0}%` }} />
      </div>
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
        <p className="text-sm text-red-300" role="alert">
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
          <p className="mt-4 text-sm text-amber-300" role="alert">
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
              <dt className="text-zinc-500">GPU busy</dt>
              <dd className="text-zinc-200">{gpuBusy === null ? "—" : `${gpuBusy}%`}</dd>
            </div>
            <div>
              <dt className="text-zinc-500">Edge temp</dt>
              <dd className="text-zinc-200">{formatTemp(snapshot.edge_temp_millicelsius)}</dd>
            </div>
            <div>
              <dt className="text-zinc-500">Junction temp</dt>
              <dd className="text-zinc-200">{formatTemp(snapshot.junction_temp_millicelsius)}</dd>
            </div>
            <div>
              <dt className="text-zinc-500">Core clock</dt>
              <dd className="text-zinc-200">{sclk === null ? "—" : `${sclk} MHz`}</dd>
            </div>
          </dl>
        </div>
      </>
    );
  }
  return (
    <section aria-label="Telemetry" className="rounded-lg border border-zinc-800 bg-zinc-900 p-4">
      <h3 className="font-medium">Telemetry</h3>
      {content}
    </section>
  );
}
function stateBadgeClass(state: string): string {
  if (state === "running") {
    return "bg-emerald-900 text-emerald-200";
  }
  if (state === "failed") {
    return "bg-red-900 text-red-200";
  }
  if (state === "starting" || state === "pending") {
    return "bg-amber-900 text-amber-200";
  }
  return "bg-zinc-800 text-zinc-300";
}
function SlotCard({ slot }: { slot: Slot }) {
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

  return (
    <article className="rounded-lg border border-zinc-800 bg-zinc-900 p-4">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h4
          // biome-ignore lint/a11y/noNoninteractiveTabindex: truncated value must be keyboard/touch revealable; focus expands it
          tabIndex={0}
          className="min-w-0 flex-1 truncate font-medium text-zinc-100 focus:overflow-visible focus:whitespace-normal"
          title={slot.id}
        >
          {slot.id}
        </h4>
        <span className={`rounded-full px-2 py-0.5 text-xs ${stateBadgeClass(slot.state)}`}>
          {slot.state}
        </span>
      </div>
      <dl className="mt-3 grid grid-cols-2 gap-x-4 gap-y-2 text-sm">
        <div className="min-w-0">
          <dt className="text-zinc-500">Engine</dt>
          <dd
            // biome-ignore lint/a11y/noNoninteractiveTabindex: truncated value must be keyboard/touch revealable; focus expands it
            tabIndex={0}
            className="truncate text-zinc-200 focus:overflow-visible focus:whitespace-normal"
            title={slot.engine}
          >
            {slot.engine}
          </dd>
        </div>
        <div className="min-w-0">
          <dt className="text-zinc-500">Recipe</dt>
          <dd
            // biome-ignore lint/a11y/noNoninteractiveTabindex: truncated value must be keyboard/touch revealable; focus expands it
            tabIndex={0}
            className="truncate text-zinc-200 focus:overflow-visible focus:whitespace-normal"
            title={slot.recipe_id}
          >
            {slot.recipe_id}
          </dd>
        </div>
        <div>
          <dt className="text-zinc-500">Estimated memory</dt>
          <dd className="text-zinc-200">{formatMemoryGiB(slot.estimated_ram_bytes)}</dd>
        </div>
        <div>
          <dt className="text-zinc-500">Pinned</dt>
          <dd className="text-zinc-200">{slot.pinned ? "★ pinned" : "not pinned"}</dd>
        </div>
      </dl>
      {actionError !== null ? (
        <p className="mt-3 text-sm text-red-300" role="alert">
          {actionError}
        </p>
      ) : null}
      <div className="mt-3 flex flex-wrap gap-2">
        <button
          type="button"
          disabled={pinMutation.isPending}
          onClick={() => pinMutation.mutate(!slot.pinned)}
          className="rounded-md bg-zinc-800 px-3 py-1.5 text-sm text-zinc-200 hover:bg-zinc-700 disabled:opacity-50"
        >
          {slot.pinned ? "Unpin" : "Pin"}
        </button>
        <ConfirmButton
          label="Unload"
          confirmLabel={`Unload Slot ${slot.id}?`}
          consequence="Stops the Engine process now; the Recipe stays in the catalog and can load again on the next request."
          disabled={unloadMutation.isPending}
          onConfirm={() => unloadMutation.mutate()}
          className="rounded-md bg-zinc-800 px-3 py-1.5 text-sm text-zinc-200 hover:bg-zinc-700 disabled:opacity-50"
        />
      </div>
    </article>
  );
}
function SlotCardSkeleton() {
  return (
    <article className="rounded-lg border border-zinc-800 bg-zinc-900 p-4" aria-hidden="true">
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
        <SkeletonBlock className="h-8 w-14 rounded-md" />
        <SkeletonBlock className="h-8 w-20 rounded-md" />
      </div>
    </article>
  );
}
function MemoryBudgetPanel({
  slots,
  isPending,
  isError,
  error,
  onRetry,
}: Readonly<{
  slots: Slot[];
  isPending: boolean;
  isError: boolean;
  error: unknown;
  onRetry: () => void;
}>) {
  // Static explainer: rendered in both the pending and loaded
  // states (hidden only on error), so the pending skeleton only
  // has to reserve the data-dependent total line.
  const explainer = (
    <p className="mt-2 text-sm text-zinc-500">
      The gateway API does not expose the configured Memory Budget ceiling, so a used-versus-total
      bar is unavailable here — only the estimated total from live Slots is shown.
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
        </SkeletonRegion>
        {explainer}
      </>
    );
  } else if (isError) {
    body = (
      <div className="mt-3">
        <QueryError message={errorMessage(error)} onRetry={onRetry} />
      </div>
    );
  } else {
    body = (
      <>
        <p className="mt-2 text-sm text-zinc-300">
          {formatMemoryGiB(totalEstimatedBytes(slots))} estimated across {slots.length}{" "}
          {slots.length === 1 ? "Slot" : "Slots"}.
        </p>
        {explainer}
      </>
    );
  }
  return (
    <section
      aria-label="Memory Budget"
      className="rounded-lg border border-zinc-800 bg-zinc-900 p-4"
    >
      <h3 className="font-medium">Memory Budget</h3>
      {body}
    </section>
  );
}

export function DashboardView() {
  const doctorQuery = useQuery({ queryKey: ["doctor"], queryFn: getDoctor });
  const slotsQuery = useQuery({
    queryKey: ["slots"],
    queryFn: getSlots,
    refetchInterval: 5000,
  });
  const telemetry = useTelemetry();
  const slots = slotsQuery.data?.slots ?? [];

  return (
    <section aria-label="Dashboard">
      <h2 className="text-xl font-semibold">Dashboard</h2>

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
              className="rounded-lg border border-zinc-800 bg-zinc-900 p-4 text-sm"
              aria-hidden="true"
            >
              <SkeletonBlock className="h-5 w-64 max-w-full" />
            </div>
          </SkeletonRegion>
        ) : null}
        {doctorQuery.isError ? (
          <div className="max-h-full overflow-auto p-1">
            <QueryError
              message={errorMessage(doctorQuery.error)}
              onRetry={() => doctorQuery.refetch()}
            />
          </div>
        ) : null}
        {doctorQuery.data !== undefined ? <DoctorBanner report={doctorQuery.data} /> : null}
      </div>

      <div className="mt-6 grid gap-6 lg:grid-cols-2">
        <TelemetryPanel snapshot={telemetry.snapshot} telemetryError={telemetry.error} />

        <MemoryBudgetPanel
          slots={slots}
          isPending={slotsQuery.isPending}
          isError={slotsQuery.isError}
          error={slotsQuery.error}
          onRetry={() => slotsQuery.refetch()}
        />
      </div>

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
          <QueryError
            message={errorMessage(slotsQuery.error)}
            onRetry={() => slotsQuery.refetch()}
          />
        </div>
      ) : null}
      {slotsQuery.data !== undefined && slots.length === 0 ? (
        <EmptyState
          title="No Slots are loaded."
          detail="A Slot loads when a request needs a Recipe's Engine."
          action={
            <a
              href={viewHref("models")}
              className="inline-block rounded-md bg-zinc-100 px-3 py-1.5 text-sm font-medium text-zinc-900"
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
    </section>
  );
}
