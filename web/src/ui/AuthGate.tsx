import { type FormEvent, useState } from "react";
import { type AuthStatus, getAuthStatus } from "../api";
import { clearToken, hasStoredToken, isValidToken, saveToken, storedToken } from "../lib/token";

type GateVariant = "screen" | "modal";

function restoreToken(variant: GateVariant, previousToken: string | null): void {
  if (variant === "modal" && previousToken !== null) {
    saveToken(previousToken);
  } else {
    clearToken();
  }
}

function verifyError(caught: unknown): string {
  if (caught instanceof Error) {
    return `Could not verify the token: ${caught.message}`;
  }
  return "Could not verify the token with the gateway.";
}

async function verifyStoredToken(
  variant: GateVariant,
  previousToken: string | null,
): Promise<{ ok: true } | { ok: false; error: string }> {
  try {
    const next = await getAuthStatus();
    if (next.auth_required && next.presented_tier === "unauthenticated") {
      restoreToken(variant, previousToken);
      return { ok: false, error: "Token rejected by the gateway. Check the token and try again." };
    }
    return { ok: true };
  } catch (caught) {
    restoreToken(variant, previousToken);
    return { ok: false, error: verifyError(caught) };
  }
}

function gateDetail(variant: GateVariant, loopback: boolean): string {
  if (variant === "modal") {
    return "Replace the bearer token stored in this browser. The new token is checked against the gateway before it is kept.";
  }
  if (loopback) {
    return "This gateway is on loopback, but a token is still stored or was rejected. Enter a valid bearer token to continue.";
  }
  return "This gateway requires a bearer token. Enter it once; it is kept in this browser and sent as Authorization: Bearer on gateway requests.";
}

/// First-class browser auth gate (PB-01, #199): one screen/modal for
/// the gateway bearer token instead of per-query "Token required"
/// error boxes. Also used as an overlay when a live request returns
/// 401 after the stored token stops working.
export function AuthGate({
  status,
  expired = false,
  variant = "screen",
  onAuthenticated,
  onClose,
  onCleared,
}: {
  status: AuthStatus | undefined;
  expired?: boolean;
  variant?: GateVariant;
  onAuthenticated: () => void;
  onClose?: () => void;
  onCleared?: () => void;
}) {
  const [tokenInput, setTokenInput] = useState("");
  const [remember, setRemember] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  async function onSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    setError(null);
    const trimmed = tokenInput.trim();
    if (!isValidToken(trimmed)) {
      setError("Enter a printable ASCII bearer token without spaces (max 4096 characters).");
      return;
    }
    const previousToken = storedToken();
    if (!saveToken(trimmed, { sessionOnly: !remember })) {
      setError("This browser refused to store the token. Check storage permissions and try again.");
      return;
    }
    setBusy(true);
    const result = await verifyStoredToken(variant, previousToken);
    setBusy(false);
    if (!result.ok) {
      setError(result.error);
      return;
    }
    setTokenInput("");
    onAuthenticated();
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
      <p className="mt-2 text-sm text-mute">{detail}</p>
      <label className="mt-4 block text-xs">
        <span className="label-mono text-fg-3">Bearer token</span>
        <input
          type="password"
          value={tokenInput}
          onChange={(event) => setTokenInput(event.target.value)}
          placeholder="Paste bearer token"
          autoComplete="off"
          aria-label="Bearer token"
          className="mt-1.5 w-full rounded-sm border border-line-strong bg-bg px-3 py-2 font-mono text-sm text-fg focus:border-blood focus:outline-none"
        />
      </label>
      <label className="mt-3 flex items-center gap-2 text-sm text-fg-3">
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
          className="rounded-sm border border-blood bg-inverse px-3 py-1.5 font-mono text-xs font-medium tracking-[0.12em] text-inverse-fg uppercase transition-colors hover:bg-err-hover disabled:opacity-50"
        >
          {busy ? "Checking…" : "Sign in"}
        </button>
        {variant === "modal" && onClose !== undefined ? (
          <button
            type="button"
            onClick={onClose}
            className="rounded-sm border border-line bg-raised px-3 py-1.5 font-mono text-xs tracking-[0.12em] text-fg-2 uppercase transition-colors hover:bg-hover"
          >
            Cancel
          </button>
        ) : null}
        {hasStoredToken() ? (
          <button
            type="button"
            onClick={onSignOut}
            className="ml-auto rounded-sm border border-line px-3 py-1.5 font-mono text-xs tracking-[0.08em] text-mute uppercase transition-colors hover:border-line-strong hover:text-fg"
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
      <div
        className="fixed inset-0 z-50 flex items-center justify-center bg-bg/80 p-4 backdrop-blur-xs"
        role="dialog"
        aria-modal="true"
        aria-labelledby="auth-gate-title"
      >
        <form
          onSubmit={onSubmit}
          className="slate w-full max-w-md rounded-sm border border-line bg-surface p-5"
        >
          {fields}
        </form>
      </div>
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
