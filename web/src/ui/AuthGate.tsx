import { type FormEvent, useEffect, useRef, useState } from "react";
import { type AuthStatus, getAuthStatusWithToken } from "../api";
import { closeModalDialog, showModalDialog } from "../lib/dialog";
import { clearToken, hasStoredToken, isValidToken, saveToken } from "../lib/token";

type GateVariant = "screen" | "modal";

const SCOPE_GUIDANCE =
  "This credential is an inference-scoped API key. The WebUI requires the UI token or an admin-scoped API key.";
const DEFAULT_VERIFY_TIMEOUT_MS = 10_000;

function verifyError(error_: unknown): string {
  if (error_ instanceof Error) {
    return `Could not verify the token: ${error_.message}`;
  }
  return "Could not verify the token with the gateway.";
}

function tierRejection(tier: string): string {
  if (tier === "api_key") {
    return SCOPE_GUIDANCE;
  }
  if (tier === "unauthenticated") {
    return "Token rejected by the gateway. Check the token and try again.";
  }
  return "This credential cannot access the management WebUI. Use the UI token or an admin-scoped API key.";
}

type VerifyOutcome =
  | { kind: "ok" }
  | { kind: "rejected"; error: string }
  | { kind: "failed"; error: string }
  | { kind: "aborted" };

async function verifyCandidate(token: string, signal: AbortSignal): Promise<VerifyOutcome> {
  try {
    const next = await getAuthStatusWithToken(token, signal);
    if (signal.aborted) {
      return { kind: "aborted" };
    }
    if (next.auth_required) {
      const admitted =
        next.presented_tier === "ui_token" || next.presented_tier === "api_key_admin";
      if (!admitted) {
        return { kind: "rejected", error: tierRejection(next.presented_tier) };
      }
    }
    return { kind: "ok" };
  } catch (error_) {
    if (signal.aborted) {
      return { kind: "aborted" };
    }
    return { kind: "failed", error: verifyError(error_) };
  }
}

function storedScopeAlert(status: AuthStatus | undefined): string | null {
  if (status?.auth_required !== true) {
    return null;
  }
  if (
    status.presented_tier === "ui_token" ||
    status.presented_tier === "api_key_admin" ||
    status.presented_tier === "unauthenticated"
  ) {
    return null;
  }
  return status.presented_tier === "api_key"
    ? "The stored credential is an inference-scoped API key. The WebUI requires the UI token or an admin-scoped API key."
    : "The stored credential cannot access the management WebUI. Use the UI token or an admin-scoped API key.";
}

function gateDetail(variant: GateVariant, loopback: boolean): string {
  if (variant === "modal") {
    if (loopback) {
      return "Replace the bearer token stored in this browser. This gateway is bound to loopback, so it does not verify tokens; the value is stored locally and sent when you connect to a gateway that requires auth.";
    }
    return "Replace the bearer token stored in this browser. The new token is checked against the gateway before it is kept.";
  }
  if (loopback) {
    return "This gateway is bound to loopback, so it does not require or verify a bearer token. Enter a token only if you need one for this browser; it is kept locally.";
  }
  return "This gateway requires a bearer token. Enter it once; it is kept in this browser and sent as Authorization: Bearer on gateway requests.";
}

/// First-class browser auth gate (PB-01, #199): one screen/modal for
/// the gateway bearer token instead of per-query "Token required"
/// error boxes. Also used as an overlay when a live request returns
/// 401 after the stored token stops working. The modal uses native
/// `<dialog>.showModal()` (#254) for focus confinement, Escape
/// dismissal, and an inert background.
export function AuthGate({
  status,
  expired = false,
  variant = "screen",
  onAuthenticated,
  onClose,
  onCleared,
  verifyTimeoutMs = DEFAULT_VERIFY_TIMEOUT_MS,
}: Readonly<{
  status: AuthStatus | undefined;
  expired?: boolean;
  variant?: GateVariant;
  onAuthenticated: () => void;
  onClose?: () => void;
  onCleared?: () => void;
  verifyTimeoutMs?: number;
}>) {
  const [tokenInput, setTokenInput] = useState("");
  const [remember, setRemember] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const dialogRef = useRef<HTMLDialogElement>(null);
  const inputRef = useRef<HTMLInputElement>(null);
  const openerRef = useRef<HTMLElement | null>(null);
  const verifyAbortRef = useRef<AbortController | null>(null);

  useEffect(() => {
    if (variant !== "modal") {
      return;
    }
    const dialog = dialogRef.current;
    if (dialog === null) {
      return;
    }
    openerRef.current =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;
    showModalDialog(dialog);
    inputRef.current?.focus();
    return () => {
      closeModalDialog(dialog);
      openerRef.current?.focus();
    };
  }, [variant]);

  useEffect(() => {
    return () => {
      verifyAbortRef.current?.abort();
      verifyAbortRef.current = null;
    };
  }, []);

  async function onSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (busy) {
      return;
    }
    setError(null);
    const trimmed = tokenInput.trim();
    if (!isValidToken(trimmed)) {
      setError("Enter a printable ASCII bearer token without spaces (max 4096 characters).");
      return;
    }
    const controller = new AbortController();
    verifyAbortRef.current = controller;
    let timedOut = false;
    const timeout = setTimeout(() => {
      timedOut = true;
      controller.abort();
    }, verifyTimeoutMs);
    setBusy(true);
    let outcome: VerifyOutcome;
    try {
      outcome = await verifyCandidate(trimmed, controller.signal);
    } finally {
      clearTimeout(timeout);
    }
    if (verifyAbortRef.current !== controller) {
      return;
    }
    verifyAbortRef.current = null;
    setBusy(false);
    if (outcome.kind === "aborted") {
      if (timedOut) {
        setError("Token verification timed out. Check the gateway and try again.");
      }
      return;
    }
    if (outcome.kind !== "ok") {
      if (variant === "screen" && hasStoredToken()) {
        clearToken();
      }
      setError(outcome.error);
      return;
    }
    if (!saveToken(trimmed, { sessionOnly: !remember })) {
      setError("This browser refused to store the token. Check storage permissions and try again.");
      return;
    }
    setTokenInput("");
    onAuthenticated();
  }

  function closeModal(): void {
    verifyAbortRef.current?.abort();
    verifyAbortRef.current = null;
    setBusy(false);
    onClose?.();
  }

  function onSignOut() {
    clearToken();
    setTokenInput("");
    setError(null);
    onCleared?.();
  }

  const loopback = status?.bind_loopback === true;
  const title = variant === "modal" ? "Change token" : "Authenticate";
  const detail = gateDetail(variant, loopback);
  const scopeAlert = error === null ? storedScopeAlert(status) : null;

  const fields = (
    <>
      <p className="label-mono text-blood">STRIXD / ACCESS CONTROL</p>
      <h1
        id="auth-gate-title"
        className="font-display mt-2 text-2xl font-bold tracking-[0.08em] text-fg uppercase"
      >
        {title}
      </h1>
      {expired && variant === "screen" ? (
        <p role="alert" className="mt-3 text-sm text-err">
          Your token was rejected or expired. Sign in again to continue.
        </p>
      ) : null}
      {scopeAlert !== null ? (
        <p
          role="alert"
          className="mt-3 rounded-sm border border-warn-line bg-warn-subtle px-3 py-2 text-sm text-warn-fg"
        >
          {scopeAlert}
        </p>
      ) : null}
      <p className="mt-2 text-sm text-mute">{detail}</p>
      <label className="mt-4 block text-xs">
        <span className="label-mono text-fg-3">Bearer token</span>
        <input
          ref={inputRef}
          type="password"
          value={tokenInput}
          onInput={(event) => setTokenInput(event.currentTarget.value)}
          placeholder="Paste bearer token"
          autoComplete="off"
          aria-label="Bearer token"
          className="mt-1.5 min-h-11 w-full rounded-sm border border-line-strong bg-bg px-3 py-2 font-mono text-sm text-fg focus:border-blood focus:outline-none"
        />
      </label>
      <label className="mt-3 flex min-h-11 items-center gap-2 text-sm text-fg-3">
        <input
          type="checkbox"
          checked={remember}
          onChange={(event) => setRemember(event.target.checked)}
          className="h-4 w-4 accent-blood"
        />
        <span>Remember this browser (localStorage; unchecked keeps it session-only)</span>
      </label>
      {error !== null ? (
        <p
          role="alert"
          className="mt-3 rounded-sm border border-err-line bg-err-subtle px-3 py-2 text-sm text-err-2"
        >
          {error}
        </p>
      ) : null}
      <div className="mt-4 flex flex-wrap items-center gap-2">
        <button
          type="submit"
          disabled={busy}
          className="min-h-11 rounded-sm border border-blood bg-inverse px-3 py-1.5 font-mono text-xs font-medium tracking-[0.12em] text-inverse-fg uppercase transition-colors hover:bg-err-hover disabled:opacity-50"
        >
          {busy ? "Checking…" : "Sign in"}
        </button>
        {variant === "modal" && onClose !== undefined ? (
          <button
            type="button"
            onClick={closeModal}
            className="min-h-11 rounded-sm border border-line bg-raised px-3 py-1.5 font-mono text-xs tracking-[0.12em] text-fg-2 uppercase transition-colors hover:bg-hover"
          >
            Cancel
          </button>
        ) : null}
        {hasStoredToken() ? (
          <button
            type="button"
            onClick={onSignOut}
            className="ml-auto min-h-11 rounded-sm border border-line px-3 py-1.5 font-mono text-xs tracking-[0.08em] text-mute uppercase transition-colors hover:border-line-strong hover:text-fg"
          >
            Sign out
          </button>
        ) : null}
      </div>
      <p className="label-mono mt-4 text-mute">
        Stored only in this browser. Sent as Authorization: Bearer on gateway requests.
      </p>
    </>
  );

  if (variant === "modal") {
    return (
      <dialog
        ref={dialogRef}
        aria-modal="true"
        aria-labelledby="auth-gate-title"
        className="slate m-0 w-[calc(100vw-2rem)] max-w-md rounded-sm border border-line bg-surface p-5 text-fg backdrop:bg-black/60"
        onCancel={(event) => {
          event.preventDefault();
          closeModal();
        }}
      >
        <form onSubmit={onSubmit}>{fields}</form>
      </dialog>
    );
  }

  return (
    <div className="flex min-h-screen items-center justify-center bg-bg p-4">
      <form
        onSubmit={onSubmit}
        className="slate w-full max-w-md rounded-sm border border-line bg-surface p-6"
        aria-labelledby="auth-gate-title"
      >
        {fields}
      </form>
    </div>
  );
}
