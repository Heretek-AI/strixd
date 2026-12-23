import { useQuery } from "@tanstack/react-query";
import { useState } from "react";
import { type DoctorReport, doctorSeverity, getDoctor, type PromptRecord } from "./api";
import { ErrorBoundary } from "./ui/ErrorBoundary";
import {
  BenchmarksView,
  ChatView,
  DashboardView,
  LogsView,
  ModelsView,
  PromptsView,
  RoutesView,
  RunnersView,
} from "./views";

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
            <ErrorBoundary key={view} resetKey={view}>
              {view === "dashboard" ? <DashboardView /> : null}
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
            </ErrorBoundary>
          </main>
        </div>
      </div>
    </div>
  );
}
