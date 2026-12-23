import { type MouseEvent, useEffect, useState } from "react";

/// How long an armed confirm stays armed before disarming itself
/// (S-23): long enough to read the consequence line and click
/// confirm, short enough that a forgotten arm never fires later.
const CONFIRM_ARM_TIMEOUT_MS = 10_000;

/// Inline second-click confirm (S-23, issue #48; full modal deferred
/// to S-53): first click ARMS — the button relabels to
/// `confirmLabel` (which names the target, e.g. "Unload Slot
/// <id>?"), the one-line `consequence` appears, and a Cancel button
/// shows. Second click executes `onConfirm`. Cancel, Escape, or the
/// 10s arm timeout disarm without firing anything.
///
/// With `submitWhenArmed` (and no `onConfirm`), the button is a
/// REAL `type="submit"` from the start and never flips type: the
/// first activation (click, or implicit submission via Enter in a
/// text input — which clicks the form's submit button) only arms
/// and `preventDefault()`s so no submission escapes; the second
/// activation is allowed through and submits the enclosing form
/// exactly once (the form handler validates and mutates). The type
/// must NEVER flip button->submit in response to the arming click:
/// React flushes that re-render before the browser's click
/// activation behavior, so a single click would both arm AND
/// submit. With NEITHER `onConfirm` nor `submitWhenArmed`, the
/// button is a plain `type="submit"`: callers pass that while a
/// form is invalid so the click reaches the form's validation
/// immediately instead of arming around it.
export function ConfirmButton({
  label,
  confirmLabel,
  consequence,
  onConfirm,
  disabled = false,
  submitWhenArmed = false,
  variant = "destructive",
  className = "",
  cancelClassName = "rounded-md bg-zinc-800 px-3 py-1.5 text-sm text-zinc-200 hover:bg-zinc-700",
}: {
  label: string;
  confirmLabel: string;
  consequence?: string;
  onConfirm?: () => void;
  disabled?: boolean;
  submitWhenArmed?: boolean;
  variant?: "destructive" | "primary";
  className?: string;
  cancelClassName?: string;
}) {
  const [armed, setArmed] = useState(false);

  useEffect(() => {
    if (!armed) {
      return;
    }
    const timer = setTimeout(() => setArmed(false), CONFIRM_ARM_TIMEOUT_MS);
    // Escape must disarm even when focus has moved off the confirm
    // buttons (e.g. back into a form input) — a button-local
    // keydown handler never sees those keypresses, and the armed
    // confirmation would otherwise fire on the next click.
    const onDocumentKeyDown = (event: globalThis.KeyboardEvent) => {
      if (event.key === "Escape") {
        setArmed(false);
      }
    };
    window.addEventListener("keydown", onDocumentKeyDown);
    return () => {
      clearTimeout(timer);
      window.removeEventListener("keydown", onDocumentKeyDown);
    };
  }, [armed]);

  function disarm() {
    setArmed(false);
  }

  const plainSubmit = onConfirm === undefined && !submitWhenArmed;

  function onClick(event: MouseEvent<HTMLButtonElement>) {
    if (plainSubmit) {
      return; // the form's onSubmit owns validation + mutation
    }
    if (!armed) {
      setArmed(true);
      if (submitWhenArmed) {
        // First activation of the (always-submit) button: arm only.
        // Preventing the click's default activation keeps the form
        // from submitting on this same click/Enter.
        event.preventDefault();
      }
      return;
    }
    // Armed: disarm first so a pending/success relabel from the
    // caller shows instead of the confirm text. Button mode runs
    // onConfirm; submit mode lets this second activation submit
    // the enclosing form exactly once via its native behavior
    // (no requestSubmit, which would double-submit alongside it).
    disarm();
    onConfirm?.();
  }

  const armedClassName =
    variant === "destructive"
      ? "bg-red-900 text-red-100 hover:bg-red-800"
      : "bg-zinc-100 text-zinc-900";

  return (
    <span className="inline-flex flex-col gap-1">
      <span className="flex flex-wrap gap-2">
        <button
          type={plainSubmit || submitWhenArmed ? "submit" : "button"}
          disabled={disabled}
          onClick={onClick}
          className={armed ? `${className} ${armedClassName} disabled:opacity-50` : `${className}`}
        >
          {armed ? confirmLabel : label}
        </button>
        {armed ? (
          <button type="button" onClick={disarm} className={cancelClassName}>
            Cancel
          </button>
        ) : null}
      </span>
      {armed && consequence !== undefined ? (
        <span aria-live="polite" className="text-xs text-zinc-400">
          {consequence}
        </span>
      ) : null}
    </span>
  );
}
