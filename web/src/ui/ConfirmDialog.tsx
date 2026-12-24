import { useEffect, useRef } from "react";
import { Button } from "./Button";

/// Focus-trapped confirmation modal (S-53, issue #72): native
/// `<dialog>` with `showModal()` focus confinement. Escape /
/// backdrop dismissal is ignored while `pending` (the action is
/// in flight); closing returns focus to the opener (native
/// dialog behavior). Type-to-confirm is deliberately NOT used:
/// current destructive actions (unload, delete) are not
/// highest-blast, so a plain confirm suffices.
export function ConfirmDialog({
  open,
  title,
  purpose,
  confirmLabel,
  cancelLabel = "Cancel",
  pending = false,
  danger = true,
  onConfirm,
  onCancel,
}: {
  open: boolean;
  title: string;
  purpose?: string;
  confirmLabel: string;
  cancelLabel?: string;
  pending?: boolean;
  danger?: boolean;
  onConfirm: () => void;
  onCancel: () => void;
}) {
  const dialogRef = useRef<HTMLDialogElement>(null);

  useEffect(() => {
    const dialog = dialogRef.current;
    if (dialog === null) {
      return;
    }
    if (open && !dialog.open) {
      if (typeof dialog.showModal === "function") {
        dialog.showModal();
      } else {
        dialog.setAttribute("open", "");
      }
    }
    if (!open && dialog.open) {
      dialog.close();
    }
    return () => {
      if (dialog.open) {
        dialog.close();
      }
    };
  }, [open]);

  return (
    // biome-ignore lint/a11y/useKeyWithClickEvents: backdrop dismissal only; keyboard path is Escape / Cancel button
    <dialog
      ref={dialogRef}
      aria-labelledby="confirm-dialog-title"
      className="w-[calc(100vw-2rem)] max-w-md rounded-lg border border-line bg-surface p-4 text-fg backdrop:bg-black/60"
      onCancel={(event) => {
        // Escape: locked while the action is pending.
        if (pending) {
          event.preventDefault();
        } else {
          onCancel();
        }
      }}
      onClose={() => {
        if (open) {
          onCancel();
        }
      }}
      onClick={(event) => {
        // Backdrop click (the dialog element itself is the
        // backdrop hit area outside the panel box).
        if (event.target === dialogRef.current && !pending) {
          onCancel();
        }
      }}
    >
      <h2 id="confirm-dialog-title" className="text-base font-semibold">
        {title}
      </h2>
      {purpose !== undefined ? <p className="mt-2 text-sm text-mute">{purpose}</p> : null}
      <div className="mt-4 flex flex-wrap justify-end gap-2">
        <Button variant="ghost" disabled={pending} autoFocus onClick={onCancel}>
          {cancelLabel}
        </Button>
        <Button variant={danger ? "danger" : "primary"} pending={pending} onClick={onConfirm}>
          {confirmLabel}
        </Button>
      </div>
    </dialog>
  );
}
