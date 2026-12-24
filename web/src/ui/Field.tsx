import type { ReactNode } from "react";

/// Shared form-field wrapper (S-47): block label with the control
/// as its child (implicit label association, as the views had).
export function Field({
  label,
  className,
  children,
}: {
  label: string;
  className?: string;
  children: ReactNode;
}) {
  return (
    // biome-ignore lint/a11y/noLabelWithoutControl: children carries the caller's associated control (implicit label association)
    <label className={`block text-sm ${className ?? ""}`}>
      <span className="text-mute">{label}</span>
      {children}
    </label>
  );
}
