import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useState } from "react";
import {
  type DoctorReport,
  doctorSeverity,
  failingChecks,
  formatBytes,
  formatTemp,
  getDoctor,
  getSlots,
  type PromptRecord,
  percentUsed,
  pinSlot,
  type Slot,
  streamTelemetry,
  type TelemetrySnapshot,
  totalEstimatedBytes,
  unloadSlot,
} from "./api";
import {
  BenchmarksView,
  ChatView,
  LogsView,
  ModelsView,
  PromptsView,
  QueryError,
  RoutesView,
  RunnersView,
} from "./views";

export function formatMemoryGiB(bytes: number): string {
  const gib = bytes / (1024 * 1024 * 1024);
  return `${gib.toFixed(1)} GiB`;
}

type ViewName =
  | "dashboard"
  | "models"
  | "runners"
  | "routes"
  | "logs"
  | "chat"
  | "prompts"
  | "benchmarks";

const NAV_ITEMS: { name: ViewName; label: string }[] = [
  { name: "dashboard", label: "Dashboard" },
  { name: "models", label: "Models & Recipes" },
  { name: "runners", label: "Runners" },
  { name: "routes", label: "Routes & API" },
  { name: "logs", label: "Logs" },
  { name: "chat", label: "Chat" },
  { name: "prompts", label: "Prompts" },
  { name: "benchmarks", label: "Benchmarks" },
];

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : "Something went wrong.";
}

function useTelemetry(): TelemetrySnapshot | null {
  const [snapshot, setSnapshot] = useState<TelemetrySnapshot | null>(null);

  useEffect(() => {
    const controller = new AbortController();
    let cancelled = false;
    streamTelemetry(controller.signal, (next) => {
      if (!cancelled) {
        setSnapshot(next);
      }
    }).catch(() => {
      if (!cancelled) {
        setSnapshot(null);
      }
    });
    return () => {
      cancelled = true;
      controller.abort();
    };
  }, []);

  return snapshot;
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
        className="rounded-lg border border-red-900 bg-red-950/40 p-4 text-sm text-red-200"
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
        className="rounded-lg border border-amber-900 bg-amber-950/40 p-4 text-sm text-amber-200"
        role="alert"
      >
        <p className="font-medium">Doctor checks have warnings (AMD card: {failedCard}).</p>
        {warned.length > 0 ? <p className="mt-1">Warning checks: {warned.join(", ")}</p> : null}
      </div>
    );
  }
  return (
    <div className="rounded-lg border border-zinc-800 bg-zinc-900 p-4 text-sm text-zinc-300">
      <p>Doctor checks pass (AMD card: {failedCard}).</p>
    </div>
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

function TelemetryPanel({ snapshot }: { snapshot: TelemetrySnapshot | null }) {
  const gpuBusy = snapshot?.gpu_busy_percent ?? null;
  const sclk = snapshot?.sclk_mhz ?? null;
  return (
    <section aria-label="Telemetry" className="rounded-lg border border-zinc-800 bg-zinc-900 p-4">
      <h3 className="font-medium">Telemetry</h3>
      {snapshot === null ? (
        <p className="mt-2 text-sm text-zinc-400">Waiting for telemetry…</p>
      ) : (
        <div className="mt-4 grid gap-4">
          <MetricBar
            label="VRAM"
            used={snapshot.vram_used_bytes}
            total={snapshot.vram_total_bytes}
          />
          <MetricBar label="GTT" used={snapshot.gtt_used_bytes} total={snapshot.gtt_total_bytes} />
          <dl className="grid grid-cols-2 gap-x-4 gap-y-3 text-sm md:grid-cols-4">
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
      )}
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
        <h4 className="font-medium text-zinc-100">{slot.id}</h4>
        <span className={`rounded-full px-2 py-0.5 text-xs ${stateBadgeClass(slot.state)}`}>
          {slot.state}
        </span>
      </div>
      <dl className="mt-3 grid grid-cols-2 gap-x-4 gap-y-2 text-sm">
        <div>
          <dt className="text-zinc-500">Engine</dt>
          <dd className="text-zinc-200">{slot.engine}</dd>
        </div>
        <div>
          <dt className="text-zinc-500">Recipe</dt>
          <dd className="text-zinc-200">{slot.recipe_id}</dd>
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
        <button
          type="button"
          disabled={unloadMutation.isPending}
          onClick={() => unloadMutation.mutate()}
          className="rounded-md bg-zinc-800 px-3 py-1.5 text-sm text-zinc-200 hover:bg-zinc-700 disabled:opacity-50"
        >
          Unload
        </button>
      </div>
    </article>
  );
}

function Dashboard() {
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

      {doctorQuery.isPending ? (
        <p className="mt-4 text-sm text-zinc-400">Loading Doctor report…</p>
      ) : null}
      {doctorQuery.isError ? (
        <div className="mt-4">
          <QueryError
            message={errorMessage(doctorQuery.error)}
            onRetry={() => doctorQuery.refetch()}
          />
        </div>
      ) : null}
      {doctorQuery.data !== undefined ? (
        <div className="mt-4">
          <DoctorBanner report={doctorQuery.data} />
        </div>
      ) : null}

      <div className="mt-6 grid gap-6 lg:grid-cols-2">
        <TelemetryPanel snapshot={telemetry} />

        <section
          aria-label="Memory Budget"
          className="rounded-lg border border-zinc-800 bg-zinc-900 p-4"
        >
          <h3 className="font-medium">Memory Budget</h3>
          {slotsQuery.isPending ? (
            <p className="mt-2 text-sm text-zinc-400">Loading Slots…</p>
          ) : null}
          {slotsQuery.isError ? (
            <div className="mt-3">
              <QueryError
                message={errorMessage(slotsQuery.error)}
                onRetry={() => slotsQuery.refetch()}
              />
            </div>
          ) : (
            <>
              <p className="mt-2 text-sm text-zinc-300">
                {formatMemoryGiB(totalEstimatedBytes(slots))} estimated across {slots.length}{" "}
                {slots.length === 1 ? "Slot" : "Slots"}.
              </p>
              <p className="mt-2 text-sm text-zinc-500">
                The gateway API does not expose the configured Memory Budget ceiling, so a
                used-versus-total bar is unavailable here — only the estimated total from live Slots
                is shown.
              </p>
            </>
          )}
        </section>
      </div>

      <h3 className="mt-8 text-lg font-medium">Slots</h3>
      {slotsQuery.isPending ? <p className="mt-3 text-sm text-zinc-400">Loading Slots…</p> : null}
      {slotsQuery.isError ? (
        <div className="mt-3">
          <QueryError
            message={errorMessage(slotsQuery.error)}
            onRetry={() => slotsQuery.refetch()}
          />
        </div>
      ) : null}
      {slotsQuery.data !== undefined && slots.length === 0 ? (
        <p className="mt-3 text-sm text-zinc-400">No Slots are loaded.</p>
      ) : null}
      <div className="mt-4 grid gap-4 md:grid-cols-2">
        {slots.map((slot) => (
          <SlotCard key={slot.id} slot={slot} />
        ))}
      </div>
    </section>
  );
}

function NavButton({
  label,
  active,
  onSelect,
}: {
  label: string;
  active: boolean;
  onSelect: () => void;
}) {
  return (
    <button
      type="button"
      aria-current={active ? "page" : undefined}
      onClick={onSelect}
      className={
        active
          ? "rounded-md bg-zinc-100 px-3 py-2 text-left text-sm font-medium text-zinc-900"
          : "rounded-md px-3 py-2 text-left text-sm text-zinc-300 hover:bg-zinc-900 hover:text-zinc-100"
      }
    >
      {label}
    </button>
  );
}

function statusDotClass(report: DoctorReport | undefined, isError: boolean): string {
  if (isError) {
    return "bg-red-500";
  }
  if (report === undefined) {
    return "bg-zinc-600";
  }
  const severity = doctorSeverity(report);
  if (severity === "fail") {
    return "bg-red-500";
  }
  if (severity === "warn") {
    return "bg-amber-500";
  }
  return "bg-emerald-500";
}

export function App() {
  const [view, setView] = useState<ViewName>("dashboard");
  const [pendingPrompt, setPendingPrompt] = useState<PromptRecord | null>(null);
  const doctorQuery = useQuery({ queryKey: ["doctor"], queryFn: getDoctor });

  return (
    <div className="min-h-screen bg-zinc-950 text-zinc-100">
      <div className="flex min-h-screen">
        <aside className="sticky top-0 hidden h-screen w-60 shrink-0 flex-col border-r border-zinc-800 p-4 md:flex">
          <p className="text-lg font-semibold tracking-tight">strixd</p>
          <p className="mt-1 text-xs text-zinc-500">Strix Halo control plane</p>
          <nav aria-label="Primary" className="mt-6 flex flex-col gap-1">
            {NAV_ITEMS.map((item) => (
              <NavButton
                key={item.name}
                label={item.label}
                active={view === item.name}
                onSelect={() => setView(item.name)}
              />
            ))}
          </nav>
        </aside>

        <div className="min-w-0 flex-1">
          <header className="sticky top-0 z-10 border-b border-zinc-800 bg-zinc-950/95 px-4 py-3 md:px-8">
            <div className="flex items-center justify-between gap-4">
              <p className="text-base font-semibold md:hidden">strixd</p>
              <p className="hidden text-sm text-zinc-400 md:block">
                AMD Strix Halo (`gfx1151`) inference control plane
              </p>
              <p className="flex items-center gap-2 text-sm text-zinc-300">
                <span
                  className={`inline-block h-2.5 w-2.5 rounded-full ${statusDotClass(doctorQuery.data, doctorQuery.isError)}`}
                  aria-hidden="true"
                />
                <span>{doctorQuery.isPending ? "Checking gateway…" : "Gateway"}</span>
              </p>
            </div>
            <nav aria-label="Primary" className="mt-3 flex gap-1 overflow-x-auto md:hidden">
              {NAV_ITEMS.map((item) => (
                <NavButton
                  key={item.name}
                  label={item.label}
                  active={view === item.name}
                  onSelect={() => setView(item.name)}
                />
              ))}
            </nav>
          </header>

          <main className="mx-auto max-w-6xl p-4 md:p-8">
            {view === "dashboard" ? <Dashboard /> : null}
            {view === "models" ? <ModelsView /> : null}
            {view === "runners" ? <RunnersView /> : null}
            {view === "routes" ? <RoutesView /> : null}
            {view === "logs" ? <LogsView /> : null}
            {view === "chat" ? (
              <ChatView
                pendingPrompt={pendingPrompt}
                onConsumePendingPrompt={() => setPendingPrompt(null)}
              />
            ) : null}
            {view === "prompts" ? (
              <PromptsView
                onUseInChat={(prompt) => {
                  setPendingPrompt(prompt);
                  setView("chat");
                }}
              />
            ) : null}
            {view === "benchmarks" ? <BenchmarksView /> : null}
          </main>
        </div>
      </div>
    </div>
  );
}
