import { useQuery, useQueryClient } from "@tanstack/react-query";
import { type ComponentType, useEffect, useState } from "react";
import { type AuthStatus, type DoctorReport, getAuthStatus, getDoctor } from "./api";
import { AREAS, NavList, PhoneBar } from "./app/areas";
import { useRoute } from "./app/route";
import { subscribeUnauthorized } from "./lib/authEvents";
import { doctorSeverity } from "./lib/format";
import { shellHardware } from "./lib/hardware";
import { AuthGate } from "./ui/AuthGate";
import { ErrorBoundary } from "./ui/ErrorBoundary";
import { ToastViewport } from "./ui/Toasts";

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

export function authHeaderWord(status: AuthStatus | undefined, isPending: boolean): string {
  if (status === undefined) {
    return isPending ? "Checking…" : "Auth unknown";
  }
  if (!status.auth_required) {
    return "Local access";
  }
  switch (status.presented_tier) {
    case "ui_token":
      return "Signed in";
    case "api_key":
      return "API key";
    case "api_key_admin":
      return "Admin key";
    default:
      return "Sign in";
  }
}

function authDotClass(status: AuthStatus | undefined): string {
  if (status === undefined) {
    return "bg-hover-strong";
  }
  if (status.auth_required && status.presented_tier === "unauthenticated") {
    return "bg-err-fill";
  }
  return "bg-ok-fill";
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

/// A management-UI session admits the WebUI only when auth is not
/// required (loopback) or the presented credential is the UI token
/// or an admin-scoped API key. Inference-scoped API keys (`api_key`)
/// authenticate `/v1/*` but get 403 on every management route, so
/// they must stay behind the gate with scope guidance instead of
/// unlocking an all-403 shell (#254).
export function authAdmitsManagement(status: AuthStatus | undefined): boolean {
  if (status === undefined) {
    return false;
  }
  if (!status.auth_required) {
    return true;
  }
  return status.presented_tier === "ui_token" || status.presented_tier === "api_key_admin";
}

export function App() {
  const [route, navigate] = useRoute();
  const queryClient = useQueryClient();
  const authQuery = useQuery({ queryKey: ["authStatus"], queryFn: getAuthStatus, retry: false });
  const [authModalOpen, setAuthModalOpen] = useState(false);
  const [authExpired, setAuthExpired] = useState(false);

  // PB-01: any 401 from a live request opens the single auth gate
  // instead of letting every query render its own "Token required"
  // error box.
  useEffect(() => subscribeUnauthorized(() => setAuthExpired(true)), []);

  const auth = authQuery.data;
  const authRejected = authExpired || (auth !== undefined && !authAdmitsManagement(auth));
  // #254: doctor (and therefore every view query) must not fire
  // before the access posture is known or while the gate is up;
  // otherwise a brand-new LAN load logs a 401 and falsely sets the
  // expired-token state.
  const doctorQuery = useQuery({
    queryKey: ["doctor"],
    queryFn: getDoctor,
    enabled: auth !== undefined && authAdmitsManagement(auth) && !authExpired,
  });
  const recheckAuth = () => {
    setAuthExpired(false);
    void authQuery.refetch().then(() => queryClient.invalidateQueries());
  };

  // Unknown view / extra segments parse to a dashboard fallback:
  // clean the URL to #/dashboard with replaceState so no junk
  // history entry is left behind. An absent hash is not a fallback.
  useEffect(() => {
    if (route.fallback === true) {
      navigate({ view: "dashboard" }, { replace: true });
    }
  }, [route, navigate]);

  const activeArea = AREAS.find((area) => area.name === route.view);
  // Every registry View takes no props.
  const ActiveView = activeArea?.View as unknown as ComponentType | undefined;
  const hardware = shellHardware(doctorQuery.data);

  // Do not mount authenticated views before the access posture is
  // known (or while the gate is required): that is what produced a
  // page full of 401 QueryErrors on a LAN/Tailnet bind.
  if (authQuery.isPending && auth === undefined) {
    return (
      <div className="flex min-h-screen items-center justify-center bg-bg text-fg">
        <p className="label-mono">Checking gateway access…</p>
      </div>
    );
  }
  if (authRejected) {
    return (
      <AuthGate
        status={auth}
        expired={authExpired}
        onAuthenticated={recheckAuth}
        onCleared={recheckAuth}
      />
    );
  }

  return (
    <div className="min-h-screen bg-bg text-fg">
      <div className="flex min-h-screen">
        <aside className="sticky top-0 hidden h-screen w-64 shrink-0 flex-col border-r border-line bg-surface/60 p-5 md:flex">
          <div className="border-b border-line pb-4">
            <div className="flex items-center gap-2">
              <span className="text-blood text-lg leading-none" aria-hidden="true">
                ⛧
              </span>
              <p className="font-display text-xl font-bold tracking-[0.12em] text-fg uppercase">
                strixd
              </p>
            </div>
            <p className="label-mono mt-1.5">Heretek-AI · Operator Console</p>
          </div>
          <NavList label="Primary" currentView={route.view} className="mt-5 flex flex-col gap-1" />
          <div className="mt-auto border-t border-line pt-4">
            <p className="font-mono text-[10px] tracking-[0.1em] text-mute uppercase whitespace-nowrap">
              {hardware.footerLabel}
            </p>
          </div>
        </aside>

        <div className="min-w-0 flex-1">
          <header className="sticky top-0 z-10 border-b border-line bg-bg/95 px-4 py-3 backdrop-blur-xs md:px-8">
            <div className="flex items-center justify-between gap-4">
              <p className="flex items-center gap-1.5 font-display text-base font-bold tracking-[0.12em] uppercase md:hidden">
                <span className="text-blood" aria-hidden="true">
                  ⛧
                </span>
                <span>strixd</span>
              </p>
              <p className="label-mono hidden md:block">
                {hardware.card !== null ? (
                  <>
                    AMD {hardware.card}
                    {hardware.gfx !== null && hardware.gfx !== hardware.card ? (
                      <>
                        {" "}
                        <span className="text-fg-2">{hardware.gfx}</span>
                      </>
                    ) : null}
                  </>
                ) : (
                  "Hardware unknown"
                )}{" "}
                · Inference Control Plane
              </p>
              <div className="flex items-center gap-2">
                <p className="flex items-center gap-2 rounded-sm border border-line bg-surface px-2.5 py-1 font-mono text-xs text-fg-2">
                  <span
                    className={`inline-block h-2 w-2 rounded-full ${statusDotClass(doctorQuery.data, doctorQuery.isError)}`}
                    aria-hidden="true"
                  />
                  <span>{doctorHeaderWord(doctorQuery)}</span>
                </p>
                <button
                  type="button"
                  onClick={() => setAuthModalOpen(true)}
                  aria-label="Change token"
                  title="Change authentication token"
                  className="flex items-center gap-1.5 rounded-sm border border-line bg-surface px-2.5 py-1 font-mono text-[10px] tracking-[0.08em] text-fg-3 uppercase transition-colors hover:border-line-strong hover:text-fg"
                >
                  <span
                    className={`inline-block h-1.5 w-1.5 rounded-full ${authDotClass(auth)}`}
                    aria-hidden="true"
                  />
                  <span>{authHeaderWord(auth, authQuery.isPending)}</span>
                </button>
              </div>
            </div>
          </header>

          {/* pb-24 reserves space for the fixed phone bottom bar
              (S-52) so page-end content (Logs <pre>) is never hidden
              under it; md:p-8 restores desktop. */}
          <main className="mx-auto max-w-6xl p-4 pb-24 md:p-8">
            {/* key=view keeps one boundary per view; resetKey carries
                view+id so a caught error still resets when the id
                changes. */}
            <ErrorBoundary key={route.view} resetKey={`${route.view}/${route.id ?? ""}`}>
              {ActiveView !== undefined ? <ActiveView /> : null}
            </ErrorBoundary>
          </main>
        </div>
      </div>
      <PhoneBar currentView={route.view} />
      {authModalOpen ? (
        <AuthGate
          status={auth}
          variant="modal"
          onAuthenticated={() => {
            setAuthModalOpen(false);
            recheckAuth();
          }}
          onClose={() => setAuthModalOpen(false)}
          onCleared={() => {
            setAuthModalOpen(false);
            recheckAuth();
          }}
        />
      ) : null}
      {/* W2-10 (#166): single toast viewport for the whole shell;
          destructive deletes settle through its Undo/Dismiss. */}
      <ToastViewport />
    </div>
  );
}
