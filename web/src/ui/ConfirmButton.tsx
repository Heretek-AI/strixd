import { type MouseEvent, useEffect, useState } from "react";
import { ConfirmDialog } from "./ConfirmDialog";

/// How long an armed submit-mode confirm stays armed before
/// disarming itself (S-23): long enough to read the consequence
/// line and click confirm, short enough that a forgotten arm
/// never fires later.
const CONFIRM_ARM_TIMEOUT_MS = 10_000;

/// Confirmation control (S-23 inline arm, upgraded by S-53,
/// issue #72):
///
/// - With `onConfirm`: the trigger opens a focus-trapped native
///   `ConfirmDialog` (`confirmLabel` is the dialog title,
///   `consequence` its purpose line); confirming runs
///   `onConfirm`.
/// - With `submitWhenArmed` (and no `onConfirm`), the button is
///   a REAL `type="submit"` from the start and never flips type:
///   the first activation (click, or implicit submission via
///   Enter in a text input — which clicks the form's submit
///   button) only arms and `preventDefault()`s so no submission
///   escapes; the second activation is allowed through and
///   submits the enclosing form exactly once (the form handler
///   validates and mutates). The type must NEVER flip
///   button->submit in response to the arming click: React
///   flushes that re-render before the browser's click
///   activation behavior, so a single click would both arm AND
///   submit. With NEITHER `onConfirm` nor `submitWhenArmed`, the
///   button is a plain `type="submit"`: callers pass that while
///   a form is invalid so the click reaches the form's
///   validation immediately instead of arming around it.
export function ConfirmButton({
  label,
  confirmLabel,
  consequence,
  onConfirm,
  disabled = false,
  submitWhenArmed = false,
  variant = "destructive",
  className = "",
  cancelClassName = "rounded-md bg-raised px-3 py-1.5 text-sm text-fg-2 hover:bg-hover",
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
  const [dialogOpen, setDialogOpen] = useState(false);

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

  const plainSubmit = onConfirm === undefined && !submitWhenArmed;

  function onClick(event: MouseEvent<HTMLButtonElement>) {
    if (plainSubmit) {
      return; // the form's onSubmit owns validation + mutation
    }
    if (onConfirm !== undefined) {
      setDialogOpen(true);
      return;
    }
    if (!armed) {
      setArmed(true);
      // First activation of the (always-submit) button: arm only.
      // Preventing the click's default activation keeps the form
      // from submitting on this same click/Enter.
      event.preventDefault();
      return;
    }
    // Armed: disarm first so a pending/success relabel from the
    // caller shows instead of the confirm text. The second
    // activation submits the enclosing form exactly once via its
    // native behavior (no requestSubmit, which would
    // double-submit alongside it).
    setArmed(false);
  }

  const armedClassName =
    variant === "destructive"
      ? "bg-err-deep text-err-3 hover:bg-err-hover"
      : "bg-inverse text-inverse-fg";

  let triggerLabel = label;
  if (onConfirm === undefined && armed) {
    triggerLabel = confirmLabel;
  }

  return (
    <span className="inline-flex flex-col gap-1">
      <span className="flex flex-wrap gap-2">
        <button
          type={plainSubmit || submitWhenArmed ? "submit" : "button"}
          disabled={disabled}
          onClick={onClick}
          className={
            armed && submitWhenArmed
              ? `${className} ${armedClassName} disabled:opacity-50`
              : `${className}`
          }
        >
          {triggerLabel}
        </button>
        {armed && submitWhenArmed && onConfirm === undefined ? (
          <button type="button" onClick={() => setArmed(false)} className={cancelClassName}>
            Cancel
          </button>
        ) : null}
      </span>
      {armed && submitWhenArmed && consequence !== undefined ? (
        <span aria-live="polite" className="text-xs text-mute">
          {consequence}
        </span>
      ) : null}
      {onConfirm !== undefined && dialogOpen ? (
        <ConfirmDialog
          open
          title={confirmLabel}
          purpose={consequence}
          confirmLabel={confirmLabel}
          pending={disabled}
          danger={variant === "destructive"}
          onConfirm={() => {
            setDialogOpen(false);
            onConfirm();
          }}
          onCancel={() => setDialogOpen(false)}
        />
      ) : null}
    </span>
  );
}
