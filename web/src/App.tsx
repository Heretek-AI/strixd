import { useQuery } from "@tanstack/react-query";
import { type ComponentType, useEffect } from "react";
import { type DoctorReport, getDoctor } from "./api";
import { AREAS, NavList, PhoneBar } from "./app/areas";
import { useRoute } from "./app/route";
import { doctorSeverity } from "./lib/format";
import { ErrorBoundary } from "./ui/ErrorBoundary";
import { ToastViewport } from "./ui/Toasts";
import { ChatView } from "./views";

// S-22 (issue #47): the shell is hash-routed. `useRoute` owns the
// current view/id/params; both navs render from the AREAS registry
// (app/areas.tsx) via one NavList generator. No view state or
// lifted prompt handoff remains here.

/// Honest header state word (S-55): text carries the doctor
/// state (the dot is decorative accompaniment, never the only
/// signal).
export function doctorHeaderWord(query: {
  isPending: boolean;
  isError: boolean;
  data: DoctorReport | undefined;
}): string {
  if (query.isPending) {
    return "Gateway · Checking…";
  }
  if (query.isError) {
    return "Gateway · Doctor unreachable";
  }
  if (query.data !== undefined) {
    const severity = doctorSeverity(query.data);
    if (severity === "fail") {
      return "Gateway · Doctor failing";
    }
    if (severity === "warn") {
      return "Gateway · Doctor warnings";
    }
  }
  return "Gateway · checks pass";
}

function statusDotClass(report: DoctorReport | undefined, isError: boolean): string {
  if (isError) {
    return "bg-err-fill";
  }
  if (report === undefined) {
    return "bg-hover-strong";
  }
  const severity = doctorSeverity(report);
  if (severity === "fail") {
    return "bg-err-fill";
  }
  if (severity === "warn") {
    return "bg-warn-fill";
  }
  return "bg-ok-fill";
}

export function App() {
  const [route, navigate] = useRoute();
  const doctorQuery = useQuery({ queryKey: ["doctor"], queryFn: getDoctor });

  // Unknown view / extra segments parse to a dashboard fallback:
  // clean the URL to #/dashboard with replaceState so no junk
  // history entry is left behind. An absent hash is not a fallback.
  useEffect(() => {
    if (route.fallback === true) {
      navigate({ view: "dashboard" }, { replace: true });
    }
  }, [route, navigate]);

  const activeArea = AREAS.find((area) => area.name === route.view);
  // ChatView is special-cased below with its route props; every
  // other registry View takes no props.
  const ActiveView = activeArea?.View as unknown as ComponentType | undefined;

  return (
    <div className="min-h-screen bg-bg text-fg">
      <div className="flex min-h-screen">
        <aside className="sticky top-0 hidden h-screen w-60 shrink-0 flex-col border-r border-line p-4 md:flex">
          <p className="text-lg font-semibold tracking-tight">strixd</p>
          <p className="mt-1 text-xs text-faint">Strix Halo control plane</p>
          <NavList label="Primary" currentView={route.view} className="mt-6 flex flex-col gap-1" />
        </aside>

        <div className="min-w-0 flex-1">
          <header className="sticky top-0 z-10 border-b border-line bg-bg/95 px-4 py-3 md:px-8">
            <div className="flex items-center justify-between gap-4">
              <p className="text-base font-semibold md:hidden">strixd</p>
              <p className="hidden text-sm text-mute md:block">
                AMD Strix Halo (`gfx1151`) inference control plane
              </p>
              <p className="flex items-center gap-2 text-sm text-fg-3">
                <span
                  className={`inline-block h-2.5 w-2.5 rounded-full ${statusDotClass(doctorQuery.data, doctorQuery.isError)}`}
                  aria-hidden="true"
                />
                <span>{doctorHeaderWord(doctorQuery)}</span>
              </p>
            </div>
          </header>

          {/* pb-24 reserves space for the fixed phone bottom bar
              (S-52) so page-end content (Logs <pre>, Chat composer)
              is never hidden under it; md:p-8 restores desktop. */}
          <main className="mx-auto max-w-6xl p-4 pb-24 md:p-8">
            {/* key=view (not view/id): ChatView replaces the route
                with #/chat/<id> mid-send when a chat is created, and
                an id-keyed boundary would remount it and lose the
                in-flight send. resetKey carries view+id so a caught
                error still resets when the id changes. */}
            <ErrorBoundary key={route.view} resetKey={`${route.view}/${route.id ?? ""}`}>
              {route.view === "chat" ? (
                <ChatView
                  promptId={route.params.prompt}
                  routeChatId={route.id}
                  onConsumePrompt={(chatId) =>
                    navigate({ view: "chat", id: chatId }, { replace: true })
                  }
                />
              ) : ActiveView !== undefined ? (
                <ActiveView />
              ) : null}
            </ErrorBoundary>
          </main>
        </div>
      </div>
      <PhoneBar currentView={route.view} />
      {/* W2-10 (#166): single toast viewport for the whole shell;
          destructive deletes settle through its Undo/Dismiss. */}
      <ToastViewport />
    </div>
  );
}
